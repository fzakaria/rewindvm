//! Guest memory: anonymous RAM, and the read-only input image.

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};

use crate::layout::PAGE_SIZE;

/// Whether the host took the advice to back a mapping with huge pages.
#[derive(Debug)]
pub enum HugePages {
    Advised,
    /// The host refused it, for this reason; the mapping works as before.
    Refused(std::io::Error),
}

/// What madvise's return `advised`, with `error` the errno it left, says
/// of the advice.
fn huge_pages(advised: libc::c_int, error: std::io::Error) -> HugePages {
    match advised {
        0 => HugePages::Advised,
        _ => HugePages::Refused(error),
    }
}

/// A host mapping that backs a range of guest physical memory.
#[derive(Debug)]
pub struct Mapping {
    ptr: NonNull<u8>,
    len: usize,
    /// One bit for each page, set once anything has written the page
    /// since the mapping was made: the monitor through [`Mapping::write`],
    /// or whatever the caller of [`Mapping::mark`] names, the guest as
    /// KVM's dirty log reports it among them. A fresh mapping is zero, so
    /// a page with no bit set is zero still, and a full keyframe lists
    /// only the pages with a bit set rather than hashing all of memory.
    written: Vec<u64>,
}

/// The bits of one word of [`Mapping::written`].
const WORD_BITS: usize = u64::BITS as usize;

// SAFETY: the mapping is plain memory owned by this struct; the vCPU thread
// and the monitor thread never touch it at the same time, because the
// monitor only reads or writes guest memory while the vCPU is stopped in an
// exit.
unsafe impl Send for Mapping {}

