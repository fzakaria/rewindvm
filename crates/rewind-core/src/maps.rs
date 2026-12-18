//! The memory map of the process that was running at a step, read by an
//! inspection (`crate::inspect::running`), turned into what gdb needs to
//! show that process's code by name: each program and library it had
//! mapped, with the offset it was loaded at.
//!
//! A build runs programs from the store paths it was given, and those are
//! on this machine too, at the same paths, so gdb reads their symbols here
//! and fetches their DWARF by build ID. The inspection sends the files
//! only the VM has, such as a program the build itself compiled, and they
//! are written to a directory for gdb. A store file this machine lacks,
//! such as a test program in a run imported from elsewhere, came from the
//! run's input image, and is read out of that image into the same
//! directory. So is a program in a run with a root filesystem that was too
//! large for the VM to send.

use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rewind_init::{IMAGE_ROOT, Root, SECTION_MAPS, SECTION_PID, sections};

/// Where store paths start in a path as the VM's root sees it. A job runs
/// in a root of its own, so its files show up under that root's path.
const NIX_STORE: &str = "/nix/store/";

/// Where a Nix run's input image is mounted in the VM: its top directory
/// holds the store paths.
const STORE_MOUNT: &str = "/nix/store";

/// What the kernel appends to the path of a file deleted since it was
/// mapped.
const DELETED: &str = " (deleted)";

/// What /proc/<pid>/maps calls the vDSO's mapping, and the name of the
/// file it is written to for gdb.
pub const VDSO: &str = "[vdso]";

/// Pages are 4 KiB; a mapping starts on a page boundary.
const PAGE_MASK: u64 = !0xfff;

/// erofs-utils' program that reads a file out of an erofs image, and its
/// flags for the file's path inside the image and for its contents.
const DUMP_EROFS: &str = "dump.erofs";
const DUMP_EROFS_PATH: &str = "--path=";
const DUMP_EROFS_CAT: &str = "--cat";

/// How dump.erofs describes an inode: a line that starts with the file's
/// size and ends with its type, as in `Size: 3  On-disk size: 3  regular
/// file`.
const DUMP_EROFS_SIZE: &str = "Size:";
const DUMP_EROFS_REGULAR: &str = "regular file";

/// A run's input image and its store layers, and where the VM mounted
/// them, which says what file in an image a path in the VM is.
#[derive(Clone, Debug)]
pub struct ImageMount<'a> {
    /// The image, then its layers. A file is read from the first that
    /// has it.
    pub images: Vec<&'a Path>,
    pub at: &'a str,
}

impl<'a> ImageMount<'a> {
    /// Where a run with `root` mounted its input images `images`: a Nix
    /// run's at its store, and a root filesystem's at the job's root. A
    /// run in the initramfs has no image.
    pub fn of(images: Vec<&'a Path>, root: Root) -> Option<ImageMount<'a>> {
        let at = match root {
            Root::Store => STORE_MOUNT,
            Root::Image => IMAGE_ROOT,
            Root::Initramfs => return None,
        };
        Some(ImageMount { images, at })
    }

    /// The path inside the image of the file the VM had at `path`, when
    /// the file is under the mount.
    fn inside(&self, path: &str) -> Option<String> {
        let rest = Path::new(path).strip_prefix(self.at).ok()?;
        Some(Path::new("/").join(rest).to_string_lossy().into_owned())
    }
}

/// The process that was running and what it had mapped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Running {
    pub pid: u32,
    pub mappings: Vec<Mapping>,
    /// Where the kernel mapped its vDSO into the process, which holds the
    /// code of clock_gettime and the like and is no file.
    pub vdso: Option<std::ops::Range<u64>>,
    /// The mapped files only the VM has, by their paths there, with their
    /// bytes.
    pub sent: Vec<(String, Vec<u8>)>,
}

/// One line of /proc/<pid>/maps that maps a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub start: u64,
    /// Where in the file the mapping starts.
    pub offset: u64,
    pub path: String,
}

/// A file for gdb's `add-symbol-file`, with the offset its addresses are
/// moved by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymbolFile {
    pub path: PathBuf,
    pub offset: u64,
    pub origin: Origin,
}

/// Where the copy of a mapped file that gdb reads came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The VM sent the file, which only the VM had.
    Sent,
    /// This machine's store has the file at the path the VM had it.
    Store,
    /// The file was read out of the run's input image, which the VM's
    /// store was mounted from.
    Image,
    /// Read out of the process's memory: the vDSO, which no file holds.
    Memory,
}

impl Running {
    /// The answer of a `running` inspection, in sections: the pid, the
    /// map, then the files only the VM has. Lines of the map that map no
    /// file, such as the heap, the stack and the vDSO, are no mappings;
    /// the vDSO's range is kept on its own.
    pub fn parse(answer: &[u8]) -> Option<Running> {
        let mut parts = sections(answer)?.into_iter();
        let (name, pid) = parts.next()?;
        if name != SECTION_PID {
            return None;
        }
        let pid = std::str::from_utf8(pid).ok()?.parse().ok()?;
        let (name, maps) = parts.next()?;
        if name != SECTION_MAPS {
            return None;
        }
        let maps = String::from_utf8_lossy(maps);
        let mappings = maps.lines().filter_map(parse_line).collect();
        let vdso = maps.lines().find_map(vdso_range);
        let sent = parts.map(|(path, bytes)| (path, bytes.to_vec())).collect();
        Some(Running {
            pid,
            mappings,
            vdso,
            sent,
        })
    }

