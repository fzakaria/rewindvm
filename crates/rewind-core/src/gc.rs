//! Removing what no run uses: cached images no run's manifest names,
//! pages in the page store no keyframe names, the source file caches of
//! runs that are gone, the debuginfod servers' caches no `rewind gdb`
//! session holds, which a later session fetches again as it needs, and
//! the temporary images and import staging directories that processes
//! killed half way left. `rewind remove` and `rewind prune` delete runs
//! and leave images and pages behind, since another run may still use
//! them.
//!
//! Collecting is safe against every other rewind process. It holds the
//! home alone (see [`Home::alone`]), which a process packing an image,
//! executing a run or mounting extras in a shell holds in use, so no image
//! is removed between being packed and the run that boots it writing its
//! manifest. It refuses while a run is executing, for a process that
//! holds no such lock. And it holds the page store alone, which every
//! process that reads or writes a page holds open, so no page is removed
//! that a keyframe being written names.
//!
//! An extras image for `rewind shell --with` is named by no run, and goes
//! like any other unused image: the shell that mounts it holds the home in
//! use for as long as it is open, and the next shell with the same
//! packages packs it again.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rewind_store::{Collected, Collector, PageSet, ZERO_PAGE};
use serde::Deserialize;

use crate::home::Home;
pub use crate::prune::Act;

/// The extension of an image file in the cache.
const IMAGE_EXTENSION: &str = "erofs";

/// An image no run uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    pub path: PathBuf,
    pub bytes: u64,
}

/// What a collection removed, or would.
#[derive(Clone, Debug, Default)]
pub struct Garbage {
    pub images: Vec<Image>,
    pub pages: Collected,
    /// Keyframe files that do not read back, such as ones an older build
    /// of rewind wrote. No build can restore them, so the pages they name
    /// are not kept for them.
    pub unreadable_keyframes: usize,
    /// The source file caches of runs that are no longer in the home.
    pub source_caches: Vec<SourceCacheOrphan>,
    /// The debuginfod servers' caches no session holds.
    pub debuginfod_caches: Vec<crate::debuginfod_cache::Unused>,
    /// What rewind processes that are gone left half made: temporary
    /// files in the image directories and import staging directories.
    pub leftovers: Vec<Leftover>,
}

/// The source file cache of a run that is no longer in the home.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceCacheOrphan {
    pub path: PathBuf,
    /// The disk space the cache's files take.
    pub bytes: u64,
}

/// A file or directory a rewind process that is gone left half made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leftover {
    pub path: PathBuf,
    pub bytes: u64,
}

impl Garbage {
    /// The bytes the images, pages, source file caches, debuginfod caches
    /// and leftovers take.
    pub fn bytes(&self) -> u64 {
        self.image_bytes()
            + self.pages.bytes
            + self.source_cache_bytes()
            + self.debuginfod_bytes()
            + self.leftover_bytes()
    }

    pub fn source_cache_bytes(&self) -> u64 {
        self.source_caches.iter().map(|c| c.bytes).sum()
    }

    pub fn leftover_bytes(&self) -> u64 {
        self.leftovers.iter().map(|l| l.bytes).sum()
    }

    pub fn debuginfod_bytes(&self) -> u64 {
        self.debuginfod_caches.iter().map(|c| c.bytes).sum()
    }

    pub fn image_bytes(&self) -> u64 {
        self.images.iter().map(|i| i.bytes).sum()
    }
}

/// Why collecting removed nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Another rewind process holds the home in use or alone.
    InUse,
    /// A process is executing these runs.
    Executing(Vec<String>),
    /// Another process has the page store open.
    StoreOpen,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::InUse => write!(
                f,
                "another rewind process is packing an image, executing a run, or has a \
                 shell open; collect once it has finished"
            ),
            Refusal::Executing(runs) => write!(
                f,
                "run {} is executing; collect once it has finished",
                runs.join(", ")
            ),
            Refusal::StoreOpen => write!(
                f,
                "another process has the page store open, seeking in a run or the like; \
                 collect once it has finished"
            ),
        }
    }
}

impl std::error::Error for Refusal {}

/// Removes the images and pages no run in the home uses, or with
/// `Act::DryRun` finds them and removes nothing. Refused, removing
/// nothing, while another process may be about to use either; see the
/// module's description.
pub fn collect(home: &Home, act: Act) -> Result<Garbage> {
    let Some(_alone) = home.alone()? else {
        return Err(Refusal::InUse.into());
    };

    // A run executing now may not have named its image or written all its
    // keyframes yet.
    let executing: Vec<String> = run_dirs(home)?
        .into_iter()
        .filter(|dir| crate::run::executing(dir))
        .map(|dir| {
            dir.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    if !executing.is_empty() {
        return Err(Refusal::Executing(executing).into());
    }
    let Some(collector) = Collector::lock(&home.store())? else {
        return Err(Refusal::StoreOpen.into());
    };

    // Every check has passed: find the garbage, then remove the pages,
    // then the images, the source caches and the leftovers, then the
    // debuginfod caches, each of which a session may be holding until the
    // moment it is locked.
    let used_images = used_image_inodes(home)?;
    let images = unused_images_with_used(home, &used_images)?;
    let source_caches = orphan_source_caches(home)?;
    let leftovers = leftovers(home, &used_images)?;
    let (live, unreadable_keyframes) = live_pages(home)?;
    let store_act = match act {
        Act::DryRun => rewind_store::Act::DryRun,
        Act::Remove => rewind_store::Act::Remove,
    };
    let pages = collector
        .collect(&live, store_act)
        .context("collecting the page store")?;
    if act == Act::Remove {
        for image in &images {
            fs::remove_file(&image.path)
                .with_context(|| format!("removing {}", image.path.display()))?;
        }
        for cache in &source_caches {
            fs::remove_dir_all(&cache.path)
                .with_context(|| format!("removing {}", cache.path.display()))?;
        }
        for leftover in &leftovers {
            let path = &leftover.path;
            let removed = if path.is_dir() {
                fs::remove_dir_all(path)
            } else {
                fs::remove_file(path)
            };
            removed.with_context(|| format!("removing {}", path.display()))?;
        }
    }
    let debuginfod_caches = crate::debuginfod_cache::collect(&home.debuginfod_cache(), act)?;
    Ok(Garbage {
        images,
        pages,
        unreadable_keyframes,
        source_caches,
        debuginfod_caches,
        leftovers,
    })
}

/// The source file caches whose run is not in the home, removed or
/// imported elsewhere before `rewind remove` took its cache with it.
fn orphan_source_caches(home: &Home) -> Result<Vec<SourceCacheOrphan>> {
    let entries = match fs::read_dir(home.source_cache()) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).context("reading the source file caches"),
    };
    let mut orphans = Vec::new();
    for entry in entries {
        let entry = entry?;
        if home.runs().join(entry.file_name()).is_dir() {
            continue;
        }
        let path = entry.path();
        let bytes = crate::home::bytes_under(&path);
        orphans.push(SourceCacheOrphan { path, bytes });
    }
    orphans.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(orphans)
}

/// The images in the cache that no run's manifest names, by path. Reads
/// only manifests, so it is cheap enough to say after each removal what
/// collecting would free; it takes no lock, so the answer is as of now.
pub fn unused_images(home: &Home) -> Result<Vec<Image>> {
    let used = used_image_inodes(home)?;
    unused_images_with_used(home, &used)
}

