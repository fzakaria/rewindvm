//! Input images: the read-only filesystem the guest mounts from
//! persistent memory.
//!
//! Images are erofs, built by mkfs.erofs with everything that could vary
//! between two builds of the same files pinned: owners, timestamps, the
//! filesystem UUID, and the order of entries. The same files therefore
//! always make the same image, and the image's hash names the input. That
//! includes the environment: mkfs.erofs and tar take SOURCE_DATE_EPOCH
//! over the timestamp they are given, and a Nix development shell sets it,
//! so the commands that build images run without it.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;

use anyhow::{Context, Result, bail};

/// A fixed UUID, so the superblock does not change between builds.
const UUID: &str = "00000000-0000-0000-0000-000000000000";

/// The variable mkfs.erofs and tar read a timestamp from ahead of their
/// flags, which `nix develop` sets to the start of 1980.
const SOURCE_DATE_EPOCH: &str = "SOURCE_DATE_EPOCH";

/// The timestamp every file in an image carries.
const MTIME: &str = "1";

/// The compression of the file data. The guest kernel has
/// `CONFIG_EROFS_FS_ZIP`, which reads LZ4. An image of a store closure
/// is approximately 56 percent of the closure size, and the guest
/// decompresses a block only when it reads it.
///
/// lz4, not lz4hc: on a closure of 433 MB, lz4 took 0.9 s of CPU for an
/// image of 246 MB, and lz4hc took 8.7 s for 221 MB. An image 10 percent
/// smaller is not worth ten times the CPU on every new closure.
///
/// mkfs.erofs compresses a file in 16 MiB segments on worker threads, the
/// same segments for any number of workers, so the image is the same on
/// a machine with any number of CPUs. A mkfs.erofs built without threads
/// compresses each file whole and makes a different image of the same
/// files.
const COMPRESSOR: &str = "lz4";

/// The mkfs.erofs flags that make an image a function of its files.
fn mkfs_erofs() -> Command {
    let mut cmd = Command::new("mkfs.erofs");
    cmd.args(["--quiet", "--all-root", "--ignore-mtime", "-x-1"])
        .arg(format!("-z{COMPRESSOR}"))
        .arg(format!("-T{MTIME}"))
        .arg(format!("-U{UUID}"))
        .env_remove(SOURCE_DATE_EPOCH);
    cmd
}

/// tar, for packing store paths into an image's input, with nothing from
/// the environment to change what it writes.
fn tar_command() -> Command {
    let mut cmd = Command::new("tar");
    cmd.env_remove(SOURCE_DATE_EPOCH);
    cmd
}

/// An image of a directory tree, which becomes the job's root.
pub fn from_dir(dir: &Path, out: &Path) -> Result<()> {
    if !dir.is_dir() {
        bail!("{} is not a directory", dir.display());
    }

    // mkfs.erofs takes a source that is not itself a directory for an
    // image to rebuild from, a symlink to a directory included, so the
    // directory goes in by its own path.
    let dir = fs::canonicalize(dir).with_context(|| format!("resolving {}", dir.display()))?;
    let status = mkfs_erofs()
        .arg(out)
        .arg(&dir)
        .status()
        .context("running mkfs.erofs; is erofs-utils on PATH?")?;
    if !status.success() {
        bail!("mkfs.erofs failed on {}", dir.display());
    }
    Ok(())
}

/// An image of a tarball, for example `docker export` output.
pub fn from_tar(tar: &Path, out: &Path) -> Result<()> {
    let status = mkfs_erofs()
        .arg("--tar=f")
        .arg(out)
        .arg(tar)
        .status()
        .context("running mkfs.erofs; is erofs-utils on PATH?")?;
    if !status.success() {
        bail!("mkfs.erofs failed on {}", tar.display());
    }
    Ok(())
}