    /// Each file the process had mapped, by its path in the VM, with the
    /// address its start is mapped at, in the order they first appear in
    /// the map.
    pub fn bases(&self) -> Vec<(&str, u64)> {
        let mut files: Vec<(&str, u64)> = Vec::new();
        for m in &self.mappings {
            if m.offset != 0 {
                continue;
            }
            match files.iter_mut().find(|(p, _)| *p == m.path) {
                Some((_, base)) => *base = (*base).min(m.start),
                None => files.push((&m.path, m.start)),
            }
        }
        files
    }

    /// Where a file the VM mapped at `path` is on this machine: under
    /// `dir` when the VM sent it, else at its store path when this machine
    /// has that, else under `dir` when it was read out of the run's image.
    fn local(&self, path: &str, dir: &Path) -> Option<(PathBuf, Origin)> {
        let copy = crate::guest_path::under(dir, path)?;

        // A root filesystem's store paths, as a Nix-built container image
        // or a copied closure holds them, are the store's own, so this
        // machine's copy is the same file, with the scripts gdb loads
        // beside it. The VM sends them all the same, since they are
        // outside its /nix/store, where a build in the VM writes.
        if let Some(store) = crate::guest_path::in_store(path, IMAGE_ROOT) {
            return Some((store, Origin::Store));
        }
        if self.sent.iter().any(|(p, _)| p == path) {
            return Some((copy, Origin::Sent));
        }
        if let Some(at) = path.find(NIX_STORE)
            && let Some(here) = crate::guest_path::in_store(path, &path[..at])
        {
            return Some((here, Origin::Store));
        }
        Some((copy, Origin::Image)).filter(|(p, _)| p.exists())
    }

    /// Writes the files the VM sent under `dir`, at their paths in the
    /// VM, and returns every file gdb can read with its load offset: what
    /// gdb needs to name the process's code. A mapped ELF file that was
    /// neither sent nor is in this machine's store is read out of the
    /// run's input image, mounted as `mount` says, when it is there: a
    /// store file this machine lacks, or in a run with a root filesystem a
    /// program too large for the VM to send.
    pub fn symbol_files(
        &self,
        dir: &Path,
        mount: Option<ImageMount>,
    ) -> std::io::Result<Vec<SymbolFile>> {
        for (path, bytes) in &self.sent {
            let Some(to) = crate::guest_path::under(dir, path) else {
                continue;
            };
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&to, bytes)?;
        }

        // The files gdb would otherwise have no copy of, from the image.
        // A file the image lacks, or that is not ELF, stays out.
        if let Some(mount) = mount {
            let unread: Vec<&str> = self
                .bases()
                .into_iter()
                .map(|(path, _)| path)
                .filter(|path| self.local(path, dir).is_none())
                .collect();
            let mut copies = Vec::new();
            for path in unread {
                let Some(inside) = mount.inside(path) else {
                    continue;
                };
                let Some(to) = crate::guest_path::under(dir, path) else {
                    continue;
                };
                if let Some(parent) = to.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                copies.push((inside, to));
            }

            // The copies side by side: dump.erofs copies one file at a
            // time, and a compiler's libraries take 0.16-0.19 s each.
            let threads = std::thread::available_parallelism()
                .map_or(1, |n| n.get())
                .min(copies.len())
                .max(1);
            let share = copies.len().div_ceil(threads).max(1);
            let images = &mount.images;
            std::thread::scope(|scope| {
                for part in copies.chunks(share) {
                    scope.spawn(move || {
                        for (inside, to) in part {
                            let found = images
                                .iter()
                                .any(|image| extract_elf(image, inside, to).is_ok());
                            if !found {
                                let _ = std::fs::remove_file(to);
                            }
                        }
                    });
                }
            });
        }

        Ok(self
            .bases()
            .into_iter()
            .filter_map(|(path, base)| {
                let (path, origin) = self.local(path, dir)?;
                let mut file = File::open(&path).ok()?;
                let offset = load_offset(&mut file, base)?;
                Some(SymbolFile {
                    path,
                    offset,
                    origin,
                })
            })
            .collect())
    }

    /// The programs and libraries gdb has no copy of: store paths that
    /// were not sent, are not on this machine, and were not read out of
    /// the run's image. A file outside the store that the VM did not send
    /// is not a program, such as a database mapped into memory, so it is
    /// not missed.
    pub fn missing(&self, dir: &Path) -> Vec<&str> {
        self.bases()
            .into_iter()
            .map(|(path, _)| path)
            .filter(|path| path.contains(NIX_STORE))
            .filter(|path| self.local(path, dir).is_none_or(|(p, _)| !p.exists()))
            .collect()
    }
}