fn used_image_inodes(home: &Home) -> Result<HashSet<(u64, u64)>> {
    // Runs name images by path. Two paths are the same image when they are
    // the same file, which also matches a home reached through a symlink.
    let mut named: HashSet<PathBuf> = HashSet::new();
    for dir in run_dirs(home)? {
        if let Some(image) = named_image(&dir)? {
            named.insert(image);
        }
    }
    for dir in cluster_dirs(home)? {
        for image in cluster_named_images(&dir)? {
            named.insert(image);
        }
    }
    for snap_path in live_snapshot_root_paths(home)? {
        let bytes = match fs::read(&snap_path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "reading registered cluster snapshot {} (fix permissions or remove the file before running gc)",
                        snap_path.display()
                    )
                });
            }
        };
        let (_, images) = crate::cluster_session::decode_saved_snapshot_live_assets(&bytes)
            .with_context(|| {
                format!(
                    "decoding registered cluster snapshot {} (remove corrupt snapshot before running gc)",
                    snap_path.display()
                )
            })?;
        named.extend(images);
    }
    // Fail closed on permission or I/O errors while resolving referenced image
    // paths so inaccessible references never cause GC to delete a live cached
    // target (#1205).
    let mut used = HashSet::new();
    for path in &named {
        match fs::metadata(path) {
            Ok(meta) => {
                used.insert((meta.dev(), meta.ino()));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "checking referenced image {} (fix permissions before running gc)",
                        path.display()
                    )
                });
            }
        }
    }
    Ok(used)
}

fn unused_images_with_used(home: &Home, used: &HashSet<(u64, u64)>) -> Result<Vec<Image>> {
    let mut unused = Vec::new();
    for path in cached_images(home)? {
        let meta = fs::metadata(&path).with_context(|| format!("reading {}", path.display()))?;
        if used.contains(&(meta.dev(), meta.ino())) {
            continue;
        }
        unused.push(Image {
            path,
            bytes: meta.len(),
        });
    }
    unused.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(unused)
}

/// The directories in the home's runs directory.
fn run_dirs(home: &Home) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    let entries = match fs::read_dir(home.runs()) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(dirs),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

/// The one field of a manifest that names the run's image.
#[derive(Deserialize)]
struct Uses {
    spec: UsesSpec,
}

#[derive(Deserialize)]
struct UsesSpec {
    image: Option<PathBuf>,
    #[serde(default)]
    virtio_devices: bool,
}

fn read_uses(dir: &Path) -> Result<Option<UsesSpec>> {
    let path = dir.join(crate::run::MANIFEST);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let uses: Uses = serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "{} does not say which image the run uses; remove the run or the file",
            path.display()
        )
    })?;
    Ok(Some(uses.spec))
}

/// The image the run in `dir` boots, if it has one. A directory with no
/// manifest names none. A manifest that does not say is an error, since
/// collecting could otherwise remove the image the run needs.
fn named_image(dir: &Path) -> Result<Option<PathBuf>> {
    Ok(read_uses(dir)?.and_then(|spec| spec.image))
}

/// Whether a process with id `pid` is alive.
pub(crate) fn alive(pid: u32) -> bool {
    rewind_vmm::process_alive(pid)
}

/// What rewind processes that are gone left half made in the home: the
/// temporary images and scratch files of an image being packed, in the
/// image directories, and the staging directories of imports, in the
/// home's root. Each is named for the process that made it. Collecting
/// holds the home alone, so no process is packing or importing here now;
/// a leftover whose process id is alive, as another program's by now,
/// waits for a later collection.
/// Parses the writer PID from an exact generated spill entry of the form
/// `rewind-{xfer,disk,base}-<pid>-<seq>.bin` (regular file) or
/// `rewind-xfer-<pid>-<seq>.d` (private transfer dir) where `<pid>` and `<seq>`
/// are strictly ASCII decimal integers. Rejects any unrelated user entry (#1069).
fn parse_spill_temp_pid(name: &str, is_dir: bool) -> Option<u32> {
    let (rest, suffix) = if is_dir {
        (name.strip_prefix("rewind-xfer-")?, ".d")
    } else {
        (
            name.strip_prefix("rewind-xfer-")
                .or_else(|| name.strip_prefix("rewind-disk-"))
                .or_else(|| name.strip_prefix("rewind-base-"))?,
            ".bin",
        )
    };
    let stem = rest.strip_suffix(suffix)?;
    let (pid_str, seq_str) = stem.split_once('-')?;
    if pid_str.is_empty()
        || seq_str.is_empty()
        || !pid_str.bytes().all(|b| b.is_ascii_digit())
        || !seq_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    seq_str.parse::<u64>().ok()?;
    pid_str.parse::<u32>().ok()
}