/// An image of store paths, laid out as they appear under /nix/store: the
/// guest mounts it there. `store` is where this machine has the paths'
/// files: /nix/store itself, or the directory a store kept somewhere else
/// has them in.
pub fn from_store_paths(store: &Path, paths: &[PathBuf], out: &Path) -> Result<()> {
    let list = scratch_beside(out, "list");
    let built = pack_store_paths(store, paths, &list, out);
    let _ = fs::remove_file(&list);

    // A failed pack leaves no image behind. mkfs.erofs makes a whole
    // image of a stream that tar cut short, and a mkfs.erofs that fails
    // part way leaves the file data it buffered in the image file.
    if built.is_err() {
        let _ = fs::remove_file(out);
    }
    built
}

/// Packs the store paths `paths` into the image `out`, with tar reading
/// their names from the scratch file `list`.
fn pack_store_paths(store: &Path, paths: &[PathBuf], list: &Path, out: &Path) -> Result<()> {
    let mut names: Vec<String> = paths
        .iter()
        .map(|p| {
            p.strip_prefix("/nix/store")
                .with_context(|| format!("{} is not a store path", p.display()))
                .map(|n| n.to_string_lossy().into_owned())
        })
        .collect::<Result<_>>()?;
    names.sort();
    names.dedup();

    // tar reads the names from a file, since a closure can hold thousands
    // of them.
    fs::write(list, names.join("\n") + "\n")?;

    // tar writes to a pipe that mkfs.erofs reads, so the build needs no
    // disk for a tar of the closure. mkfs.erofs still copies the file data
    // it reads from the pipe into a buffer past the end of the image file
    // before it lays the data out, so the build needs disk for about twice
    // the closure.
    let (mkfs, tarred) = thread::scope(|scope| {
        let ahead = ReadAhead::start(scope, names.iter().map(|n| store.join(n)).collect());
        let mut tar = tar_command()
            .args(["--create", "--file", "-", "--directory"])
            .arg(store)
            .args([
                "--sort=name",
                "--owner=0",
                "--group=0",
                "--numeric-owner",
                "--mtime=@1",
                "--format=gnu",
                "--files-from",
            ])
            .arg(list)
            .stdout(Stdio::piped())
            .spawn()
            .context("running tar")?;
        let stream = tar.stdout.take().context("taking the stdout of tar")?;
        let mkfs = mkfs_erofs()
            .arg("--tar=f")
            .arg(out)
            .stdin(stream)
            .status()
            .context("running mkfs.erofs; is erofs-utils on PATH?");
        // Wait for tar also when mkfs.erofs fails, so that no zombie stays.
        let tarred = tar.wait().context("waiting for tar");
        drop(ahead);
        anyhow::Ok((mkfs, tarred))
    })?;

    // A failed mkfs.erofs stops tar with `SIGPIPE`, so tell its failure first.
    if !mkfs?.success() {
        bail!("mkfs.erofs failed on the store paths");
    }
    if !tarred?.success() {
        bail!("tar failed on the store paths");
    }
    Ok(())
}

/// The number of files [`ReadAhead`] reads at the same time.
const READERS: usize = 32;

/// Reads files into the page cache on [`READERS`] threads, ahead of the
/// tar that packs them. tar reads one file at a time, and a closure has
/// thousands of small files. On a rotating disk, each file that is not in
/// the page cache costs tar one or more seeks. With many reads in its
/// queue, the disk puts them in a good order.
///
/// The contents go nowhere, and a file that cannot be read is left to tar,
/// which reports it. Thus this changes the time of a pack, and not its
/// image. The threads stop when this is dropped.
struct ReadAhead {
    queue: Arc<ReadQueue>,
}

#[derive(Default)]
struct ReadQueue {
    state: Mutex<ReadState>,
    changed: Condvar,
}

#[derive(Default)]
struct ReadState {
    /// Files and directories to read, the next one first.
    paths: VecDeque<PathBuf>,
    /// The readers that hold a path, and can add more paths.
    busy: usize,
    stopped: bool,
}