/// Copies the file at `inside`, a path inside the erofs image `image`, to
/// `to` with dump.erofs, when it is an ELF file. dump.erofs exits
/// successfully when the path is not in the image, and prints a
/// directory's entries as its contents, so the inode is looked up first
/// and must be a regular file, and the copy must be as long as the inode
/// says. A file that does not start as ELF does, such as a database the
/// process mapped, is not read past its first bytes.
fn extract_elf(image: &Path, inside: &str, to: &Path) -> std::io::Result<()> {
    let not_read = || {
        std::io::Error::other(format!(
            "{DUMP_EROFS} could not read {inside} from {}",
            image.display()
        ))
    };

    // The inode: a regular file, and its size.
    let inode = Command::new(DUMP_EROFS)
        .arg(format!("{DUMP_EROFS_PATH}{inside}"))
        .arg(image)
        .stderr(Stdio::null())
        .output()?;
    let size = regular_file_size(&String::from_utf8_lossy(&inode.stdout)).ok_or_else(not_read)?;

    // The contents, once their first bytes say ELF.
    let mut cat = Command::new(DUMP_EROFS)
        .arg(format!("{DUMP_EROFS_PATH}{inside}"))
        .arg(DUMP_EROFS_CAT)
        .arg(image)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut contents = cat.stdout.take().ok_or_else(not_read)?;
    let mut magic = [0u8; ELF_MAGIC.len()];
    if contents.read_exact(&mut magic).is_err() || &magic != ELF_MAGIC {
        let _ = cat.kill();
        let _ = cat.wait();
        return Err(not_read());
    }
    let mut out = File::create(to)?;
    std::io::Write::write_all(&mut out, &magic)?;
    std::io::copy(&mut contents, &mut out)?;
    let status = cat.wait()?;
    if !status.success() || std::fs::metadata(to)?.len() != size {
        return Err(not_read());
    }
    Ok(())
}

/// The size of the inode dump.erofs describes in `info`, when the inode is
/// a regular file.
fn regular_file_size(info: &str) -> Option<u64> {
    let line = info
        .lines()
        .find_map(|l| l.trim().strip_prefix(DUMP_EROFS_SIZE))?;
    if !line.trim_end().ends_with(DUMP_EROFS_REGULAR) {
        return None;
    }
    line.split_whitespace().next()?.parse().ok()
}

/// A line of /proc/<pid>/maps: `start-end perms offset dev inode path`,
/// with the path padded out to a column. None for a line with no file.
fn parse_line(line: &str) -> Option<Mapping> {
    let mut rest = line;
    let mut fields = [""; 5];
    for field in &mut fields {
        rest = rest.trim_start();
        let end = rest.find(' ')?;
        *field = &rest[..end];
        rest = &rest[end..];
    }
    let path = rest.trim_start();
    let path = path.strip_suffix(DELETED).unwrap_or(path);
    if !path.starts_with('/') {
        return None;
    }

    let start = u64::from_str_radix(fields[0].split('-').next()?, 16).ok()?;
    let offset = u64::from_str_radix(fields[2], 16).ok()?;
    Some(Mapping {
        start,
        offset,
        path: path.to_string(),
    })
}

/// The vDSO's bytes, read from a process that mapped it at `start`,
/// written into `dir` as a file for gdb's `add-symbol-file`. None when the
/// bytes are not ELF.
pub fn vdso_file(dir: &Path, start: u64, bytes: &[u8]) -> std::io::Result<Option<SymbolFile>> {
    if !bytes.starts_with(ELF_MAGIC) {
        return Ok(None);
    }
    std::fs::create_dir_all(dir)?;
    let path = dir.join(VDSO);
    std::fs::write(&path, bytes)?;
    let Some(offset) = load_offset(&mut Cursor::new(bytes), start) else {
        return Ok(None);
    };
    Ok(Some(SymbolFile {
        path,
        offset,
        origin: Origin::Memory,
    }))
}

/// The range of a line of /proc/<pid>/maps when the line maps the vDSO.
fn vdso_range(line: &str) -> Option<std::ops::Range<u64>> {
    let mut fields = line.split_whitespace();
    let range = fields.next()?;
    if fields.last()? != VDSO {
        return None;
    }
    let (start, end) = range.split_once('-')?;
    let start = u64::from_str_radix(start, 16).ok()?;
    let end = u64::from_str_radix(end, 16).ok()?;
    Some(start..end)
}

/// ELF's magic, the class byte for 64 bits, and the program header types
/// of a loadable segment and a note segment.
const ELF_MAGIC: &[u8; 4] = b"\x7fELF";
const ELF_CLASS_64: u8 = 2;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_NOTE: u32 = 4;

/// A note's owner and type when it is a build ID, and the alignment of
/// its name and description.
const NOTE_GNU: &[u8] = b"GNU\0";
const NT_GNU_BUILD_ID: u32 = 3;
const NOTE_ALIGN: usize = 4;
const NOTE_HEADER_LEN: usize = 12;

/// Offsets into a 64-bit ELF header and program header.
const E_PHOFF: usize = 32;
const E_PHENTSIZE: usize = 54;
const E_PHNUM: usize = 56;
const ELF_HEADER_LEN: usize = 64;
const P_OFFSET: usize = 8;
const P_VADDR: usize = 16;
const P_FILESZ: usize = 32;
const PHDR_LEN: usize = 56;

/// Offsets into a 64-bit ELF header and section header, for the section
/// header table and the names in it.
const E_SHOFF: usize = 40;
const E_SHENTSIZE: usize = 58;
const E_SHNUM: usize = 60;
const E_SHSTRNDX: usize = 62;
const SH_OFFSET: usize = 24;
const SH_SIZE: usize = 32;
const SHDR_LEN: usize = 64;

/// The section a program asks gdb to load scripts through, and the kind
/// of its entries that name a Python file rather than hold a script.
const DEBUG_GDB_SCRIPTS: &[u8] = b".debug_gdb_scripts";
const SCRIPT_PYTHON_FILE: u8 = 1;

/// The most bytes of .debug_gdb_scripts read; a real one is a few names.
const MAX_GDB_SCRIPTS: u64 = 1 << 16;