impl Mapping {
    /// Zeroed anonymous memory. MAP_NORESERVE on Linux so a large guest costs
    /// only what it touches.
    pub fn anonymous(len: usize) -> Result<Self> {
        #[cfg(target_os = "linux")]
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        #[cfg(not(target_os = "linux"))]
        let flags = libc::MAP_PRIVATE | libc::MAP_ANON;
        // SAFETY: a fresh anonymous mapping aliases nothing.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                flags,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            bail!(
                "mmap of {len} bytes failed: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(Mapping {
            ptr: NonNull::new(ptr.cast()).expect("mmap returns null only with MAP_FIXED"),
            len,
            written: vec![0; len.div_ceil(PAGE_SIZE).div_ceil(WORD_BITS)],
        })
    }

    /// Notes that the pages holding `len` bytes at `offset` were written,
    /// for a writer that goes through [`Mapping::as_mut_slice`].
    pub fn mark(&mut self, offset: u64, len: usize) {
        if len == 0 {
            return;
        }
        let Ok(start) = usize::try_from(offset) else {
            return;
        };
        let first = start / PAGE_SIZE;
        let last = start.saturating_add(len - 1) / PAGE_SIZE;
        for page in first..=last.min(self.len.saturating_sub(1) / PAGE_SIZE) {
            self.written[page / WORD_BITS] |= 1 << (page % WORD_BITS);
        }
    }

    /// Notes that page `page` was written, as [`Mapping::mark`] does.
    pub fn mark_page(&mut self, page: usize) {
        self.mark(page as u64 * PAGE_SIZE as u64, PAGE_SIZE);
    }

    /// Returns a snapshot of the written-page bitmap (one bit per `PAGE_SIZE`
    /// guest page), used by [`crate::checkpoint::Checkpoints`] right after
    /// boot so rewinding an untouched origin page zeroes it directly without
    /// re-running `write_boot(BootInto::Scratch)`.
    pub(crate) fn clone_written_bitmap(&self) -> Vec<u64> {
        self.written.clone()
    }

    /// Whether `page` is set in a bitmap returned by [`Mapping::clone_written_bitmap`].
    pub(crate) fn page_in_bitmap(bits: &[u64], page: usize) -> bool {
        bits.get(page / WORD_BITS)
            .is_some_and(|w| (w & (1 << (page % WORD_BITS))) != 0)
    }

    /// The pages written since the mapping was made, in order, each once.
    /// Every other page is zero.
    pub fn written_pages(&self) -> Vec<usize> {
        let pages = self.len / PAGE_SIZE;
        let mut written = Vec::new();
        for (word, bits) in self.written.iter().enumerate() {
            let mut bits = *bits;
            while bits != 0 {
                let page = word * WORD_BITS + bits.trailing_zeros() as usize;
                if page < pages {
                    written.push(page);
                }
                bits &= bits - 1;
            }
        }
        written
    }

    /// A file mapped read-only into a zeroed region rounded up to `align`.
    ///
    /// The file alone is not mapped because the guest may read the tail of
    /// the region past the end of the file, and a mapping past end of file
    /// raises SIGBUS in the monitor. The anonymous region underneath reads
    /// as zeros there instead.
    pub fn file(path: &Path, align: usize) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let file_len = file.metadata()?.len() as usize;
        if file_len == 0 {
            bail!("{} is empty", path.display());
        }
        let len = file_len.div_ceil(align) * align;
        let region = Self::anonymous(len)?;

        // SAFETY: MAP_FIXED over the start of our own region, which nothing
        // else refers to yet.
        let ptr = unsafe {
            libc::mmap(
                region.ptr.as_ptr().cast(),
                file_len.div_ceil(PAGE_SIZE) * PAGE_SIZE,
                libc::PROT_READ,
                libc::MAP_PRIVATE | libc::MAP_FIXED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            bail!(
                "mmap of {} failed: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
        }
        Ok(region)
    }

    /// Asks the host to back the mapping with 2 MiB pages where it can,
    /// so filling or freeing it takes one page fault or free per 2 MiB
    /// rather than per 4 KiB page. The advice is optional: a host without
    /// transparent huge pages, or a sandbox that refuses the advice,
    /// leaves the mapping as it was, in 4 KiB pages.
    pub fn prefer_huge_pages(&self) -> HugePages {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: advice on our own live mapping changes no contents.
            let advised =
                unsafe { libc::madvise(self.ptr.as_ptr().cast(), self.len, libc::MADV_HUGEPAGE) };
            huge_pages(advised, std::io::Error::last_os_error())
        }
        #[cfg(not(target_os = "linux"))]
        {
            huge_pages(-1, std::io::Error::from_raw_os_error(libc::ENOSYS))
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn host_addr(&self) -> u64 {
        self.ptr.as_ptr() as u64
    }

    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: the mapping is live and `len` bytes long.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: the mapping is live, `len` bytes long, and we hold it
        // exclusively.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }

    /// Reads guest memory at guest physical address `gpa` (subtracting `RAM_BASE`).
    pub fn read_gpa(&self, gpa: u64, buf: &mut [u8]) -> Result<()> {
        let Some(off) = gpa.checked_sub(crate::layout::RAM_BASE) else {
            bail!("guest physical address {gpa:#x} is below RAM_BASE");
        };
        self.read(off, buf)
    }

    /// Writes guest memory at guest physical address `gpa` (subtracting `RAM_BASE`).
    pub fn write_gpa(&mut self, gpa: u64, buf: &[u8]) -> Result<()> {
        let Some(off) = gpa.checked_sub(crate::layout::RAM_BASE) else {
            bail!("guest physical address {gpa:#x} is below RAM_BASE");
        };
        self.write(off, buf)
    }

    /// Reads guest memory at `offset`, failing rather than reading past the
    /// end: offsets come from the guest.
    pub fn read(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let range = self.range(offset, buf.len())?;
        buf.copy_from_slice(&self.as_slice()[range]);
        Ok(())
    }

    pub fn write(&mut self, offset: u64, buf: &[u8]) -> Result<()> {
        let range = self.range(offset, buf.len())?;
        self.as_mut_slice()[range].copy_from_slice(buf);
        self.mark(offset, buf.len());
        Ok(())
    }

    /// Zero-fills `len` bytes at `offset` without allocating a temporary zero
    /// buffer, marking the touched pages as written.
    pub fn write_zeros(&mut self, offset: u64, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let range = self.range(offset, len)?;
        self.as_mut_slice()[range].fill(0);
        self.mark(offset, len);
        Ok(())
    }
}

/// Sink for bootloader RAM writes (`boot::load_into` / `arm64::boot::load_into`).
/// Implemented by [`Mapping`] (full guest RAM) and [`SinglePageTarget`] (to
/// reconstruct one single origin page on demand without allocating a full
/// scratch copy of guest RAM).
pub(crate) trait WriteTarget {
    fn len(&self) -> usize;
    fn write(&mut self, offset: u64, buf: &[u8]) -> Result<()>;
    #[cfg_attr(
        target_arch = "aarch64",
        allow(dead_code, reason = "used by x86_64 ELF BSS zero-fill in boot.rs")
    )]
    fn write_zeros(&mut self, offset: u64, len: usize) -> Result<()>;
}

impl WriteTarget for Mapping {
    fn len(&self) -> usize {
        Mapping::len(self)
    }

    fn write(&mut self, offset: u64, buf: &[u8]) -> Result<()> {
        Mapping::write(self, offset, buf)
    }

    fn write_zeros(&mut self, offset: u64, len: usize) -> Result<()> {
        Mapping::write_zeros(self, offset, len)
    }
}