impl ReadAhead {
    fn start<'scope>(scope: &'scope thread::Scope<'scope, '_>, paths: VecDeque<PathBuf>) -> Self {
        let queue = Arc::new(ReadQueue::default());
        queue.lock().paths = paths;
        for _ in 0..READERS {
            let queue = Arc::clone(&queue);
            // A pack with fewer readers, or with none, is only slower.
            if thread::Builder::new()
                .spawn_scoped(scope, move || queue.read())
                .is_err()
            {
                break;
            }
        }
        Self { queue }
    }
}

impl Drop for ReadAhead {
    fn drop(&mut self) {
        self.queue.lock().stopped = true;
        self.queue.changed.notify_all();
    }
}

impl ReadQueue {
    fn lock(&self) -> MutexGuard<'_, ReadState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads paths until none are left or the read-ahead stops.
    fn read(&self) {
        let mut buffer = vec![0; 256 * 1024];
        let mut state = self.lock();
        loop {
            if state.stopped {
                return;
            }
            let Some(path) = state.paths.pop_front() else {
                if state.busy == 0 {
                    return;
                }
                state = self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            state.busy += 1;
            drop(state);
            let entries = self.read_path(&path, &mut buffer);
            state = self.lock();
            state.busy -= 1;
            // The entries go first and in order, which is the order in
            // which tar gets to them.
            for entry in entries.into_iter().rev() {
                state.paths.push_front(entry);
            }
            self.changed.notify_all();
        }
    }

    /// Reads a regular file and drops its contents, or gives the entries
    /// of a directory.
    fn read_path(&self, path: &Path, buffer: &mut [u8]) -> Vec<PathBuf> {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return Vec::new();
        };
        if meta.is_dir() {
            let Ok(entries) = fs::read_dir(path) else {
                return Vec::new();
            };
            let mut entries: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            entries.sort();
            return entries;
        }
        if meta.is_file()
            && let Ok(mut file) = fs::File::open(path)
        {
            while !self.lock().stopped && matches!(file.read(buffer), Ok(n) if n > 0) {}
        }
        Vec::new()
    }
}

/// The store paths an image of store paths holds, as
/// [`from_store_paths`] lays them out: each name in the image's root is a
/// path under /nix/store. A run that mounts the image as a store layer
/// leaves these paths out of its own image.
pub fn store_paths_of(image: &Path) -> Result<Vec<PathBuf>> {
    let out = Command::new("dump.erofs")
        .args(["--ls", "--path=/"])
        .arg(image)
        .stderr(Stdio::inherit())
        .output()
        .context("running dump.erofs; is erofs-utils on PATH?")?;
    if !out.status.success() {
        bail!("dump.erofs could not list {}", image.display());
    }
    root_names(&String::from_utf8_lossy(&out.stdout))
        .with_context(|| format!("reading the root of {}", image.display()))
        .map(|names| {
            names
                .into_iter()
                .map(|n| Path::new(crate::nix::STORE).join(n))
                .collect()
        })
}

/// The names in the table `dump.erofs --ls` prints, which follows a
/// `NID TYPE FILENAME` header with one `<nid> <type> <name>` line for each
/// entry, `.` and `..` included.
fn root_names(listing: &str) -> Result<Vec<String>> {
    let mut lines = listing.lines();
    if !lines.any(|l| l.split_whitespace().eq(["NID", "TYPE", "FILENAME"])) {
        bail!("dump.erofs printed no table of entries");
    }
    let mut names = Vec::new();
    for line in lines {
        // A store path's name has no white space.
        if let [_nid, _kind, name] = line.split_whitespace().collect::<Vec<_>>()[..]
            && name != "."
            && name != ".."
        {
            names.push(name.to_string());
        }
    }
    Ok(names)
}

/// A scratch file for building the image at `out`, named after all of
/// `out`'s name. Replacing the extension instead would drop the writer's
/// process id and count from a `temp_beside` name, and writers of one image
/// in two processes would share the file.
fn scratch_beside(out: &Path, kind: &str) -> PathBuf {
    let mut name = out.as_os_str().to_owned();
    name.push(".");
    name.push(kind);
    PathBuf::from(name)
}