fn leftovers(home: &Home, used_images: &HashSet<(u64, u64)>) -> Result<Vec<Leftover>> {
    let mut found = Vec::new();

    // Temporary images and their scratch files.
    for dir in image_dirs(home)? {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let Some(pid) = crate::image::temp_writer(&path) else {
                continue;
            };
            if alive(pid) || !entry.file_type()?.is_file() {
                continue;
            }
            let bytes = entry.metadata()?.len();
            found.push(Leftover { path, bytes });
        }
    }

    // Import staging directories.
    for entry in fs::read_dir(home.root())? {
        let entry = entry?;
        let path = entry.path();
        let Some(pid) = crate::export::staging_writer(&path) else {
            continue;
        };
        if alive(pid) || !entry.file_type()?.is_dir() {
            continue;
        }
        let bytes = crate::home::bytes_under(&path);
        found.push(Leftover { path, bytes });
    }

    // Stale exported snapshot root markers whose target file was deleted, plus
    // interrupted `.tmp-<pid>-*` marker writes left by dead processes (#1013).
    // Any non-NotFound error (such as EACCES on a live snapshot's parent dir)
    // fails closed so GC never deletes an active root marker.
    match fs::read_dir(home.snapshot_roots()) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                if !entry.file_type()?.is_file() {
                    continue;
                }
                if let Some(pid) = crate::image::temp_writer(&path) {
                    if !alive(pid) {
                        let bytes = entry.metadata()?.len();
                        found.push(Leftover { path, bytes });
                    }
                    continue;
                }
                let target = read_snapshot_root_target(&path)?;
                match fs::metadata(&target) {
                    Ok(meta) if meta.is_file() => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        let bytes = entry.metadata()?.len();
                        found.push(Leftover { path, bytes });
                    }
                    Err(e) => {
                        return Err(e).with_context(|| {
                            format!(
                                "checking registered cluster snapshot {} (fix permissions or remove the file before running gc)",
                                target.display()
                            )
                        });
                    }
                    Ok(_) => {
                        anyhow::bail!(
                            "registered cluster snapshot path {} is not a regular file",
                            target.display()
                        );
                    }
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("reading exported snapshot roots"),
    }

    // Interrupted cross-process disk transfer files (`rewind-xfer-<pid>-<seq>.bin`)
    // and pre-unlink spill/clone files (`rewind-disk-`/`rewind-base-`) left
    // behind in the spill directory by dead processes (#1020, #1069). Validate
    // the exact filename grammar and preserve any referenced live image inode.
    match fs::read_dir(home.disks()) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                let ft = entry.file_type()?;
                let is_dir = ft.is_dir();
                if !ft.is_file() && !is_dir {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if let Some(pid) = parse_spill_temp_pid(name, is_dir)
                    && !alive(pid)
                {
                    if is_dir {
                        if dir_contains_used_image(&path, used_images)? {
                            continue;
                        }
                        let bytes = crate::home::bytes_under(&path);
                        found.push(Leftover { path, bytes });
                    } else {
                        let meta = entry.metadata()?;
                        if used_images.contains(&(meta.dev(), meta.ino())) {
                            continue;
                        }
                        found.push(Leftover {
                            path,
                            bytes: meta.len(),
                        });
                    }
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("reading virtual disk spill directory"),
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

/// Returns true if `dir` (or any nested subdirectory) contains a file whose
/// `(dev, ino)` is referenced by `used_images`. Fails closed on any unreadable
/// directory or entry (#1156).
fn dir_contains_used_image(dir: &Path, used_images: &HashSet<(u64, u64)>) -> Result<bool> {
    for entry in fs::read_dir(dir)
        .with_context(|| format!("inspecting spill transfer directory {}", dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        let sym_meta = fs::symlink_metadata(&path)
            .with_context(|| format!("stat entry {} inside spill directory", path.display()))?;
        let ft = sym_meta.file_type();
        if ft.is_dir() {
            if dir_contains_used_image(&path, used_images)? {
                return Ok(true);
            }
        } else if ft.is_file() {
            if used_images.contains(&(sym_meta.dev(), sym_meta.ino())) {
                return Ok(true);
            }
        } else if ft.is_symlink()
            && let Ok(target_meta) = fs::metadata(&path)
            && used_images.contains(&(target_meta.dev(), target_meta.ino()))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The directories images are cached in: the cache's top, where the
/// first way of building images kept them, and the directory of each way
/// since.
fn image_dirs(home: &Home) -> Result<Vec<PathBuf>> {
    let mut dirs = vec![home.image_cache()];
    for entry in fs::read_dir(home.image_cache())? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

/// Every image file in the cache, in each of its directories.
fn cached_images(home: &Home) -> Result<Vec<PathBuf>> {
    let mut images = Vec::new();
    for dir in image_dirs(home)? {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let is_image = path.extension().is_some_and(|e| e == IMAGE_EXTENSION);
            if is_image && entry.file_type()?.is_file() {
                images.push(path);
            }
        }
    }
    Ok(images)
}

/// Every page a keyframe in the home names, and how many keyframe files
/// do not read back. A fork reads keyframes from the directories of the
/// runs it shares them with, so every run directory's keyframes count,
/// the recorded ones and the kept ones, read one file at a time.
fn live_pages(home: &Home) -> Result<(PageSet, usize)> {
    let mut live = PageSet::default();
    let unreadable = 0;
    for dir in run_dirs(home)? {
        let uses = read_uses(&dir)?;
        let recorded = dir.join(crate::keyframes::DIR);
        let kept = recorded.join(crate::keyframes::KEPT);
        for keyframes in [recorded, kept] {
            let entries = match fs::read_dir(&keyframes) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(e).with_context(|| format!("reading {}", keyframes.display()));
                }
            };
            for entry in entries {
                let path = entry?.path();
                let is_keyframe = path
                    .extension()
                    .is_some_and(|e| e == crate::keyframes::EXTENSION);
                if !is_keyframe {
                    continue;
                }
                let bytes =
                    fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
                let kf = crate::keyframes::decode(&bytes).with_context(|| {
                    format!(
                        "decoding standalone keyframe {} (repair or remove corrupt keyframe before running gc)",
                        path.display()
                    )
                })?;
                if let Some(spec) = uses.as_ref() {
                    crate::keyframes::validate_standalone_virtio(spec.virtio_devices, &kf)
                        .with_context(|| {
                            format!(
                                "validating standalone keyframe {} against manifest (repair or remove corrupt keyframe before running gc)",
                                path.display()
                            )
                        })?;
                }
                live.extend(
                    kf.pages
                        .into_iter()
                        .map(|(_, hash)| hash)
                        .filter(|hash| *hash != ZERO_PAGE),
                );
            }
        }
    }
    for dir in cluster_dirs(home)? {
        let (hashes, _) = crate::cluster::scan_cluster_dir_keyframes(&dir)?;
        live.extend(hashes);
    }
    for snap_path in live_snapshot_root_paths(home)? {
        let bytes = match fs::read(&snap_path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "reading registered cluster snapshot {} (fix permissions or remove the file before running gc)",
                        snap_path.display()
                    )
                });
            }
        };
        let (hashes, _) = crate::cluster_session::decode_saved_snapshot_live_assets(&bytes)
            .with_context(|| {
                format!(
                    "decoding registered cluster snapshot {} (remove corrupt snapshot before running gc)",
                    snap_path.display()
                )
            })?;
        live.extend(hashes);
    }
    Ok((live, unreadable))
}

fn read_snapshot_root_target(marker: &Path) -> Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let bytes = fs::read(marker)
        .with_context(|| format!("reading snapshot root marker {}", marker.display()))?;
    if bytes.is_empty() {
        anyhow::bail!("snapshot root marker {} is empty", marker.display());
    }
    let expected_name = format!("{}.root", blake3::hash(&bytes).to_hex());
    let actual_name = marker.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if actual_name != expected_name {
        anyhow::bail!(
            "snapshot root marker {} is damaged (content digest mismatch; expected {expected_name}); repair or remove the marker before running gc",
            marker.display()
        );
    }
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

fn live_snapshot_root_paths(home: &Home) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let entries = match fs::read_dir(home.snapshot_roots()) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(paths),
        Err(e) => return Err(e).context("reading exported snapshot roots"),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        if crate::image::temp_writer(&path).is_some() {
            continue;
        }
        let target = read_snapshot_root_target(&path)?;
        match fs::metadata(&target) {
            Ok(meta) if meta.is_file() => paths.push(target),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "checking registered cluster snapshot {} (fix permissions or remove the file before running gc)",
                        target.display()
                    )
                });
            }
            Ok(_) => {
                anyhow::bail!(
                    "registered cluster snapshot path {} is not a regular file",
                    target.display()
                );
            }
        }
    }
    Ok(paths)
}

fn cluster_dirs(home: &Home) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    let entries = match fs::read_dir(home.clusters()) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(dirs),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