/// Captures only the bytes overlapping a single `PAGE_SIZE` guest RAM page
/// during a boot layout replay, avoiding any full-RAM scratch allocation.
pub(crate) struct SinglePageTarget<'a> {
    ram_len: usize,
    page_start: u64,
    buf: &'a mut [u8; PAGE_SIZE],
}

impl<'a> SinglePageTarget<'a> {
    pub(crate) fn new(ram_len: usize, page: u32, buf: &'a mut [u8; PAGE_SIZE]) -> Self {
        buf.fill(0);
        Self {
            ram_len,
            page_start: u64::from(page) * PAGE_SIZE as u64,
            buf,
        }
    }

    fn overlap(&self, offset: u64, len: usize) -> Option<(usize, usize, usize)> {
        let end = offset.checked_add(len as u64)?;
        let page_end = self.page_start + PAGE_SIZE as u64;
        let lo = offset.max(self.page_start);
        let hi = end.min(page_end);
        if lo >= hi {
            return None;
        }
        let src_off = (lo - offset) as usize;
        let dst_off = (lo - self.page_start) as usize;
        let copy_len = (hi - lo) as usize;
        Some((src_off, dst_off, copy_len))
    }
}

impl WriteTarget for SinglePageTarget<'_> {
    fn len(&self) -> usize {
        self.ram_len
    }

    fn write(&mut self, offset: u64, buf: &[u8]) -> Result<()> {
        if let Some((src_off, dst_off, copy_len)) = self.overlap(offset, buf.len()) {
            self.buf[dst_off..dst_off + copy_len]
                .copy_from_slice(&buf[src_off..src_off + copy_len]);
        }
        Ok(())
    }

    fn write_zeros(&mut self, offset: u64, len: usize) -> Result<()> {
        if let Some((_, dst_off, copy_len)) = self.overlap(offset, len) {
            self.buf[dst_off..dst_off + copy_len].fill(0);
        }
        Ok(())
    }
}

impl Mapping {

    fn range(&self, offset: u64, len: usize) -> Result<std::ops::Range<usize>> {
        let start = usize::try_from(offset)?;
        let end = start.checked_add(len).context("VM address overflow")?;
        if end > self.len {
            bail!("VM range {start:#x}..{end:#x} is outside its RAM");
        }
        Ok(start..end)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: we own the mapping and nothing refers to it any more.
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), self.len);
        }
    }
}

/// Read-only bytes of a cached file (such as a guest `vmlinux`/`Image`), backed
/// by a shared `MAP_PRIVATE` read-only mapping so repeated VM boots avoid
/// re-reading tens of megabytes through `read(2)` and temporary `Vec` buffers.
pub(crate) enum CachedFile {
    Mmap { ptr: NonNull<u8>, len: usize },
    Owned(Vec<u8>),
}

// SAFETY: `CachedFile` is immutable after construction and owns its mapping.
unsafe impl Send for CachedFile {}
// SAFETY: `CachedFile` is immutable after construction.
unsafe impl Sync for CachedFile {}

impl std::ops::Deref for CachedFile {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            CachedFile::Mmap { ptr, len } => {
                // SAFETY: `ptr` is valid for `len` read-only bytes until drop.
                unsafe { std::slice::from_raw_parts(ptr.as_ptr(), *len) }
            }
            CachedFile::Owned(v) => v.as_slice(),
        }
    }
}

impl Drop for CachedFile {
    fn drop(&mut self) {
        if let CachedFile::Mmap { ptr, len } = self {
            // SAFETY: we own this read-only mapping and `len > 0`.
            unsafe {
                libc::munmap(ptr.as_ptr().cast(), *len);
            }
        }
    }
}

struct CachedFileEntry {
    len: u64,
    modified: Option<SystemTime>,
    data: Arc<CachedFile>,
}