/// The BLAKE3 hash of a file, in hex, hashed on every core: a machine
/// built for a run hashes each of its store layers, which can be
/// gigabytes, before every replay, fork and restore.
pub fn hash_file(path: &Path) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    hasher
        .update_mmap_rayon(path)
        .with_context(|| format!("hashing {}", path.display()))?;
    Ok(hasher.finalize().to_hex().to_string())
}

/// The context BLAKE3 derives a directory's key under, so that a tree's
/// key is never the hash of some file.
const DIR_KEY_CONTEXT: &str = "rewind 2026-11-21 directory image key";

/// A key for the image `from_dir` makes of `dir`, found without making
/// it: the BLAKE3 hash of everything in the tree that mkfs.erofs puts in
/// the image under `mkfs_erofs`'s flags. That is each entry's path from
/// `dir`, its type and permission bits, a file's bytes, a symlink's
/// target, a device's number, and which paths inside the tree are
/// hardlinks of one file. Owners and times are left out, since the image
/// gives every entry root and one time. Two trees with one key make one
/// image, so a run of a directory root reuses the image of an unchanged
/// tree, as a tarball's image is reused by the tarball's hash.
///
/// The key does not name mkfs.erofs's flags. A change to them makes other
/// images of the same trees, so it comes with a new images directory, as
/// for the tarball and store path keys.
pub fn dir_key(dir: &Path) -> Result<String> {
    let dir = fs::canonicalize(dir).with_context(|| format!("resolving {}", dir.display()))?;
    let mut hasher = blake3::Hasher::new_derive_key(DIR_KEY_CONTEXT);
    let mut first_paths = HashMap::new();

    // The root directory's own mode goes in the image too.
    let meta = fs::metadata(&dir).with_context(|| format!("reading {}", dir.display()))?;
    hasher.update(&meta.mode().to_le_bytes());
    hash_tree(&dir, Path::new(""), &mut hasher, &mut first_paths)?;
    Ok(hasher.finalize().to_hex().to_string())
}

/// Adds the entries of the directory `rel` under `root` to `hasher`, in
/// name order and depth first, each with its whole path from `root`, so
/// that no two trees give the same sequence. `first_paths` holds, for each
/// file with more than one link, the first path the walk found it at.
fn hash_tree(
    root: &Path,
    rel: &Path,
    hasher: &mut blake3::Hasher,
    first_paths: &mut HashMap<(u64, u64), PathBuf>,
) -> Result<()> {
    let here = root.join(rel);
    let mut names = fs::read_dir(&here)
        .with_context(|| format!("listing {}", here.display()))?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("listing {}", here.display()))?;
    names.sort();

    for name in names {
        let rel = rel.join(&name);
        let path = root.join(&rel);
        let meta =
            fs::symlink_metadata(&path).with_context(|| format!("reading {}", path.display()))?;

        // The path and the mode, whose type bits tell a file from a
        // directory, a symlink or a device.
        hash_field(hasher, rel.as_os_str().as_bytes());
        hasher.update(&meta.mode().to_le_bytes());

        let kind = meta.file_type();
        if kind.is_dir() {
            hash_tree(root, &rel, hasher, first_paths)?;
            continue;
        }
        if kind.is_symlink() {
            let target =
                fs::read_link(&path).with_context(|| format!("reading {}", path.display()))?;
            hash_field(hasher, target.as_os_str().as_bytes());
            continue;
        }
        if !kind.is_file() {
            // A device's number; a FIFO or socket has none, and gives 0.
            hasher.update(&meta.rdev().to_le_bytes());
            continue;
        }

        // A second link to a file already seen is the first path's file
        // in the image, so it adds that path and not the bytes again.
        if meta.nlink() > 1 {
            let inode = (meta.dev(), meta.ino());
            if let Some(first) = first_paths.get(&inode) {
                hash_field(hasher, first.as_os_str().as_bytes());
                continue;
            }
            first_paths.insert(inode, rel.clone());
        }

        // A file's bytes, after its length, so the field ends where the
        // next path starts.
        hasher.update(&meta.len().to_le_bytes());
        hasher
            .update_mmap(&path)
            .with_context(|| format!("hashing {}", path.display()))?;
    }
    Ok(())
}