/// `len` bytes of `file` from `offset`, or None when it ends before them.
/// The bytes are read before they are held, so a length from a corrupt
/// header costs no more memory than the file has.
fn read_at(file: &mut (impl Read + Seek), offset: u64, len: u64) -> Option<Vec<u8>> {
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = Vec::new();
    Read::take(&mut *file, len).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 == len).then_some(bytes)
}

/// How far an ELF file's addresses moved when it was loaded with its
/// start at `base`: the first loadable segment says which address the
/// file's start was linked at. 0 for a program that is not position
/// independent. None when the file is not a 64-bit ELF file, or its first
/// segment is linked below where it is in the file.
pub fn load_offset(file: &mut (impl Read + Seek), base: u64) -> Option<u64> {
    let mut header = [0u8; ELF_HEADER_LEN];
    file.read_exact(&mut header).ok()?;
    if &header[..4] != ELF_MAGIC || header[4] != ELF_CLASS_64 {
        return None;
    }
    let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]) as usize;
    let u64_at =
        |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().expect("eight bytes"));
    let phoff = u64_at(&header, E_PHOFF);
    let phentsize = u16_at(&header, E_PHENTSIZE);
    let phnum = u16_at(&header, E_PHNUM);
    if phentsize < PHDR_LEN {
        return None;
    }

    // Program headers list loadable segments in address order, so the
    // first is the one the file's start belongs to.
    let phdrs = read_at(file, phoff, (phentsize * phnum) as u64)?;
    let first = phdrs
        .chunks_exact(phentsize)
        .find(|p| u32::from_le_bytes(p[..4].try_into().expect("four bytes")) == PT_LOAD)?;
    let linked = u64_at(first, P_VADDR).checked_sub(u64_at(first, P_OFFSET))? & PAGE_MASK;
    Some(base.wrapping_sub(linked))
}

/// Where an ELF file's dynamic section is linked at, from its PT_DYNAMIC
/// segment: the run-time address less the file's load offset. None for a
/// file without one, such as a static program, or that is not a 64-bit
/// ELF file.
pub fn dynamic_vaddr(file: &mut (impl Read + Seek)) -> Option<u64> {
    let mut header = [0u8; ELF_HEADER_LEN];
    file.read_exact(&mut header).ok()?;
    if &header[..4] != ELF_MAGIC || header[4] != ELF_CLASS_64 {
        return None;
    }
    let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]) as usize;
    let u64_at =
        |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().expect("eight bytes"));
    let phentsize = u16_at(&header, E_PHENTSIZE);
    let phnum = u16_at(&header, E_PHNUM);
    if phentsize < PHDR_LEN {
        return None;
    }
    let phdrs = read_at(file, u64_at(&header, E_PHOFF), (phentsize * phnum) as u64)?;
    let dynamic = phdrs
        .chunks_exact(phentsize)
        .find(|p| u32::from_le_bytes(p[..4].try_into().expect("four bytes")) == PT_DYNAMIC)?;
    Some(u64_at(dynamic, P_VADDR))
}

/// The Python script files an ELF file's .debug_gdb_scripts section asks
/// gdb to load, as it names them: an absolute path, or a bare name gdb
/// looks for on its script path, as Rust's pretty printers are named.
/// Empty for a file without the section.
pub fn gdb_scripts(file: &mut (impl Read + Seek)) -> Vec<String> {
    let Some(contents) = section(file, DEBUG_GDB_SCRIPTS) else {
        return Vec::new();
    };

    // Each entry is its kind's byte and then text up to a NUL: a file's
    // name, or a script inline.
    let mut names = Vec::new();
    for entry in contents.split(|b| *b == 0) {
        let Some((&kind, text)) = entry.split_first() else {
            continue;
        };
        if kind == SCRIPT_PYTHON_FILE {
            names.push(String::from_utf8_lossy(text).into_owned());
        }
    }
    names
}

/// The contents of the section named `name` in a 64-bit ELF file, read
/// through its section header table, or None when it has no such section.
fn section(file: &mut (impl Read + Seek), name: &[u8]) -> Option<Vec<u8>> {
    let mut header = [0u8; ELF_HEADER_LEN];
    file.read_exact(&mut header).ok()?;
    if &header[..4] != ELF_MAGIC || header[4] != ELF_CLASS_64 {
        return None;
    }
    let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]) as usize;
    let u32_at =
        |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().expect("four bytes"));
    let u64_at =
        |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().expect("eight bytes"));
    let shentsize = u16_at(&header, E_SHENTSIZE);
    let shnum = u16_at(&header, E_SHNUM);
    if shentsize < SHDR_LEN {
        return None;
    }
    let shdrs = read_at(file, u64_at(&header, E_SHOFF), (shentsize * shnum) as u64)?;
    let headers: Vec<&[u8]> = shdrs.chunks_exact(shentsize).collect();

    // The section names, then the section whose name is `name`.
    let mut read = |shdr: &[u8], limit: u64| -> Option<Vec<u8>> {
        let size = u64_at(shdr, SH_SIZE);
        if size > limit {
            return None;
        }
        read_at(file, u64_at(shdr, SH_OFFSET), size)
    };
    let names = read(
        headers.get(u16_at(&header, E_SHSTRNDX))?,
        u64::from(u32::MAX),
    )?;
    let wanted = headers.iter().find(|shdr| {
        let start = u32_at(shdr, 0) as usize;
        names
            .get(start..)
            .and_then(|rest| rest.split(|b| *b == 0).next())
            .is_some_and(|n| n == name)
    })?;
    read(wanted, MAX_GDB_SCRIPTS)
}