/// Returns the immutable bytes of `path`, caching a read-only `mmap` per
/// `(path, len, mtime)` inside this process.
pub(crate) fn read_file_cached(path: &Path) -> Result<Arc<CachedFile>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedFileEntry>>> = OnceLock::new();
    let meta = std::fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    let len = meta.len();
    let modified = meta.modified().ok();

    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(entry) = guard.get(path)
        && entry.len == len
        && entry.modified == modified
    {
        return Ok(Arc::clone(&entry.data));
    }

    let data = if len == 0 {
        Arc::new(CachedFile::Owned(Vec::new()))
    } else {
        let file = File::open(path).with_context(|| format!("reading {}", path.display()))?;
        let map_len = usize::try_from(len).context("file too large to map")?;
        // SAFETY: read-only private mapping of `file` for its exact byte length.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            let bytes =
                std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
            Arc::new(CachedFile::Owned(bytes))
        } else {
            Arc::new(CachedFile::Mmap {
                ptr: NonNull::new(ptr.cast()).expect("non-null mmap pointer"),
                len: map_len,
            })
        }
    };

    if let Ok(mut guard) = cache.lock() {
        guard.insert(
            path.to_path_buf(),
            CachedFileEntry {
                len,
                modified,
                data: Arc::clone(&data),
            },
        );
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Huge pages are advice: a host that refuses MADV_HUGEPAGE, as one
    /// without transparent huge pages does with EINVAL, leaves a mapping
    /// that reads and writes as one that took it.
    #[test]
    fn refused_huge_page_advice_leaves_a_working_mapping() {
        let refused = huge_pages(-1, std::io::Error::from_raw_os_error(libc::EINVAL));
        assert!(matches!(refused, HugePages::Refused(_)));
        assert!(matches!(
            huge_pages(0, std::io::Error::from_raw_os_error(0)),
            HugePages::Advised
        ));

        let mut ram = Mapping::anonymous(2 * PAGE_SIZE).unwrap();
        let _advice = ram.prefer_huge_pages();
        ram.write(PAGE_SIZE as u64, &[7]).unwrap();
        let mut byte = [0];
        ram.read(PAGE_SIZE as u64, &mut byte).unwrap();
        assert_eq!(byte, [7]);
    }

    /// A mapping lists the pages written to it: none at first, each page
    /// a write touches, a write across a page boundary both of its pages,
    /// a page marked by a writer that went around `write`, and each once
    /// however often it was written, in page order.
    #[test]
    fn a_mapping_lists_the_pages_written_to_it() {
        let mut ram = Mapping::anonymous(8 * PAGE_SIZE).unwrap();
        assert!(ram.written_pages().is_empty());
        ram.write(5 * PAGE_SIZE as u64, &[1]).unwrap();
        ram.write(2 * PAGE_SIZE as u64 - 1, &[1, 2]).unwrap();
        ram.write(5 * PAGE_SIZE as u64 + 100, &[3]).unwrap();
        ram.mark_page(7);
        ram.mark(0, 0);
        assert_eq!(ram.written_pages(), [1, 2, 5, 7]);

        // A mark past the end names no page past the end.
        ram.mark(7 * PAGE_SIZE as u64, 3 * PAGE_SIZE);
        assert_eq!(ram.written_pages(), [1, 2, 5, 7]);

        let bits = ram.clone_written_bitmap();
        assert!(Mapping::page_in_bitmap(&bits, 1));
        assert!(Mapping::page_in_bitmap(&bits, 7));
        assert!(!Mapping::page_in_bitmap(&bits, 0));
        assert!(!Mapping::page_in_bitmap(&bits, 3));
        assert!(!Mapping::page_in_bitmap(&bits, 999));
    }

    #[test]
    fn read_file_cached_returns_bytes_and_refreshes_on_change() {
        let dir = std::env::temp_dir().join(format!("rewind-cached-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("kernel.bin");
        std::fs::write(&path, b"hello rewind kernel").unwrap();

        let a = read_file_cached(&path).unwrap();
        let b = read_file_cached(&path).unwrap();
        assert_eq!(&a[..], b"hello rewind kernel");
        assert!(Arc::ptr_eq(&a, &b), "unchanged file must hit cache");

        std::fs::write(&path, b"updated rewind kernel bytes!!").unwrap();
        let c = read_file_cached(&path).unwrap();
        assert_eq!(&c[..], b"updated rewind kernel bytes!!");
        assert!(!Arc::ptr_eq(&a, &c), "changed length/mtime must reload");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_page_target_matches_full_mapping_byte_for_byte() {
        let mut full = Mapping::anonymous(4 * PAGE_SIZE).unwrap();
        let writes: Vec<(u64, Vec<u8>)> = vec![
            (0, vec![0xAA; 16]),
            ((PAGE_SIZE - 4) as u64, vec![1, 2, 3, 4, 5, 6, 7, 8]),
            ((PAGE_SIZE + 100) as u64, vec![0xBB; PAGE_SIZE + 50]),
        ];
        for (off, data) in &writes {
            full.write(*off, data).unwrap();
        }
        full.write_zeros((PAGE_SIZE + 200) as u64, 64).unwrap();

        for page in 0..4u32 {
            let mut single = [0xFFu8; PAGE_SIZE];
            let mut target = SinglePageTarget::new(full.len(), page, &mut single);
            for (off, data) in &writes {
                target.write(*off, data).unwrap();
            }
            target.write_zeros((PAGE_SIZE + 200) as u64, 64).unwrap();
            let start = page as usize * PAGE_SIZE;
            assert_eq!(&single[..], &full.as_slice()[start..start + PAGE_SIZE]);
        }
    }
}