/// Adds a field of `bytes` to `hasher` after its length, so that where one
/// field ends and the next begins is part of what is hashed.
fn hash_field(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// A name beside `path` to write it under before renaming it into place,
/// unique to this process and call. Two writers of the same file, such as
/// two runs packing the same image, each get their own, and the last
/// rename wins.
pub fn temp_beside(path: &Path) -> PathBuf {
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let n = WRITES.fetch_add(1, Ordering::Relaxed);
    path.with_extension(format!("{TEMP_EXTENSION}{}-{n}", std::process::id()))
}

/// What a name `temp_beside` gives has in place of the file's extension,
/// before the writer's process id and count.
const TEMP_EXTENSION: &str = "tmp-";

/// Whether `name` is one `temp_beside(path)` gives, in any process.
pub fn is_temp_beside(path: &Path, name: &Path) -> bool {
    let prefix = path.with_extension(TEMP_EXTENSION);
    let (Some(prefix), Some(name)) = (prefix.file_name(), name.file_name()) else {
        return false;
    };
    name.as_encoded_bytes()
        .starts_with(prefix.as_encoded_bytes())
}

/// The id of the process that wrote under `name`, when `name` is one
/// `temp_beside` gives for some file or a scratch file named after one:
/// the process id in the name. None for any other name.
pub fn temp_writer(name: &Path) -> Option<u32> {
    let name = name.file_name()?.to_str()?;
    let (_, rest) = name.split_once(&format!(".{TEMP_EXTENSION}"))?;

    // The writer's process id and count, then a scratch file's kind when
    // there is one.
    let ids = rest.split('.').next()?;
    let (pid, count) = ids.split_once('-')?;
    count.parse::<u64>().ok()?;
    pid.parse().ok()
}

/// Puts the file written at `tmp` in place at `path`, durably: its bytes
/// reach the disk before the rename, and the rename before this returns,
/// so a crash never leaves a short image under its final name, where a
/// later run would take it as whole. A process that skips syncs (see
/// [`rewind_store::skip_syncs`]) only renames.
pub fn place(tmp: &Path, path: &Path) -> Result<()> {
    let durable = rewind_store::durable();
    if durable {
        fs::File::open(tmp)
            .and_then(|f| f.sync_all())
            .with_context(|| format!("syncing {}", tmp.display()))?;
    }
    fs::rename(tmp, path).with_context(|| format!("renaming {} into place", tmp.display()))?;
    if !durable {
        return Ok(());
    }

    // The directory the name is in. A path of a file name alone has an
    // empty parent, which names the current directory.
    let Some(dir) = path.parent() else {
        return Ok(());
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(CURRENT_DIR)
    } else {
        dir
    };
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// The directory a path without one is in.
const CURRENT_DIR: &str = ".";

/// Writes `bytes` to `path` atomically, so a crash never leaves a half
/// written image where a whole one is expected. Writers of the same path in
/// other processes or threads each get their own temporary file, and the
/// last rename wins. A process that skips syncs (see
/// [`rewind_store::skip_syncs`]) writes and renames without syncing.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = temp_beside(path);
    let mut f = fs::File::create(&tmp)?;
    f.write_all(bytes)?;
    if rewind_store::durable() {
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    // Temporary names beside a file: two writers of the same file, in one
    // process or two, never share one.
    use super::*;

    #[test]
    fn root_names_reads_the_table_of_dump_erofs() {
        // What `dump.erofs --ls --path=/` prints for an image of two store
        // paths: the names are the table's rows after its header, without
        // `.` and `..`. Output with no table is refused, so an image that
        // could not be listed is never taken for an empty layer.
        let listing = "\
Path : /
Size: 61  On-disk size: 61  directory

       NID TYPE  FILENAME
        36    2  .
        36    2  ..
        39    2  aaa-x
        42    1  bbb-y
";
        assert_eq!(root_names(listing).unwrap(), ["aaa-x", "bbb-y"]);
        assert!(root_names("Path : /\n").is_err());
    }

    /// The read-ahead gets to each file below a path and then ends by
    /// itself. A symlink to a directory above it is not followed, and a
    /// path that does not exist is left out.
    #[test]
    fn the_read_ahead_ends_after_each_path() {
        let dir = std::env::temp_dir().join(format!("rewind-read-ahead-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("a/b")).unwrap();
        fs::write(dir.join("a/b/file"), "x").unwrap();
        std::os::unix::fs::symlink("..", dir.join("a/b/up")).unwrap();

        let queue = ReadQueue::default();
        let found = queue.read_path(&dir.join("a/b"), &mut [0; 16]);
        assert_eq!(found, [dir.join("a/b/file"), dir.join("a/b/up")]);
        assert!(queue.read_path(&found[1], &mut [0; 16]).is_empty());

        let queue = thread::scope(|scope| {
            let paths = VecDeque::from([dir.join("a"), dir.join("absent")]);
            let ahead = ReadAhead::start(scope, paths);
            let queue = Arc::clone(&ahead.queue);
            // Not dropped, so that only an empty queue ends the threads.
            std::mem::forget(ahead);
            queue
        });
        let state = queue.lock();
        assert!(state.paths.is_empty() && state.busy == 0 && !state.stopped);
        drop(state);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// mkfs.erofs and tar read SOURCE_DATE_EPOCH ahead of the timestamps
    /// they are given, and a Nix development shell sets it, so the
    /// commands that build images take it out of their environment.
    /// Checks each command's environment rather than setting the variable
    /// here, which other tests would see.
    #[test]
    fn image_builders_ignore_source_date_epoch() {
        for cmd in [mkfs_erofs(), tar_command()] {
            let removed = cmd
                .get_envs()
                .any(|(name, value)| name == SOURCE_DATE_EPOCH && value.is_none());
            assert!(removed, "{:?} keeps SOURCE_DATE_EPOCH", cmd.get_program());
        }
    }

    #[test]
    fn each_temporary_name_is_its_own() {
        let image = Path::new("/home/images/store-abc.erofs");
        let first = temp_beside(image);
        let second = temp_beside(image);
        assert_ne!(first, second);
        assert_ne!(first, image);
        assert_eq!(first.parent(), image.parent());
        let name = first.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.contains(&std::process::id().to_string()), "{name}");
    }

    #[test]
    fn writers_of_one_image_build_from_their_own_scratch_files() {
        // Two writers of the same store image, as two rewind check
        // processes packing one closure are, each get a temporary name;
        // the name list built from each must differ too, or one writer
        // deletes the list the other's tar is reading.
        let image = Path::new("/home/images/store-abc.erofs");
        let first = temp_beside(image);
        let second = temp_beside(image);
        assert_ne!(
            scratch_beside(&first, "list"),
            scratch_beside(&second, "list")
        );
        assert!(is_temp_beside(image, &scratch_beside(&first, "list")));
    }

    #[test]
    fn a_temporary_name_says_which_process_wrote_it() {
        // A temporary name and the scratch files named after it carry
        // this process's id; an image, a file that only looks like a
        // temporary one, and a name without a count carry none.
        let image = Path::new("/home/images/store-abc.erofs");
        let tmp = temp_beside(image);
        let here = Some(std::process::id());
        assert_eq!(temp_writer(&tmp), here);
        assert_eq!(temp_writer(&scratch_beside(&tmp, "list")), here);
        assert_eq!(temp_writer(Path::new("/images/root.tmp-41-7")), Some(41));
        assert_eq!(temp_writer(image), None);
        assert_eq!(temp_writer(Path::new("/images/root.tmp")), None);
        assert_eq!(temp_writer(Path::new("/images/root.tmp-41")), None);
        assert_eq!(temp_writer(Path::new("/images/root.tmp-notes-1")), None);
    }

    #[test]
    fn a_placed_file_is_at_its_name_only() {
        // A file written under a temporary name and placed is at its final
        // name with its bytes, replacing what was there, and nothing is
        // left at the temporary name.
        let dir = std::env::temp_dir().join(format!("rewind-place-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let image = dir.join("root.erofs");
        fs::write(&image, b"old").unwrap();
        let tmp = temp_beside(&image);
        fs::write(&tmp, b"new").unwrap();
        place(&tmp, &image).unwrap();
        assert_eq!(fs::read(&image).unwrap(), b"new");
        assert!(!tmp.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_symlink_to_a_directory_packs_the_directory() {
        // A root given as a symlink to a directory, as a Nix output often
        // is, makes the same image as the directory itself. Builds both
        // and compares their bytes; mkfs.erofs alone reads a symlink
        // source as an image to rebuild from and fails.
        let dir = std::env::temp_dir().join(format!("rewind-symlink-root-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let tree = dir.join("tree");
        fs::create_dir_all(tree.join("bin")).unwrap();
        fs::write(tree.join("bin/hello"), b"hello").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&tree, &link).unwrap();

        let direct = dir.join("direct.erofs");
        let through = dir.join("through.erofs");
        from_dir(&tree, &direct).unwrap();
        from_dir(&link, &through).unwrap();
        assert_eq!(fs::read(&direct).unwrap(), fs::read(&through).unwrap());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_pack_leaves_no_files() {
        // A closure that names a path the store does not have: tar packs
        // the other path and fails, while mkfs.erofs makes a whole image
        // of what tar wrote. Packs such a closure from a made-up store
        // and checks that the pack fails and leaves neither the image nor
        // the name list beside it.
        let dir = std::env::temp_dir().join(format!("rewind-failed-pack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = dir.join("store");
        let present = "aaaa-present";
        fs::create_dir_all(store.join(present)).unwrap();
        fs::write(store.join(present).join("file"), b"present").unwrap();
        let images = dir.join("images");
        fs::create_dir_all(&images).unwrap();

        let tmp = temp_beside(&images.join("store-x.erofs"));
        let paths = [
            Path::new("/nix/store").join(present),
            PathBuf::from("/nix/store/bbbb-missing"),
        ];
        assert!(from_store_paths(&store, &paths, &tmp).is_err());
        let left: Vec<_> = fs::read_dir(&images).unwrap().collect();
        assert!(left.is_empty(), "{left:?}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_temporary_name_is_known_as_its_files_only() {
        // Names temp_beside gives a trace, here and as another process's
        // would look, are its temporary names; the trace itself, another
        // file's temporary name and a file merely named like one are not.
        let trace = Path::new("/runs/abc/trace.bin");
        assert!(is_temp_beside(trace, &temp_beside(trace)));
        assert!(is_temp_beside(trace, Path::new("/runs/abc/trace.tmp-1-0")));
        assert!(!is_temp_beside(trace, trace));
        let manifest = Path::new("/runs/abc/manifest.json");
        assert!(!is_temp_beside(trace, &temp_beside(manifest)));
        assert!(!is_temp_beside(trace, Path::new("/runs/abc/trace.tmp")));
    }

    #[test]
    fn an_image_holds_its_file_data_compressed() {
        // A file of one repeated line packs into an image smaller than
        // half the file, which an image of the data uncompressed cannot
        // be. Packs a 1 MiB file and compares the image's size with it.
        const FILE_BYTES: usize = 1 << 20;
        let dir = std::env::temp_dir().join(format!("rewind-compressed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let tree = dir.join("tree");
        fs::create_dir_all(&tree).unwrap();
        let line = b"the same line, again and again\n";
        let data: Vec<u8> = line.iter().copied().cycle().take(FILE_BYTES).collect();
        fs::write(tree.join("repeated"), &data).unwrap();

        let image = dir.join("tree.erofs");
        from_dir(&tree, &image).unwrap();
        let size = fs::metadata(&image).unwrap().len();
        assert!(size < FILE_BYTES as u64 / 2, "{size} bytes");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A tree for the key tests: a file, an executable, a symlink, a
    /// hardlink and an empty directory, written in the order `order`
    /// names, so two calls with different orders make the same tree with
    /// different inode numbers and times.
    fn key_tree(root: &Path, order: &[&str]) {
        use std::os::unix::fs::{PermissionsExt, symlink};
        fs::create_dir_all(root.join("bin")).unwrap();
        for part in order {
            match *part {
                "file" => fs::write(root.join("bin/data"), b"data").unwrap(),
                "exe" => {
                    fs::write(root.join("bin/run"), b"#!/bin/sh\n").unwrap();
                    fs::set_permissions(root.join("bin/run"), fs::Permissions::from_mode(0o755))
                        .unwrap();
                }
                "link" => symlink("run", root.join("bin/start")).unwrap(),
                "empty" => fs::create_dir_all(root.join("var/empty")).unwrap(),
                _ => unreachable!("{part}"),
            }
        }
        fs::hard_link(root.join("bin/data"), root.join("bin/data2")).unwrap();
    }

    #[test]
    fn one_tree_has_one_key_and_one_image() {
        // Two copies of a tree, made in different orders a second apart,
        // have different inode numbers and times, which the image leaves
        // out. They have one key, and the images mkfs.erofs makes of them
        // are byte for byte the same, so a key names an image.
        let dir = std::env::temp_dir().join(format!("rewind-dir-key-same-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let first = dir.join("first");
        let second = dir.join("second");
        key_tree(&first, &["file", "exe", "link", "empty"]);
        thread::sleep(std::time::Duration::from_millis(1100));
        key_tree(&second, &["empty", "link", "exe", "file"]);

        assert_eq!(dir_key(&first).unwrap(), dir_key(&second).unwrap());
        let first_image = dir.join("first.erofs");
        let second_image = dir.join("second.erofs");
        from_dir(&first, &first_image).unwrap();
        from_dir(&second, &second_image).unwrap();
        assert_eq!(
            fs::read(&first_image).unwrap(),
            fs::read(&second_image).unwrap()
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_change_the_image_holds_changes_the_key() {
        // Each change mkfs.erofs puts in an image gives the tree another
        // key: a file's bytes, its mode, its name, a symlink's target, a
        // hardlink made a copy, and an empty directory made an empty file.
        // Makes a fresh tree for each change and compares its key with the
        // unchanged tree's.
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir =
            std::env::temp_dir().join(format!("rewind-dir-key-change-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let base = dir.join("base");
        key_tree(&base, &["file", "exe", "link", "empty"]);
        let base_key = dir_key(&base).unwrap();

        type Change = fn(&Path);
        let changes: [(&str, Change); 6] = [
            ("bytes", |t| {
                fs::write(t.join("bin/run"), b"#!/bin/bash\n").unwrap()
            }),
            ("mode", |t| {
                fs::set_permissions(t.join("bin/run"), fs::Permissions::from_mode(0o700)).unwrap()
            }),
            ("name", |t| {
                fs::rename(t.join("bin/run"), t.join("bin/walk")).unwrap()
            }),
            ("target", |t| {
                fs::remove_file(t.join("bin/start")).unwrap();
                symlink("data", t.join("bin/start")).unwrap();
            }),
            ("hardlink", |t| {
                fs::remove_file(t.join("bin/data2")).unwrap();
                fs::write(t.join("bin/data2"), b"data").unwrap();
            }),
            ("kind", |t| {
                fs::remove_dir(t.join("var/empty")).unwrap();
                fs::write(t.join("var/empty"), b"").unwrap();
            }),
        ];
        for (name, change) in changes {
            let tree = dir.join(name);
            key_tree(&tree, &["file", "exe", "link", "empty"]);
            change(&tree);
            assert_ne!(dir_key(&tree).unwrap(), base_key, "{name}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