/// An ELF file's GNU build ID, in hex, from its note segments: the name
/// gdb and debuginfod find its separate DWARF by. None when the file is
/// not a 64-bit ELF file or has no build ID.
pub fn build_id(file: &mut (impl Read + Seek)) -> Option<String> {
    let mut header = [0u8; ELF_HEADER_LEN];
    file.read_exact(&mut header).ok()?;
    if &header[..4] != ELF_MAGIC || header[4] != ELF_CLASS_64 {
        return None;
    }
    let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]) as usize;
    let u32_at =
        |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().expect("four bytes"));
    let u64_at =
        |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().expect("eight bytes"));
    let phentsize = u16_at(&header, E_PHENTSIZE);
    let phnum = u16_at(&header, E_PHNUM);
    if phentsize < PHDR_LEN {
        return None;
    }
    let phdrs = read_at(file, u64_at(&header, E_PHOFF), (phentsize * phnum) as u64)?;

    // Each note segment holds notes one after another: sizes and a type,
    // then the name and description, each padded to four bytes.
    let align = |n: usize| n.div_ceil(NOTE_ALIGN) * NOTE_ALIGN;
    for phdr in phdrs.chunks_exact(phentsize) {
        if u32_at(phdr, 0) != PT_NOTE {
            continue;
        }
        let notes = read_at(file, u64_at(phdr, P_OFFSET), u64_at(phdr, P_FILESZ))?;

        let mut at = 0;
        while at + NOTE_HEADER_LEN <= notes.len() {
            let namesz = u32_at(&notes, at) as usize;
            let descsz = u32_at(&notes, at + 4) as usize;
            let kind = u32_at(&notes, at + 8);
            let name = at + NOTE_HEADER_LEN;
            let desc = name + align(namesz);
            if desc + descsz > notes.len() {
                break;
            }
            if kind == NT_GNU_BUILD_ID && &notes[name..name + namesz] == NOTE_GNU {
                let id = &notes[desc..desc + descsz];
                return Some(id.iter().map(|b| format!("{b:02x}")).collect());
            }
            at = desc + align(descsz);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    // Memory maps as the VM reports them, read into store files and load
    // offsets, with the ELF headers made up in memory.
    use super::*;
    use rewind_init::Root;
    use std::io::Cursor;

    const MAPS: &str = "\
5578a000-5578b000 r--p 00000000 00:1a 123      /nix/store/aaa-bash-5.3/bin/bash
5578b000-5578f000 r-xp 00001000 00:1a 123      /nix/store/aaa-bash-5.3/bin/bash
55790000-557b1000 rw-p 00000000 00:00 0        [heap]
7f0000000000-7f0000028000 r--p 00000000 00:1a 77 /nix/store/bbb-glibc-2.44/lib/libc.so.6
7f0000028000-7f00001a0000 r-xp 00028000 00:1a 77 /nix/store/bbb-glibc-2.44/lib/libc.so.6
7f0000300000-7f0000301000 r--p 00000000 00:1b 9  /build/source/test-helper (deleted)
7ffd00000000-7ffd00021000 rw-p 00000000 00:00 0  [stack]
7ffd00100000-7ffd00102000 r-xp 00000000 00:00 0  [vdso]
";

    /// An answer with the map above and `sent` files.
    fn answer(sent: &[(&str, &[u8])]) -> Vec<u8> {
        answer_with(MAPS, sent)
    }

    /// An answer with the map `maps` and `sent` files.
    fn answer_with(maps: &str, sent: &[(&str, &[u8])]) -> Vec<u8> {
        let mut answer = Vec::new();
        let parts = [(SECTION_PID, &b"4242"[..]), (SECTION_MAPS, maps.as_bytes())];
        for (name, body) in parts.iter().chain(sent) {
            answer.extend(rewind_init::section_header(name, body.len()).into_bytes());
            answer.extend(*body);
        }
        answer
    }

    /// A 64-bit ELF header and one program header for a loadable segment
    /// at `vaddr`, from the start of the file.
    fn elf(vaddr: u64) -> Vec<u8> {
        let mut b = vec![0u8; ELF_HEADER_LEN + PHDR_LEN];
        b[..4].copy_from_slice(ELF_MAGIC);
        b[4] = ELF_CLASS_64;
        b[E_PHOFF..E_PHOFF + 8].copy_from_slice(&(ELF_HEADER_LEN as u64).to_le_bytes());
        b[E_PHENTSIZE..E_PHENTSIZE + 2].copy_from_slice(&(PHDR_LEN as u16).to_le_bytes());
        b[E_PHNUM..E_PHNUM + 2].copy_from_slice(&1u16.to_le_bytes());
        let p = ELF_HEADER_LEN;
        b[p..p + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
        b[p + P_VADDR..p + P_VADDR + 8].copy_from_slice(&vaddr.to_le_bytes());
        b
    }

    /// An ELF file with a .debug_gdb_scripts section of `contents`, the
    /// section header string table its only other section.
    fn with_scripts(contents: &[u8]) -> Vec<u8> {
        let names = b"\0.shstrtab\0.debug_gdb_scripts\0";
        let mut b = vec![0u8; ELF_HEADER_LEN];
        b[..4].copy_from_slice(ELF_MAGIC);
        b[4] = ELF_CLASS_64;
        let names_at = b.len() as u64;
        b.extend_from_slice(names);
        let contents_at = b.len() as u64;
        b.extend_from_slice(contents);
        let shoff = b.len() as u64;
        b[E_SHOFF..E_SHOFF + 8].copy_from_slice(&shoff.to_le_bytes());
        b[E_SHENTSIZE..E_SHENTSIZE + 2].copy_from_slice(&(SHDR_LEN as u16).to_le_bytes());
        b[E_SHNUM..E_SHNUM + 2].copy_from_slice(&3u16.to_le_bytes());
        b[E_SHSTRNDX..E_SHSTRNDX + 2].copy_from_slice(&1u16.to_le_bytes());
        let header = |name: u32, offset: u64, size: u64| {
            let mut h = vec![0u8; SHDR_LEN];
            h[..4].copy_from_slice(&name.to_le_bytes());
            h[SH_OFFSET..SH_OFFSET + 8].copy_from_slice(&offset.to_le_bytes());
            h[SH_SIZE..SH_SIZE + 8].copy_from_slice(&size.to_le_bytes());
            h
        };
        b.extend(header(0, 0, 0));
        b.extend(header(1, names_at, names.len() as u64));
        b.extend(header(11, contents_at, contents.len() as u64));
        b
    }

    /// The scripts a .debug_gdb_scripts section names are its Python file
    /// entries, in order; an inline script is no file, and a file without
    /// the section names none.
    #[test]
    fn the_gdb_scripts_a_program_asks_for_are_read() {
        let contents = b"\x01gdb_load_rust_pretty_printers.py\0\x04print(1)\n\0\x01/a/b.py\0";
        let names = gdb_scripts(&mut Cursor::new(with_scripts(contents)));
        assert_eq!(names, ["gdb_load_rust_pretty_printers.py", "/a/b.py"]);
        assert!(gdb_scripts(&mut Cursor::new(elf(0))).is_empty());
    }

    /// A file's dynamic section is where its PT_DYNAMIC segment is linked
    /// at; a file without one, such as a static program, has none.
    #[test]
    fn the_dynamic_section_is_the_dynamic_segment() {
        let mut with = elf(0);
        with[E_PHNUM..E_PHNUM + 2].copy_from_slice(&2u16.to_le_bytes());
        let mut dynamic = vec![0u8; PHDR_LEN];
        dynamic[..4].copy_from_slice(&PT_DYNAMIC.to_le_bytes());
        dynamic[P_VADDR..P_VADDR + 8].copy_from_slice(&0x3d68u64.to_le_bytes());
        with.extend(dynamic);
        assert_eq!(dynamic_vaddr(&mut Cursor::new(with)), Some(0x3d68));
        assert_eq!(dynamic_vaddr(&mut Cursor::new(elf(0))), None);
    }

    #[test]
    fn the_answer_gives_the_pid_mapped_files_and_what_was_sent() {
        let running = Running::parse(&answer(&[("/build/source/test-helper", b"x")])).unwrap();
        assert_eq!(running.pid, 4242);
        assert_eq!(running.mappings.len(), 5);
        assert_eq!(running.mappings[4].path, "/build/source/test-helper");
        assert_eq!(running.sent.len(), 1);
    }

    /// The vDSO maps no file, so it is no mapping, but its range is kept
    /// for gdb, which has its symbols only from the process's memory. A
    /// map without one has none.
    #[test]
    fn the_vdso_is_kept_by_its_range() {
        let running = Running::parse(&answer(&[])).unwrap();
        assert_eq!(running.vdso, Some(0x7ffd00100000..0x7ffd00102000));
        assert!(running.mappings.iter().all(|m| !m.path.contains("vdso")));

        let without = MAPS.replace("[vdso]", "[vvar]");
        let running = Running::parse(&answer_with(&without, &[])).unwrap();
        assert_eq!(running.vdso, None);
    }

    /// The vDSO's bytes, read from the process's memory, become a file in
    /// the session that gdb loads at the vDSO's start, which is its load
    /// offset since the vDSO is linked at 0; bytes that are not ELF are
    /// no file.
    #[test]
    fn the_vdso_is_written_as_a_file_at_its_start() {
        let dir = std::env::temp_dir().join(format!("rewind-maps-vdso-{}", std::process::id()));
        let file = vdso_file(&dir, 0x7ffd00100000, &elf(0)).unwrap().unwrap();
        assert_eq!(file.offset, 0x7ffd00100000);
        assert_eq!(file.origin, Origin::Memory);
        assert_eq!(std::fs::read(&file.path).unwrap(), elf(0));
        assert_eq!(vdso_file(&dir, 0x7ffd00100000, &[0u8; 64]).unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn each_file_is_based_at_its_first_mapping() {
        let running = Running::parse(&answer(&[])).unwrap();
        assert_eq!(
            running.bases(),
            vec![
                ("/nix/store/aaa-bash-5.3/bin/bash", 0x5578a000),
                ("/nix/store/bbb-glibc-2.44/lib/libc.so.6", 0x7f0000000000),
                ("/build/source/test-helper", 0x7f0000300000),
            ]
        );
    }

    #[test]
    fn sent_files_are_written_where_gdb_finds_them() {
        let dir = std::env::temp_dir().join(format!("rewind-maps-test-{}", std::process::id()));
        let running = Running::parse(&answer(&[("/build/source/test-helper", &elf(0))])).unwrap();
        let files = running.symbol_files(&dir, None).unwrap();
        let helper = dir.join("build/source/test-helper");
        assert!(files.contains(&SymbolFile {
            path: helper.clone(),
            offset: 0x7f0000300000,
            origin: Origin::Sent,
        }));
        assert!(!running.missing(&dir).contains(&"/build/source/test-helper"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A root filesystem's store path that this machine has is read from
    /// this machine's store, though the VM sent it, as a Nix-built
    /// container image or a copied closure holds the store's own files;
    /// a store path the VM sent from its own /nix/store, which a build in
    /// the VM may have written, stays the VM's. Uses a store file this
    /// process has mapped, which exists wherever the test runs.
    #[test]
    fn a_root_s_store_file_this_machine_has_is_read_from_the_store() {
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let store_file = maps
            .lines()
            .filter_map(|line| line.split_whitespace().nth(5))
            .find(|path| path.starts_with(NIX_STORE))
            .expect("a store file is mapped")
            .to_string();
        let in_root = format!("{}{store_file}", IMAGE_ROOT);
        let map = |path: &str| format!("7f0000000000-7f0000001000 r--p 00000000 00:1a 77 {path}\n");
        let dir =
            std::env::temp_dir().join(format!("rewind-maps-root-store-{}", std::process::id()));

        let from_root = map(&in_root);
        let running =
            Running::parse(&answer_with(&from_root, &[(in_root.as_str(), &elf(0))])).unwrap();
        let files = running.symbol_files(&dir, None).unwrap();
        assert_eq!(files[0].path, PathBuf::from(&store_file));
        assert_eq!(files[0].origin, Origin::Store);

        let from_vm = map(&store_file);
        let running =
            Running::parse(&answer_with(&from_vm, &[(store_file.as_str(), &elf(0))])).unwrap();
        let files = running.symbol_files(&dir, None).unwrap();
        assert_eq!(files[0].origin, Origin::Sent);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_store_path_that_leaves_the_store_is_not_read_from_this_machine() {
        // A forged map names a file through /nix/store/ and `..`, a file
        // of this machine's that is in no store path: /proc/self/exe
        // through /nix/store/../../proc/self/exe, which exists and is
        // ELF. It is offered to gdb from nowhere, under a root
        // filesystem's prefix the same.
        let climbing = format!("{NIX_STORE}../../proc/self/exe");
        let in_root = format!("{IMAGE_ROOT}{climbing}");
        let dir = std::env::temp_dir().join(format!("rewind-maps-climb-{}", std::process::id()));
        for path in [climbing.as_str(), in_root.as_str()] {
            let map = format!("7f0000000000-7f0000001000 r--p 00000000 00:1a 77 {path}\n");
            let running = Running::parse(&answer_with(&map, &[])).unwrap();
            assert_eq!(running.local(path, &dir), None, "{path}");
            assert_eq!(running.symbol_files(&dir, None).unwrap(), vec![], "{path}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_sent_file_never_lands_outside_the_session() {
        // A file the VM sent under a path that climbs above its root, as a
        // forged answer could name, is not written, and is not offered to
        // gdb; one beside it at a plain path is.
        let root = std::env::temp_dir().join(format!("rewind-maps-escape-{}", std::process::id()));
        let dir = root.join("session");
        let escaped = "/../escaped";
        let running =
            Running::parse(&answer(&[(escaped, &elf(0)), ("/build/helper", &elf(1))])).unwrap();
        let files = running.symbol_files(&dir, None).unwrap();
        assert!(!root.join("escaped").exists());
        assert!(dir.join("build/helper").exists());
        assert!(files.iter().all(|f| !f.path.ends_with("escaped")));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A store file the VM did not send and this machine lacks is read out
    /// of the run's input image. Packs a made-up bash into an erofs image
    /// the way a run's store image is laid out, by store path name, then
    /// checks bash is written under the session's directory and loaded at
    /// its base, while glibc, which the image lacks, is still missed.
    #[test]
    fn a_store_file_this_machine_lacks_is_read_from_the_image() {
        let root = std::env::temp_dir().join(format!("rewind-maps-image-{}", std::process::id()));
        let tree = root.join("tree");
        let bash = tree.join("aaa-bash-5.3/bin/bash");
        std::fs::create_dir_all(bash.parent().unwrap()).unwrap();
        std::fs::write(&bash, elf(0)).unwrap();
        let image = root.join("store.erofs");
        crate::image::from_dir(&tree, &image).unwrap();
        let dir = root.join("session");

        let running = Running::parse(&answer(&[])).unwrap();
        let mount = ImageMount::of(vec![&image], Root::Store);
        let files = running.symbol_files(&dir, mount).unwrap();
        assert!(files.contains(&SymbolFile {
            path: dir.join("nix/store/aaa-bash-5.3/bin/bash"),
            offset: 0x5578a000,
            origin: Origin::Image,
        }));
        assert_eq!(
            running.missing(&dir),
            vec!["/nix/store/bbb-glibc-2.44/lib/libc.so.6"]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// In a run with a root filesystem, the VM sends every program it
    /// mapped but one too large to send, which is read out of the run's
    /// image by its path under the job's root. Packs a made-up test
    /// program and a data file into an image laid out as a root, maps
    /// both under the job's root, and checks the program is written
    /// under the session's directory and loaded at its base, while the
    /// data file, which is not ELF, is left in the image.
    #[test]
    fn a_root_file_too_large_to_send_is_read_from_the_image() {
        let root = std::env::temp_dir().join(format!("rewind-maps-root-{}", std::process::id()));
        let tree = root.join("tree");
        std::fs::create_dir_all(tree.join("src")).unwrap();
        std::fs::write(tree.join("src/big-test"), elf(0)).unwrap();
        std::fs::write(tree.join("src/data.db"), b"SQLite format 3\0").unwrap();
        let image = root.join("root.erofs");
        crate::image::from_dir(&tree, &image).unwrap();
        let dir = root.join("session");

        let maps = "\
55a000000000-55a000001000 r--p 00000000 00:1a 5 /newroot/src/big-test
7f0000400000-7f0000401000 r--p 00000000 00:1a 6 /newroot/src/data.db
";
        let running = Running::parse(&answer_with(maps, &[])).unwrap();
        let files = running
            .symbol_files(&dir, ImageMount::of(vec![&image], Root::Image))
            .unwrap();
        assert_eq!(
            files,
            vec![SymbolFile {
                path: dir.join("newroot/src/big-test"),
                offset: 0x55a000000000,
                origin: Origin::Image,
            }]
        );
        assert!(!dir.join("newroot/src/data.db").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// dump.erofs's description of an inode gives a regular file's size
    /// and nothing for a directory. Reads both from text as dump.erofs
    /// prints it.
    #[test]
    fn only_a_regular_file_in_the_image_has_a_size() {
        let file = "Path : /a/f\nSize: 3  On-disk size: 3  regular file\nNID: 44\n";
        assert_eq!(regular_file_size(file), Some(3));
        let dir = "Path : /a\nSize: 40  On-disk size: 40  directory\nNID: 40\n";
        assert_eq!(regular_file_size(dir), None);
        assert_eq!(regular_file_size(""), None);
    }

    #[test]
    fn only_store_files_this_machine_lacks_are_missed() {
        // The map's store files are made up, so this machine lacks them;
        // the unsent file outside the store is data, not a program.
        let running = Running::parse(&answer(&[])).unwrap();
        let dir = std::env::temp_dir();
        assert_eq!(
            running.missing(&dir),
            vec![
                "/nix/store/aaa-bash-5.3/bin/bash",
                "/nix/store/bbb-glibc-2.44/lib/libc.so.6"
            ]
        );
    }

    #[test]
    fn a_position_independent_file_moves_by_its_base() {
        let mut file = Cursor::new(elf(0));
        assert_eq!(load_offset(&mut file, 0x7f0000000000), Some(0x7f0000000000));
    }

    #[test]
    fn a_program_linked_where_it_runs_does_not_move() {
        let mut file = Cursor::new(elf(0x400000));
        assert_eq!(load_offset(&mut file, 0x400000), Some(0));
    }

    #[test]
    fn a_file_that_is_not_elf_has_no_offset() {
        let mut file = Cursor::new(b"#!/bin/sh\necho hello\n".repeat(8));
        assert_eq!(load_offset(&mut file, 0x400000), None);
    }

    #[test]
    fn a_segment_linked_below_its_offset_has_no_offset() {
        // A corrupt first segment linked at 0 but read from 0x1000 has no
        // address its file's start could be at (found by fuzz/elf).
        let mut b = elf(0);
        let p = ELF_HEADER_LEN;
        b[p + P_OFFSET..p + P_OFFSET + 8].copy_from_slice(&0x1000u64.to_le_bytes());
        assert_eq!(load_offset(&mut Cursor::new(b), 0x400000), None);
    }

    #[test]
    fn a_note_segment_longer_than_the_file_has_no_build_id() {
        // A corrupt note segment's size is no allocation to make before
        // reading: the file ends long before it, so there is no build ID
        // (found by fuzz/elf).
        let mut b = elf(0);
        let p = ELF_HEADER_LEN;
        b[p..p + 4].copy_from_slice(&PT_NOTE.to_le_bytes());
        b[p + P_FILESZ..p + P_FILESZ + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(build_id(&mut Cursor::new(b)), None);
    }

    /// A 64-bit ELF file whose one program header is a note segment
    /// holding a GNU build ID note for `id`, as vmlinux has, read back as
    /// hex; and a file whose note is of another kind, which has none.
    #[test]
    fn a_build_id_is_read_from_the_note_segment() {
        let elf_with_note = |note_type: u32| {
            let mut b = elf(0);
            let p = ELF_HEADER_LEN;
            let note = ELF_HEADER_LEN + PHDR_LEN;
            b[p..p + 4].copy_from_slice(&PT_NOTE.to_le_bytes());
            b[p + P_OFFSET..p + P_OFFSET + 8].copy_from_slice(&(note as u64).to_le_bytes());
            let mut body = Vec::new();
            body.extend(4u32.to_le_bytes());
            body.extend(3u32.to_le_bytes());
            body.extend(note_type.to_le_bytes());
            body.extend(b"GNU\0");
            body.extend([0x15, 0xf1, 0x13]);
            body.push(0);
            b[p + P_FILESZ..p + P_FILESZ + 8].copy_from_slice(&(body.len() as u64).to_le_bytes());
            b.extend(body);
            b
        };

        let mut file = Cursor::new(elf_with_note(NT_GNU_BUILD_ID));
        assert_eq!(build_id(&mut file).as_deref(), Some("15f113"));
        let mut other = Cursor::new(elf_with_note(NT_GNU_BUILD_ID + 1));
        assert_eq!(build_id(&mut other), None);
    }

    #[test]
    fn an_answer_without_a_pid_is_no_answer() {
        assert_eq!(Running::parse(b""), None);
        let maps_only = rewind_init::section_header(SECTION_MAPS, 0);
        assert_eq!(Running::parse(maps_only.as_bytes()), None);
    }
}