fn cluster_named_images(dir: &Path) -> Result<Vec<PathBuf>> {
    let nodes_dir = dir.join(rewind_trace::cluster::CLUSTER_NODES_DIR);
    let mut images = Vec::new();
    match fs::read_dir(&nodes_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                if entry.file_type()?.is_dir()
                    && let Some(image) = named_image(&entry.path())?
                {
                    images.push(image);
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let manifest_path = dir.join(rewind_trace::cluster::CLUSTER_MANIFEST);
    match fs::read(&manifest_path) {
        Ok(bytes) => {
            images.extend(
                crate::cluster::extract_cluster_manifest_images(&bytes).with_context(|| {
                    format!(
                        "{} does not say which images the cluster uses; remove the cluster or the file",
                        manifest_path.display()
                    )
                })?,
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| format!("reading {}", manifest_path.display()));
        }
    }
    // Also mark any `disk.base_image` referenced directly inside recorded `.ckf`
    // keyframes so base images stay protected even if manifest JSON omitted them (#1012),
    // while validating the keyframe sequence's RAM chains against `cluster.json` (#1422).
    let (_, ckf_images) = crate::cluster::scan_cluster_dir_keyframes(dir)?;
    images.extend(ckf_images);
    Ok(images)
}

#[cfg(test)]
mod tests {
    // collect() over a temporary home holding hand-made runs: manifests
    // that name only their image, keyframes that hold only pages, images
    // in both layouts of the images directory, and pages in a real page
    // store. Checks what goes, what stays, what a dry run leaves, and
    // when collecting refuses and removes nothing.
    use super::*;
    use rewind_store::{Hash, Store};
    use rewind_vmm::snapshot::Keyframe;

    const PAGE: usize = 4096;

    /// A process id above any Linux gives out, so no process has it.
    const NO_PROCESS: u32 = u32::MAX;

    /// A fresh home for one test.
    fn home(name: &str) -> Home {
        let root = std::env::temp_dir().join(format!("rewind-gc-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        Home::at(root).unwrap()
    }

    /// An image file of `len` bytes at `path`.
    fn image(path: &Path, len: usize) -> PathBuf {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![1u8; len]).unwrap();
        path.to_path_buf()
    }

    /// A run directory whose manifest names `image`, with a keyframe at
    /// each step of `keyframes` naming its pages.
    fn run(home: &Home, id: &str, image: Option<&Path>, keyframes: &[(u64, &[Hash])]) -> PathBuf {
        let dir = home.runs().join(id);
        fs::create_dir_all(&dir).unwrap();
        let manifest = serde_json::json!({ "id": id, "spec": { "image": image } });
        fs::write(dir.join(crate::run::MANIFEST), manifest.to_string()).unwrap();
        for (step, pages) in keyframes {
            let mut kf = Keyframe::default();
            kf.step = *step;
            kf.pages = pages.iter().zip(0..).map(|(h, i)| (i, *h)).collect();
            crate::keyframes::save(&dir, &kf).unwrap();
        }
        dir
    }

    /// Stores a page for each fill and returns their hashes.
    fn pages(home: &Home, fills: &[u8]) -> Vec<Hash> {
        let mut store = Store::open(&home.store()).unwrap();
        let hashes = fills
            .iter()
            .map(|f| {
                let mut page = vec![0u8; PAGE];
                page[..64].fill(*f);
                store.put(&page).unwrap()
            })
            .collect();
        store.sync().unwrap();
        hashes
    }

    /// `collect` once the locks a test let go of are free (see
    /// [`crate::settle`]).
    fn settled(home: &Home, act: Act) -> Garbage {
        crate::settle::settle("collecting without a refusal", || {
            match collect(home, act) {
                Ok(garbage) => Some(garbage),
                Err(e) if e.downcast_ref::<Refusal>().is_some() => None,
                Err(e) => panic!("collecting failed: {e:#}"),
            }
        })
    }

    /// Waits until `collect` refuses with `expected`. A lock the test let
    /// go of may still look held for a moment (see [`crate::settle`]) and
    /// make `collect` refuse for that reason first.
    fn refused_with(home: &Home, act: Act, expected: Refusal) {
        let what = format!("collecting to refuse with {expected:?}");
        crate::settle::settle(&what, || {
            (refusal(collect(home, act)) == expected).then_some(())
        });
    }

    /// The refusal `collect` failed with.
    fn refusal(result: Result<Garbage>) -> Refusal {
        let err = result.expect_err("collecting should refuse");
        err.downcast_ref::<Refusal>()
            .unwrap_or_else(|| panic!("not a refusal: {err:#}"))
            .clone()
    }

    #[test]
    fn images_no_run_names_go_from_either_layout() {
        // Two runs name an image each, one in images/2 and one in the
        // older top-level images directory. The unused image beside each,
        // and an extras image no run names, go; a dry run names them and
        // deletes nothing. A temporary file named for process 1, which
        // is alive, is no image and stays.
        let home = home("images");
        let top = home.root().join("images");
        let used_new = image(&home.images().join("store-a.erofs"), 10);
        let used_old = image(&top.join("store-b.erofs"), 20);
        let unused_new = image(&home.images().join("store-c.erofs"), 30);
        let unused_old = image(&top.join("0123abcd.erofs"), 40);
        let extras = image(&home.images().join("extras-d.erofs"), 50);
        let leftover = image(&home.images().join("store-e.tmp-1-0"), 60);
        run(&home, "r1", Some(&used_new), &[]);
        run(&home, "r2", Some(&used_old), &[]);
        run(&home, "r3", None, &[]);

        let planned = settled(&home, Act::DryRun);
        let mut named: Vec<(PathBuf, u64)> = planned
            .images
            .iter()
            .map(|i| (i.path.clone(), i.bytes))
            .collect();
        named.sort();
        let mut expected = vec![
            (unused_new.clone(), 30),
            (unused_old.clone(), 40),
            (extras.clone(), 50),
        ];
        expected.sort();
        assert_eq!(named, expected);
        assert_eq!(planned.bytes(), 120);
        assert!(unused_new.exists() && unused_old.exists() && extras.exists());

        let collected = settled(&home, Act::Remove);
        assert_eq!(collected.images.len(), 3);
        assert!(!unused_new.exists() && !unused_old.exists() && !extras.exists());
        assert!(used_new.exists() && used_old.exists() && leftover.exists());
        fs::remove_dir_all(home.root()).unwrap();
    }

    #[test]
    fn leftovers_of_processes_that_are_gone_go() {
        // A process killed while it packed an image leaves its temporary
        // image and scratch files in the image directories, and one
        // killed while it imported leaves its staging directory. Those
        // named for a process that is gone go, and a dry run names them
        // and removes nothing. Those named for a live process stay, as
        // do files and directories that are no rewind process's.
        let home = home("leftovers");
        let top = home.root().join("images");
        let here = std::process::id();
        let gone = [
            image(
                &home.images().join(format!("store-a.tmp-{NO_PROCESS}-0")),
                10,
            ),
            image(
                &home
                    .images()
                    .join(format!("store-a.tmp-{NO_PROCESS}-0.tar")),
                20,
            ),
            image(&top.join(format!("root.tmp-{NO_PROCESS}-3")), 30),
        ];
        let staging = home.root().join(format!("importing-{NO_PROCESS}"));
        image(&staging.join("trace.bin"), 40);
        let kept = [
            image(&home.images().join(format!("store-b.tmp-{here}-0")), 50),
            image(&home.images().join("notes.txt"), 60),
            image(
                &home
                    .root()
                    .join(format!("importing-{here}"))
                    .join("trace.bin"),
                70,
            ),
            image(&home.root().join("importing-notes").join("readme"), 80),
        ];

        let planned = settled(&home, Act::DryRun);
        let mut named: Vec<PathBuf> = planned.leftovers.iter().map(|l| l.path.clone()).collect();
        named.sort();
        let mut expected = gone.to_vec();
        expected.push(staging.clone());
        expected.sort();
        assert_eq!(named, expected);
        assert!(planned.bytes() >= 60);
        assert!(expected.iter().all(|path| path.exists()));

        let collected = settled(&home, Act::Remove);
        assert_eq!(collected.leftovers.len(), expected.len());
        assert!(expected.iter().all(|path| !path.exists()));
        assert!(kept.iter().all(|path| path.exists()));
        fs::remove_dir_all(home.root()).unwrap();
    }

    #[test]
    fn pages_no_keyframe_names_go() {
        // r names pages 0 and 1, and its fork f reads r's keyframes and
        // names page 2 in its own and page 3 in one kept where something
        // looked inside f. Page 4 is named by no keyframe and goes.
        // A dry run counts the same and removes nothing.
        let home = home("pages");
        let hashes = pages(&home, &[1, 2, 3, 4, 5]);
        run(
            &home,
            "r",
            None,
            &[(256, &hashes[..1]), (512, &hashes[1..2])],
        );
        let fork = run(&home, "f", None, &[(1024, &hashes[2..3])]);
        let mut looked = Keyframe::default();
        looked.step = 1500;
        looked.parent = Some(1024);
        looked.pages = vec![(0, hashes[3])];
        crate::keyframes::keep(&fork, &looked).unwrap();

        let planned = settled(&home, Act::DryRun);
        assert_eq!(planned.pages.pages, 1);
        assert!(planned.pages.bytes > 0);
        assert_eq!(planned.unreadable_keyframes, 0);
        assert!(Store::open(&home.store()).unwrap().contains(&hashes[4]));

        let collected = settled(&home, Act::Remove);
        assert_eq!(collected.pages, planned.pages);
        let store = Store::open(&home.store()).unwrap();
        let mut out = vec![0u8; PAGE];
        for hash in &hashes[..4] {
            store.get(hash, &mut out).unwrap();
        }
        assert!(!store.contains(&hashes[4]));
        drop(store);
        fs::remove_dir_all(home.root()).unwrap();
    }

    #[test]
    fn gc_fails_closed_on_corrupt_standalone_keyframe_and_v2_trailer() {
        let home = home("corrupt-kf-fail-closed");
        let hashes = pages(&home, &[1, 2, 3]);
        let r = run(&home, "r", None, &[(256, &hashes[..1])]);

        // Write a valid v3 keyframe referencing page 1, then corrupt its VirtIO trailer.
        let mut kf2 = Keyframe::default();
        kf2.step = 512;
        kf2.pages = vec![(0, hashes[1])];
        kf2.set_virtio_state(rewind_vmm::virtio_mmio::VirtioDevicesSnapshot {
            fs: Some(rewind_vmm::virtio_fs::VirtioFs::new(0x1000_0000, 4 << 20)),
            blk: Some(rewind_vmm::virtio_blk::VirtioBlk::new(16 << 20).snapshot()),
            console: Some(rewind_vmm::virtio_console::VirtioConsole::new().snapshot()),
            rng: Some(rewind_vmm::virtio_rng::VirtioRng::new([9u8; 32]).snapshot()),
            ..Default::default()
        });
        let good_bytes = crate::keyframes::encode(&kf2).unwrap();

        // 1. Standalone 1-byte flip inside the VirtIO trailer (no trailing byte)
        //    corrupts next_used != next_avail and must fail closed in both decode and GC.
        let mut flipped = good_bytes.clone();
        *flipped.last_mut().unwrap() ^= 0xff;
        assert!(
            crate::keyframes::decode(&flipped).is_err(),
            "1-byte VirtIO trailer corruption must fail decode"
        );
        let kf_path = r.join(crate::keyframes::DIR).join("0000000000000512.kf");
        fs::write(&kf_path, &flipped).unwrap();

        // GC must refuse to run and must NOT sweep page 1 or page 2.
        let err = collect(&home, Act::Remove).expect_err(
            "GC must fail closed on 1-byte corrupt v3 VirtIO trailer without trailing garbage",
        );
        assert!(format!("{err:#}").contains("decoding standalone keyframe"), "{err:#}");
        let store = Store::open(&home.store()).unwrap();
        assert!(store.contains(&hashes[0]));
        assert!(store.contains(&hashes[1]));
        assert!(store.contains(&hashes[2]));
        drop(store);

        // 2. Trailing garbage alone must also fail closed in both decode and GC.
        let mut trailing = good_bytes;
        trailing.push(0x42);
        assert!(crate::keyframes::decode(&trailing).is_err());
        fs::write(&kf_path, &trailing).unwrap();
        let err = collect(&home, Act::Remove)
            .expect_err("GC must fail closed when a standalone keyframe has trailing garbage");
        assert!(format!("{err:#}").contains("decoding standalone keyframe"), "{err:#}");
        let store = Store::open(&home.store()).unwrap();
        assert!(store.contains(&hashes[0]));
        assert!(store.contains(&hashes[1]));
        assert!(store.contains(&hashes[2]));
        drop(store);
        fs::remove_dir_all(home.root()).unwrap();
    }

    #[test]
    fn gc_and_restore_share_standalone_virtio_manifest_validation() {
        let home = home("standalone-virtio-manifest-parity");
        let hashes = pages(&home, &[1, 2]);
        let dir = home.runs().join("r");
        fs::create_dir_all(&dir).unwrap();

        let standalone_v3 = rewind_vmm::virtio_mmio::VirtioDevicesSnapshot {
            vsock: Some(rewind_vmm::virtio_vsock::VirtioVsock::default().snapshot()),
            console: Some(rewind_vmm::virtio_console::VirtioConsole::new().snapshot()),
            rng: Some(rewind_vmm::virtio_rng::VirtioRng::new([7u8; 32]).snapshot()),
            ..Default::default()
        };

        // 1. virtio_devices=true run with valid v3 standalone keyframe passes both validator and GC.
        fs::write(
            dir.join(crate::run::MANIFEST),
            serde_json::json!({ "id": "r", "spec": { "image": null, "virtio_devices": true } })
                .to_string(),
        )
        .unwrap();
        let mut good_kf = Keyframe::default();
        good_kf.step = 256;
        good_kf.pages = vec![(0, hashes[0])];
        good_kf.set_virtio_state(standalone_v3.clone());
        assert!(crate::keyframes::validate_standalone_virtio(true, &good_kf).is_ok());
        crate::keyframes::save(&dir, &good_kf).unwrap();
        let planned = settled(&home, Act::DryRun);
        assert_eq!(planned.pages.pages, 1);

        // 2. virtio_devices=true run with missing VirtIO (v1) keyframe fails both validator and GC.
        let mut missing_kf = Keyframe::default();
        missing_kf.step = 256;
        missing_kf.pages = vec![(0, hashes[0])];
        assert!(crate::keyframes::validate_standalone_virtio(true, &missing_kf).is_err());
        crate::keyframes::save(&dir, &missing_kf).unwrap();
        assert!(collect(&home, Act::DryRun).is_err());

        // 3. virtio_devices=true run with unexpected blk device fails both validator and GC.
        let mut extra_blk = good_kf.clone();
        let mut bad_virtio = standalone_v3.clone();
        bad_virtio.blk = Some(rewind_vmm::virtio_blk::VirtioBlk::new(16 << 20).snapshot());
        extra_blk.set_virtio_state(bad_virtio);
        assert!(crate::keyframes::validate_standalone_virtio(true, &extra_blk).is_err());
        crate::keyframes::save(&dir, &extra_blk).unwrap();
        assert!(collect(&home, Act::DryRun).is_err());

        // 4. Legacy virtio_devices=false run with v3 keyframe fails both validator and GC.
        fs::write(
            dir.join(crate::run::MANIFEST),
            serde_json::json!({ "id": "r", "spec": { "image": null } }).to_string(),
        )
        .unwrap();
        assert!(crate::keyframes::validate_standalone_virtio(false, &good_kf).is_err());
        crate::keyframes::save(&dir, &good_kf).unwrap();
        assert!(collect(&home, Act::DryRun).is_err());

        fs::remove_dir_all(home.root()).unwrap();
    }

    #[test]
    fn source_caches_of_runs_that_are_gone_go() {
        // Runs r and gone each had source files cached, and gone's
        // directory was since removed: gone's cache goes, r's stays, and a
        // dry run names the one and removes nothing. The dry run and the
        // removal both count the disk space gone's cache takes in the
        // bytes they free.
        use crate::source_cache::{Entry, SourceCache, Version};
        let home = home("source-caches");
        run(&home, "r", None, &[]);
        let file = Entry::File(b"int x;\n".to_vec());
        for id in ["r", "gone"] {
            SourceCache::of(&home, id)
                .put(Version::Original, "/src/a.c", &file)
                .unwrap();
        }
        let gone = home.source_cache().join("gone");
        let orphan = SourceCacheOrphan {
            path: gone.clone(),
            bytes: crate::home::bytes_under(&gone),
        };
        assert!(orphan.bytes > 0);

        let planned = settled(&home, Act::DryRun);
        assert_eq!(planned.source_caches, vec![orphan.clone()]);
        assert_eq!(planned.bytes(), orphan.bytes);
        assert!(gone.exists());

        let collected = settled(&home, Act::Remove);
        assert_eq!(collected.source_caches, vec![orphan.clone()]);
        assert_eq!(collected.bytes(), orphan.bytes);
        assert!(!gone.exists());
        let kept = SourceCache::of(&home, "r").get(Version::Original, "/src/a.c");
        assert_eq!(kept, Some(file));
        fs::remove_dir_all(home.root()).unwrap();
    }

    #[test]
    fn an_executing_run_refuses_and_removes_nothing() {
        // While a process executes run u, which may not have named its
        // pages or even its image yet, collecting refuses and leaves the
        // unused image and page. Once the execution ends, interrupted or
        // not, collecting goes ahead.
        let home = home("executing");
        let unused = image(&home.images().join("store-x.erofs"), 10);
        let hashes = pages(&home, &[1]);
        let dir = run(&home, "u", None, &[]);
        let executing = crate::run::lock_executing(&dir).unwrap();

        for act in [Act::DryRun, Act::Remove] {
            refused_with(&home, act, Refusal::Executing(vec!["u".into()]));
        }
        assert!(unused.exists());
        assert!(Store::open(&home.store()).unwrap().contains(&hashes[0]));

        drop(executing);
        settled(&home, Act::Remove);
        assert!(!unused.exists());
        fs::remove_dir_all(home.root()).unwrap();
    }

    #[test]
    fn a_home_in_use_refuses() {
        // A process packing an image or about to start a run holds the
        // home in use, and collecting refuses until it lets go.
        let home = home("in-use");
        let unused = image(&home.images().join("store-x.erofs"), 10);
        let in_use = home.in_use().unwrap();
        refused_with(&home, Act::Remove, Refusal::InUse);
        assert!(unused.exists());
        drop(in_use);
        settled(&home, Act::Remove);
        assert!(!unused.exists());
        fs::remove_dir_all(home.root()).unwrap();
    }

    #[test]
    fn an_open_page_store_refuses() {
        // A process seeking in a run has the page store open and may be
        // about to read any page, so collecting refuses, images included.
        let home = home("store-open");
        let unused = image(&home.images().join("store-x.erofs"), 10);
        let store = Store::open(&home.store()).unwrap();
        refused_with(&home, Act::Remove, Refusal::StoreOpen);
        assert!(unused.exists());
        drop(store);
        fs::remove_dir_all(home.root()).unwrap();
    }

    #[test]
    fn cluster_v3_keyframes_disk_images_and_exported_snapshots_are_protected() {
        use rewind_vmm::cluster::{ClusterKeyframe, ClusterNodeKeyframe};
        use rewind_vmm::disk::{DiskFaultConfig, DiskSnapshot, DiskStats};
        use rewind_vmm::net::{NetSwitch, NetSwitchConfig, NetSwitchState};

        let empty_switch = || NetSwitch::new(NetSwitchConfig::default()).snapshot();

        let home = home("cluster-gc-roots");
        // Pages:
        // 0: RAM page referenced only by a legacy v3 cluster keyframe (.ckf)
        // 1: disk page referenced only by an exported v4 cluster snapshot
        // 2: unreferenced garbage page (should be swept)
        let hashes = pages(&home, &[11, 22, 33]);

        // Images in home.images():
        // - disk_base.erofs: referenced only as a cluster node's `disk_image`
        // - kf_only_base.erofs: referenced ONLY by `DiskSnapshot.base_image` in an
        //   exported snapshot whose manifest node omits `disk_image` (#1012)
        // - unused.erofs: unreferenced (should be swept)
        let disk_base = image(&home.images().join("disk-base.erofs"), 64);
        let kf_only_base = image(&home.images().join("kf-only-base.erofs"), 64);
        let unused_img = image(&home.images().join("unused.erofs"), 64);

        // Create a recorded cluster with a manifest naming `disk_image` and a legacy v3 .ckf.
        let cdir = home.clusters().join("c1");
        let ckf_dir = cdir.join(rewind_trace::cluster::CLUSTER_KEYFRAMES_DIR);
        fs::create_dir_all(&ckf_dir).unwrap();
        let disk_base_hash =
            blake3::Hash::from(rewind_vmm::disk::hash_file(&disk_base).unwrap()).to_hex().to_string();
        let mut cluster_manifest = crate::cluster_session::test_cluster_manifest(&["db"]);
        cluster_manifest.nodes[0].disk_image = Some(disk_base.clone());
        cluster_manifest.nodes[0].disk_image_hash = Some(disk_base_hash);
        fs::write(
            cdir.join(rewind_trace::cluster::CLUSTER_MANIFEST),
            serde_json::to_string(&cluster_manifest).unwrap(),
        )
        .unwrap();

        // Hand-serialize a v3 ClusterKeyframe whose node 0 holds RAM page `hashes[0]`
        // and a v3 inline DiskSnapshot (no `backing_file_bytes` field).
        #[derive(serde::Serialize)]
        struct V3DiskStats {
            capacity_bytes: u64,
            reads: u64,
            writes: u64,
            fua_writes: u64,
            flushes: u64,
            bytes_read: u64,
            bytes_written: u64,
            committed_blocks: u64,
            dirty_sectors: u64,
            dirty_dropped_on_crash: u64,
            power_losses: u64,
            partial_flushed_on_crash: u64,
            torn_sectors_on_crash: u64,
            io_errors_injected: u64,
            total_delay_ns: u64,
        }
        #[derive(serde::Serialize)]
        struct V3DiskSnap {
            capacity_bytes: u64,
            committed: Vec<(u64, Vec<u8>)>,
            dirty: Vec<(u64, Vec<u8>)>,
            stats: V3DiskStats,
            faults: DiskFaultConfig,
            rng_state: u64,
        }
        #[derive(serde::Serialize)]
        struct V3NodeKf {
            keyframe: Option<Keyframe>,
            idle: bool,
            net_rx_pending: bool,
            cluster_ns: u64,
            boot_cluster_ns: u64,
            local_base_ns: u64,
            boot_count: u32,
            step_base: u64,
            exited: bool,
            paused: bool,
            clock_drift_ppm: Option<i32>,
            reset_switches_next: bool,
            reset_io_next: bool,
            disk: Option<V3DiskSnap>,
            pending_rx: Vec<rewind_vmm::net::InFlightFrame>,
        }
        #[derive(serde::Serialize)]
        struct V3Ckf {
            cluster_step: u64,
            cluster_ns: u64,
            parent: Option<u64>,
            switch: NetSwitchState,
            nodes: Vec<V3NodeKf>,
        }

        let mut v3_kf = Keyframe::default();
        v3_kf.pages = vec![(0, hashes[0])];
        let v3_ckf = V3Ckf {
            cluster_step: 10,
            cluster_ns: 1000,
            parent: None,
            switch: empty_switch(),
            nodes: vec![V3NodeKf {
                keyframe: Some(v3_kf),
                idle: false,
                net_rx_pending: false,
                cluster_ns: 1000,
                boot_cluster_ns: 0,
                local_base_ns: 0,
                boot_count: 1,
                step_base: 0,
                exited: false,
                paused: false,
                clock_drift_ppm: None,
                reset_switches_next: false,
                reset_io_next: false,
                disk: Some(V3DiskSnap {
                    capacity_bytes: 4096,
                    committed: Vec::new(),
                    dirty: Vec::new(),
                    stats: V3DiskStats {
                        capacity_bytes: 4096,
                        reads: 0,
                        writes: 0,
                        fua_writes: 0,
                        flushes: 0,
                        bytes_read: 0,
                        bytes_written: 0,
                        committed_blocks: 0,
                        dirty_sectors: 0,
                        dirty_dropped_on_crash: 0,
                        power_losses: 0,
                        partial_flushed_on_crash: 0,
                        torn_sectors_on_crash: 0,
                        io_errors_injected: 0,
                        total_delay_ns: 0,
                    },
                    faults: DiskFaultConfig::default(),
                    rng_state: 0,
                }),
                pending_rx: Vec::new(),
            }],
        };
        let mut v3_bytes = b"rwckeyf\0".to_vec();
        v3_bytes.extend_from_slice(&3u32.to_le_bytes());
        v3_bytes.extend_from_slice(&bincode::serialize(&v3_ckf).unwrap());
        fs::write(ckf_dir.join("0000000000000010.ckf"), v3_bytes).unwrap();

        // Create an exported v4 cluster snapshot with a trailing space in its
        // filename (verifying #854 exact path bytes without trimming) referencing
        // disk page `hashes[1]`, and register it under `home.snapshot_roots()`.
        use std::collections::BTreeSet;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        let exported_snap = home.root().join("exported snapshot ");
        let exported_ckf = ClusterKeyframe {
            cluster_step: 20,
            cluster_ns: 2000,
            parent: None,
            switch: empty_switch(),
            nodes: vec![ClusterNodeKeyframe {
                keyframe: None,
                idle: false,
                net_rx_pending: false,
                cluster_ns: 2000,
                boot_cluster_ns: 0,
                local_base_ns: 0,
                boot_count: 1,
                step_base: 0,
                exited: false,
                paused: false,
                clock_drift_ppm: None,
                reset_switches_next: false,
                reset_io_next: false,
                disk: Some(DiskSnapshot {
                    capacity_bytes: 4096,
                    base_image: Some(kf_only_base.clone()),
                    base_image_hash: Some(rewind_vmm::disk::hash_file(&kf_only_base).unwrap()),
                    committed_hashes: vec![(0, hashes[1])],
                    dirty_hashes: Vec::new(),
                    stats: DiskStats::default(),
                    faults: DiskFaultConfig::default(),
                    rng_state: 0,
                }),
                pending_rx: Vec::new(),
                pending_vsock_responses: Vec::new(),
                coverage_carry: None,
            }],
            switch_config: None,
        };
        let exported_manifest = crate::cluster_session::test_cluster_manifest(&["db"]);
        let exported = crate::cluster_session::SavedClusterSnapshot {
            manifest_json: serde_json::to_string(&exported_manifest).unwrap(),
            keyframes: vec![exported_ckf],
            node_encoders: vec![None],
            node_kf_parents: vec![None],
            node_kf_boots: vec![1],
            next_kf_ns: 0,
            recorded_faults_json: "[]".into(),
            node_records: vec![Vec::new()],
            net_events_json: "[]".into(),
            statuses: vec![None],
            buffers: vec![crate::cluster_session::NodeBuffers::default()],
            signals: Vec::new(),
            consumed_signals: BTreeSet::new(),
            cluster_ns: 2000,
            cluster_step: 20,
        };
        let encode_v4 = |snap: &crate::cluster_session::SavedClusterSnapshot| {
            let mut out = crate::cluster_session::SAVED_SNAP_MAGIC.to_vec();
            out.extend_from_slice(&crate::cluster_session::SAVED_SNAP_VERSION_V4.to_le_bytes());
            out.extend_from_slice(&bincode::serialize(snap).unwrap());
            out
        };
        let snap_bytes = encode_v4(&exported);
        fs::write(&exported_snap, &snap_bytes).unwrap();
        let path_bytes = exported_snap.as_os_str().as_bytes();
        let root_file = home
            .snapshot_roots()
            .join(format!("{}.root", blake3::hash(path_bytes).to_hex()));
        fs::create_dir_all(home.snapshot_roots()).unwrap();
        fs::write(&root_file, path_bytes).unwrap();

        // Removing read permission on a live exported snapshot must make GC
        // fail closed instead of sweeping its pages (#853).
        fs::set_permissions(&exported_snap, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(
            collect(&home, Act::DryRun).is_err(),
            "GC must fail closed when a live exported snapshot is unreadable"
        );
        fs::set_permissions(&exported_snap, fs::Permissions::from_mode(0o644)).unwrap();

        // Damaging 1 byte of the snapshot root marker must make GC fail closed
        // instead of treating ENOENT on the truncated path as deletion (#860).
        fs::write(&root_file, &path_bytes[..path_bytes.len() - 1]).unwrap();
        assert!(
            collect(&home, Act::DryRun).is_err(),
            "GC must fail closed when a snapshot root marker is damaged"
        );
        fs::write(&root_file, path_bytes).unwrap();

        // Damaging 1 byte of a recorded .ckf header must make GC fail closed (#861).
        let ckf_path = ckf_dir.join("0000000000000010.ckf");
        let orig_ckf = fs::read(&ckf_path).unwrap();
        let mut damaged_ckf = orig_ckf.clone();
        damaged_ckf[0] ^= 0xFF;
        fs::write(&ckf_path, &damaged_ckf).unwrap();
        assert!(
            collect(&home, Act::DryRun).is_err(),
            "GC must fail closed when a recorded .ckf keyframe is unreadable"
        );
        fs::write(&ckf_path, &orig_ckf).unwrap();

        // Damaging embedded manifest_json inside an exported snapshot (invalid
        // JSON, missing `nodes`, typo in required `spec` / `image` key, or
        // `disk_image_hash` without `disk_image`) must fail closed (#859, #1012, #1068, #1134, #1357).
        let mut half_pair_manifest = exported_manifest.clone();
        half_pair_manifest.nodes[0].disk_image = Some(PathBuf::from("/tmp/x"));
        half_pair_manifest.nodes[0].disk_image_hash = None;
        let half_pair_json = serde_json::to_string(&half_pair_manifest).unwrap();
        for bad_json in [
            "{not-json",
            "{}",
            r#"{"nodes":[{"spex":{"image":null}}]}"#,
            r#"{"nodes":[{"spec":{"imagx":null}}]}"#,
            r#"{"nodes":[{"spec":{"image":null},"disk_imagx":"/tmp/x","disk_image_hash":"abc"}]}"#,
            r#"{"nodes":[{"spec":{"image":null},"disk_image":"/tmp/x"}]}"#,
            half_pair_json.as_str(),
        ] {
            let mut bad_manifest_snap = exported.clone();
            bad_manifest_snap.manifest_json = bad_json.into();
            fs::write(&exported_snap, encode_v4(&bad_manifest_snap)).unwrap();
            assert!(
                collect(&home, Act::DryRun).is_err(),
                "GC must fail closed when an exported snapshot has manifest_json={bad_json}"
            );
        }
        // Corrupt recorded_faults_json in an exported snapshot must fail closed (#1357).
        let mut bad_faults_snap = exported.clone();
        bad_faults_snap.recorded_faults_json = "{]".into();
        fs::write(&exported_snap, encode_v4(&bad_faults_snap)).unwrap();
        assert!(
            collect(&home, Act::DryRun).is_err(),
            "GC must fail closed when an exported snapshot has corrupt recorded_faults_json"
        );
        // Trailing bytes on a keyframe/snapshot (e.g. damaged node count) must fail closed (#1135).
        let mut trailing_snap = snap_bytes.clone();
        trailing_snap.push(0x42);
        fs::write(&exported_snap, &trailing_snap).unwrap();
        assert!(
            collect(&home, Act::DryRun).is_err(),
            "GC must fail closed when an exported snapshot has trailing bytes"
        );
        fs::write(&exported_snap, &snap_bytes).unwrap();

        // Interrupted dead-PID disk transfer/spill files and root-marker temp file
        // must be swept by GC (#1013, #1020), while unrelated user files in the
        // spill directory must NEVER be deleted (#1069).
        fs::create_dir_all(home.disks()).unwrap();
        let stale_xfer = home.disks().join(format!("rewind-xfer-{NO_PROCESS}-0.bin"));
        let stale_disk = home.disks().join(format!("rewind-disk-{NO_PROCESS}-0.bin"));
        let stale_base = home.disks().join(format!("rewind-base-{NO_PROCESS}-0.bin"));
        let user_backup = home
            .disks()
            .join(format!("rewind-xfer-{NO_PROCESS}-my-backup.img"));
        fs::write(&stale_xfer, vec![0xAAu8; 128]).unwrap();
        fs::write(&stale_disk, vec![0xBBu8; 128]).unwrap();
        fs::write(&stale_base, vec![0xCCu8; 128]).unwrap();
        fs::write(&user_backup, vec![0xDDu8; 128]).unwrap();
        let stale_xfer_dir = home.disks().join(format!("rewind-xfer-{NO_PROCESS}-10.d"));
        fs::create_dir_all(&stale_xfer_dir).unwrap();
        fs::write(stale_xfer_dir.join("garbage.bin"), b"junk").unwrap();
        // A dead-PID transfer dir containing a referenced live disk base must
        // NEVER be deleted (#1156).
        let protected_xfer_dir = home.disks().join(format!("rewind-xfer-{NO_PROCESS}-9.d"));
        fs::create_dir_all(&protected_xfer_dir).unwrap();
        let protected_link = protected_xfer_dir.join("live-base-link.img");
        fs::hard_link(&disk_base, &protected_link).unwrap();
        let stale_root_tmp = home
            .snapshot_roots()
            .join(format!(".tmp-{NO_PROCESS}-0"));
        fs::write(&stale_root_tmp, b"partial").unwrap();

        // First GC pass:
        // - hashes[0] (v3 ckf) and hashes[1] (exported snap disk block) STAY
        // - hashes[2] (unreferenced) GOES
        // - disk_base.erofs and kf_only_base.erofs STAY, unused.erofs GOES
        // - root_file STAYS (even though filename ends in a space!)
        // - stale_xfer, stale_disk, stale_base, stale_xfer_dir, and stale_root_tmp GO
        // - user_backup (#1069) and protected_xfer_dir (#1156) STAY
        let collected = settled(&home, Act::Remove);
        assert_eq!(collected.unreadable_keyframes, 0);
        assert_eq!(collected.pages.pages, 1);
        assert!(disk_base.exists());
        assert!(kf_only_base.exists());
        assert!(!unused_img.exists());
        assert!(root_file.exists());
        assert!(!stale_xfer.exists());
        assert!(!stale_disk.exists());
        assert!(!stale_base.exists());
        assert!(!stale_xfer_dir.exists());
        assert!(!stale_root_tmp.exists());
        assert!(user_backup.exists());
        assert!(protected_xfer_dir.exists());
        assert!(protected_link.exists());
        {
            let store = Store::open(&home.store()).unwrap();
            assert!(store.contains(&hashes[0]));
            assert!(store.contains(&hashes[1]));
            assert!(!store.contains(&hashes[2]));
        }

        // Delete the exported snapshot file; next GC pass should clean up the stale
        // `.root` registration and reclaim `hashes[1]` and `kf_only_base`, while keeping `hashes[0]`.
        fs::remove_file(&exported_snap).unwrap();
        let collected2 = settled(&home, Act::Remove);
        assert_eq!(collected2.pages.pages, 1);
        assert!(!root_file.exists());
        assert!(!kf_only_base.exists());
        assert!(disk_base.exists());
        {
            let store = Store::open(&home.store()).unwrap();
            assert!(store.contains(&hashes[0]));
            assert!(!store.contains(&hashes[1]));
        }

        fs::remove_dir_all(home.root()).unwrap();
    }

    /// Finding #1422: a cluster run directory containing a `.ckf` with an
    /// out-of-bounds guest RAM page index or a delta-only node RAM chain must
    /// make `rewind gc` fail closed (refusing to sweep pages or images).
    #[test]
    fn gc_fails_closed_on_cluster_dir_ckf_with_invalid_ram_chain() {
        use rewind_vmm::cluster::{ClusterKeyframe, ClusterNodeKeyframe};
        use rewind_vmm::net::{NetSwitch, NetSwitchConfig};

        let make_home = |label: &str, kf: Keyframe| {
            let h = home(label);
            let hashes = pages(&h, &[41, 42]);
            let cdir = h.clusters().join("c-bad-ram");
            let ckf_dir = cdir.join(rewind_trace::cluster::CLUSTER_KEYFRAMES_DIR);
            fs::create_dir_all(&ckf_dir).unwrap();
            let manifest = crate::cluster_session::test_cluster_manifest(&["db"]);
            fs::write(
                cdir.join(rewind_trace::cluster::CLUSTER_MANIFEST),
                serde_json::to_string(&manifest).unwrap(),
            )
            .unwrap();
            let mut node_kf = kf;
            node_kf.set_virtio_state(rewind_vmm::virtio_mmio::VirtioDevicesSnapshot {
                console: Some(rewind_vmm::virtio_console::VirtioConsole::new().snapshot()),
                rng: Some(rewind_vmm::virtio_rng::VirtioRng::new([1u8; 32]).snapshot()),
                ..Default::default()
            });
            if let Some((_, hash)) = node_kf.pages.first_mut() {
                *hash = hashes[0];
            }
            let ckf = ClusterKeyframe {
                cluster_step: 10,
                cluster_ns: 1000,
                parent: None,
                switch: NetSwitch::new(NetSwitchConfig::default()).snapshot(),
                nodes: vec![ClusterNodeKeyframe {
                    keyframe: Some(node_kf),
                    idle: false,
                    net_rx_pending: false,
                    cluster_ns: 1000,
                    boot_cluster_ns: 0,
                    local_base_ns: 0,
                    boot_count: 1,
                    step_base: 0,
                    exited: false,
                    paused: false,
                    clock_drift_ppm: None,
                    reset_switches_next: false,
                    reset_io_next: false,
                    disk: None,
                    pending_rx: Vec::new(),
                    pending_vsock_responses: Vec::new(),
                    coverage_carry: None,
                }],
                switch_config: None,
            };
            crate::cluster::save_cluster_keyframe(&cdir, &ckf).unwrap();
            h
        };

        let ram_pages = rewind_vmm::ram_pages_for_mem_bytes(64 << 20).unwrap();

        // Out-of-bounds page index (`>= ram_pages`).
        let mut oob_kf = Keyframe::default();
        oob_kf.parent = None;
        oob_kf.pages = vec![(ram_pages as u32, [0xaa; 32])];
        let oob_home = make_home("gc-ckf-oob", oob_kf);
        assert!(
            collect(&oob_home, Act::DryRun).is_err(),
            "gc must fail closed on .ckf with out-of-bounds guest RAM page"
        );
        assert!(
            unused_images(&oob_home).is_err(),
            "unused_images must fail closed on .ckf with out-of-bounds guest RAM page"
        );
        let _ = fs::remove_dir_all(oob_home.root());

        // Delta-only `.ckf` (no preceding full keyframe for boot 1).
        let mut delta_kf = Keyframe::default();
        delta_kf.parent = Some(1);
        delta_kf.pages = vec![(0, [0xbb; 32])];
        let delta_home = make_home("gc-ckf-delta", delta_kf);
        assert!(
            collect(&delta_home, Act::DryRun).is_err(),
            "gc must fail closed on delta-only .ckf chain"
        );
        let _ = fs::remove_dir_all(delta_home.root());
    }
}
