//! Deterministic, crash-consistent, file-backed copy-on-write paravirtual block
//! device (`rewind-blk` / `/dev/rwd0`).
//!
//! Models a real disk controller with a volatile write cache while keeping
//! bulk disk bytes off RAM so multi-tens-of-GB volumes (e.g. large PostgreSQL
//! databases) run and branch across many parallel workers without OOM:
//!
//! - All written 4 KiB blocks (both durable `committed` blocks and uncommitted
//!   volatile `dirty` blocks) live in an unlinked host backing file via
//!   positional `pread`/`pwrite` (`FileExt`), never buffered in process RAM.
//! - Committed blocks are indexed by a 2-level `Arc`-CoW block table
//!   (`block_idx -> backing_offset`), using ~8 bytes per allocated 4 KiB block
//!   (~2 MiB RAM per GiB written) and making `checkpoint()`/`rewind()` O(1)
//!   with respect to disk bytes.
//! - Optional read-only `base_image` files are shared across workers through
//!   the OS page cache with zero private RAM duplication; unmodified blocks
//!   fall through to `base_image`.
//! - Live checkpoints pin backing offsets `< pinned_len`. Steady-state
//!   overwrites reuse unpinned slots via a freelist so overwriting a 10 GiB
//!   volume repeatedly stays ~10 GiB on host disk, and `rewind(cp)` calls
//!   `ftruncate` to reclaim branch writes immediately.
//! - Persisted [`DiskSnapshot`]s store 4 KiB BLAKE3 hashes in `rewind-store`
//!   via [`crate::snapshot::Pages`] (streamed in 1 MiB batches) instead of
//!   embedding raw disk bytes inline.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::snapshot::{Pages, ZERO_PAGE};

pub const SECTOR_SIZE: usize = 512;
pub const BLOCK_SIZE: usize = 4096;
const SECTORS_PER_BLOCK: u64 = (BLOCK_SIZE / SECTOR_SIZE) as u64;

/// Number of 4 KiB block entries per L2 leaf (`1024 * 4 KiB = 4 MiB` per leaf).
const L2_SHIFT: u32 = 10;
const L2_LEN: usize = 1 << L2_SHIFT;
const L2_MASK: usize = L2_LEN - 1;

/// Raw encoding inside an L2 leaf `[u64; L2_LEN]`.
const ENTRY_UNMAPPED: u64 = 0;
const ENTRY_ZERO: u64 = u64::MAX;

/// Streaming batch size (256 × 4 KiB = 1 MiB) for `DiskSnapshot` put/get.
const SNAPSHOT_BATCH_BLOCKS: usize = 256;

static NEXT_DISK_FILE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_DISK_OWNER_ID: AtomicU64 = AtomicU64::new(1);

/// Deterministic disk fault injection profile for a [`VirtualDisk`].
///
/// All fields default to `0`, preserving zero-latency, all-or-nothing volatile
/// write-cache power-loss semantics when unconfigured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskFaultConfig {
    /// Deterministic PRNG seed for disk latency jitter, I/O errors, partial
    /// flushes, and torn writes.
    #[serde(default)]
    pub seed: u64,
    /// Virtual-time delay added per `BLK_OP_READ` (microseconds).
    #[serde(default)]
    pub read_latency_us: u64,
    /// Virtual-time delay added per `BLK_OP_WRITE` / `BLK_OP_WRITE_FUA` (microseconds).
    #[serde(default)]
    pub write_latency_us: u64,
    /// Virtual-time delay added per `BLK_OP_FLUSH` (microseconds).
    #[serde(default)]
    pub flush_latency_us: u64,
    /// Deterministic uniform `[0, jitter_us]` random latency jitter added to
    /// each disk operation (microseconds), shifting cross-node storage timing.
    #[serde(default)]
    pub jitter_us: u64,
    /// Probability (parts per million, `0..=1_000_000`) per uncommitted dirty
    /// sector to persist out-of-order into durable storage during
    /// [`VirtualDisk::on_power_loss`], modeling non-atomic write-cache draining.
    #[serde(default)]
    pub partial_flush_on_crash_ppm: u32,
    /// Probability (parts per million, `0..=1_000_000`) per uncommitted dirty
    /// sector to tear mid-sector during [`VirtualDisk::on_power_loss`] (first
    /// `k` bytes new, remaining `512 - k` bytes old committed data).
    #[serde(default)]
    pub torn_write_on_crash_ppm: u32,
    /// Probability (parts per million, `0..=1_000_000`) per disk I/O operation
    /// to fail with `BLK_STATUS_IOERR` (`EIO`).
    #[serde(default)]
    pub io_error_ppm: u32,
}

impl DiskFaultConfig {
    /// Returns true if any latency, error, partial-flush, or torn-write fault
    /// is enabled.
    pub fn is_active(&self) -> bool {
        self.read_latency_us > 0
            || self.write_latency_us > 0
            || self.flush_latency_us > 0
            || self.jitter_us > 0
            || self.partial_flush_on_crash_ppm > 0
            || self.torn_write_on_crash_ppm > 0
            || self.io_error_ppm > 0
    }
}

/// Construction options for [`VirtualDisk::open`].
#[derive(Clone, Debug, Default)]
pub struct DiskOptions {
    /// Virtual disk capacity in bytes (rounded up to a 4 KiB multiple, min 1 MiB).
    /// When `base_image` is set, effective capacity is `max(capacity_bytes, base_len)`.
    pub capacity_bytes: u64,
    /// Optional read-only raw base image file; unmodified blocks fall through to it.
    pub base_image: Option<PathBuf>,
    /// Optional expected BLAKE3 digest of `base_image`, verified against the
    /// exact file descriptor attached to the guest so atomic renames or
    /// in-place mutations fail loudly instead of silently serving different bytes.
    pub expected_base_hash: Option<[u8; 32]>,
    /// Optional host directory for the unlinked CoW backing file (defaults to
    /// `REWIND_DISK_DIR`, `$REWIND_HOME/tmp/disks`, or `$XDG_DATA_HOME/rewind/tmp/disks`).
    pub spill_dir: Option<PathBuf>,
}

/// Per-crash breakdown returned by [`VirtualDisk::on_power_loss_detail`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerLossOutcome {
    pub dirty_dropped: u64,
    pub partial_flushed: u64,
    pub torn_sectors: u64,
}

impl PowerLossOutcome {
    /// Returns `true` if any volatile sector was dropped, partially flushed,
    /// or torn by this power-loss event.
    pub fn has_effect(self) -> bool {
        self.dirty_dropped > 0 || self.partial_flushed > 0 || self.torn_sectors > 0
    }
}

/// Runtime counters for a node's paravirtual disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskStats {
    pub capacity_bytes: u64,
    pub reads: u64,
    pub writes: u64,
    pub fua_writes: u64,
    pub flushes: u64,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub committed_blocks: u64,
    pub dirty_sectors: u64,
    pub dirty_dropped_on_crash: u64,
    pub power_losses: u64,
    #[serde(default)]
    pub partial_flushed_on_crash: u64,
    #[serde(default)]
    pub torn_sectors_on_crash: u64,
    #[serde(default)]
    pub io_errors_injected: u64,
    #[serde(default)]
    pub total_delay_ns: u64,
    /// Current physical length (bytes) of the unlinked host backing file.
    #[serde(default)]
    pub backing_file_bytes: u64,
}

/// Compact, content-addressed point-in-time snapshot of a [`VirtualDisk`],
/// stored inside [`crate::cluster::ClusterNodeKeyframe`] so snapshot, restore,
/// and fork preserve exact committed and volatile write-cache state without
/// embedding bulk disk bytes inline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskSnapshot {
    pub capacity_bytes: u64,
    /// Optional read-only base image path that unmodified blocks fall through to.
    #[serde(default)]
    pub base_image: Option<PathBuf>,
    /// BLAKE3 content hash of `base_image` at snapshot time, verified on restore
    /// so mutating or replacing the base file on disk fails loudly instead of
    /// silently serving different bytes.
    #[serde(default)]
    pub base_image_hash: Option<[u8; 32]>,
    /// `(block_idx, blake3_hash)` for every committed 4 KiB overlay block.
    /// `ZERO_PAGE` represents an explicit zero block shadowing `base_image`.
    pub committed_hashes: Vec<(u64, [u8; 32])>,
    /// `(block_idx, sector_mask, blake3_hash)` for every dirty volatile block.
    /// Each hash names a 4 KiB page in `Pages` holding dirty sectors at their
    /// 512-byte offsets (`ZERO_PAGE` when `sector_mask == 0xFF` and all zero).
    pub dirty_hashes: Vec<(u64, u8, [u8; 32])>,
    pub stats: DiskStats,
    #[serde(default)]
    pub faults: DiskFaultConfig,
    #[serde(default)]
    pub rng_state: u64,
}

impl DiskSnapshot {
    /// Iterates every non-zero content-addressed 4 KiB page hash referenced by
    /// this disk snapshot (used by `rewind gc` to preserve live disk blocks).
    pub fn referenced_hashes(&self) -> impl Iterator<Item = [u8; 32]> + '_ {
        self.committed_hashes
            .iter()
            .map(|&(_, h)| h)
            .chain(self.dirty_hashes.iter().map(|&(_, _, h)| h))
            .filter(|h| *h != ZERO_PAGE)
    }

    /// Validates structural invariants enforced on restore without touching
    /// external files or the page store, so restore and `rewind gc` reject
    /// malformed disk snapshots identically.
    pub fn validate_structure(&self) -> Result<()> {
        match (&self.base_image, self.base_image_hash) {
            (None, None) | (Some(_), Some(_)) => {}
            (Some(_), None) => {
                bail!("disk snapshot has `base_image` without `base_image_hash`");
            }
            (None, Some(_)) => {
                bail!("disk snapshot has `base_image_hash` without `base_image`");
            }
        }
        let capacity_bytes = self.capacity_bytes.max(1024 * 1024);
        let max_blocks = capacity_bytes.div_ceil(BLOCK_SIZE as u64);
        let mut seen_committed: HashSet<u64> = HashSet::with_capacity(self.committed_hashes.len());
        for &(blk_idx, _) in &self.committed_hashes {
            if blk_idx >= max_blocks {
                bail!(
                    "disk snapshot committed block {blk_idx} exceeds capacity ({max_blocks} blocks)"
                );
            }
            if !seen_committed.insert(blk_idx) {
                bail!("disk snapshot contains duplicate committed block {blk_idx}");
            }
        }
        let mut seen_dirty: HashSet<u64> = HashSet::with_capacity(self.dirty_hashes.len());
        for &(blk_idx, mask, _) in &self.dirty_hashes {
            if blk_idx >= max_blocks {
                bail!("disk snapshot dirty block {blk_idx} exceeds capacity ({max_blocks} blocks)");
            }
            if mask == 0 {
                bail!("disk snapshot dirty block {blk_idx} has empty sector mask");
            }
            if !seen_dirty.insert(blk_idx) {
                bail!("disk snapshot contains duplicate dirty block {blk_idx}");
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockEntry {
    Unmapped,
    ExplicitZero,
    Slot(u64),
}

impl BlockEntry {
    #[inline]
    fn encode(self) -> u64 {
        match self {
            BlockEntry::Unmapped => ENTRY_UNMAPPED,
            BlockEntry::ExplicitZero => ENTRY_ZERO,
            BlockEntry::Slot(off) => off + 1,
        }
    }

    #[inline]
    fn decode(raw: u64) -> Self {
        match raw {
            ENTRY_UNMAPPED => BlockEntry::Unmapped,
            ENTRY_ZERO => BlockEntry::ExplicitZero,
            other => BlockEntry::Slot(other - 1),
        }
    }
}

/// 2-level `Arc`-CoW block map from 4 KiB `block_idx` to [`BlockEntry`].
///
/// Cloning the map for a checkpoint copies only the L1 pointer vector while
/// sharing every unmodified 8 KiB L2 leaf (`4 MiB` of disk per leaf).
#[derive(Clone, Debug, Default)]
struct BlockMap {
    l1: Vec<Option<Arc<[u64; L2_LEN]>>>,
    mapped_count: u64,
}

impl BlockMap {
    #[inline]
    fn get(&self, blk_idx: u64) -> BlockEntry {
        let i1 = (blk_idx >> L2_SHIFT) as usize;
        let Some(Some(leaf)) = self.l1.get(i1) else {
            return BlockEntry::Unmapped;
        };
        let i2 = (blk_idx as usize) & L2_MASK;
        BlockEntry::decode(leaf[i2])
    }

    fn set(&mut self, blk_idx: u64, entry: BlockEntry) -> BlockEntry {
        let i1 = (blk_idx >> L2_SHIFT) as usize;
        let i2 = (blk_idx as usize) & L2_MASK;
        if entry == BlockEntry::Unmapped {
            let Some(Some(leaf_arc)) = self.l1.get_mut(i1) else {
                return BlockEntry::Unmapped;
            };
            let prev = BlockEntry::decode(leaf_arc[i2]);
            if prev == BlockEntry::Unmapped {
                return BlockEntry::Unmapped;
            }
            let leaf = Arc::make_mut(leaf_arc);
            leaf[i2] = ENTRY_UNMAPPED;
            self.mapped_count -= 1;
            return prev;
        }
        if i1 >= self.l1.len() {
            self.l1.resize(i1 + 1, None);
        }
        let leaf_arc = self.l1[i1].get_or_insert_with(|| Arc::new([ENTRY_UNMAPPED; L2_LEN]));
        let prev = BlockEntry::decode(leaf_arc[i2]);
        let encoded = entry.encode();
        if leaf_arc[i2] == encoded {
            return prev;
        }
        let leaf = Arc::make_mut(leaf_arc);
        leaf[i2] = encoded;
        if prev == BlockEntry::Unmapped {
            self.mapped_count += 1;
        }
        prev
    }

    fn len(&self) -> u64 {
        self.mapped_count
    }

    fn iter(&self) -> impl Iterator<Item = (u64, BlockEntry)> + '_ {
        self.l1.iter().enumerate().flat_map(|(i1, opt)| {
            opt.iter().flat_map(move |leaf| {
                let base = (i1 as u64) << L2_SHIFT;
                leaf.iter().enumerate().filter_map(move |(i2, &raw)| {
                    if raw == ENTRY_UNMAPPED {
                        None
                    } else {
                        Some((base | (i2 as u64), BlockEntry::decode(raw)))
                    }
                })
            })
        })
    }
}

/// Volatile write-cache state for one 4 KiB block, stored in the backing file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirtyBlock {
    /// All 8 sectors (4 KiB) were written into `slot` in `backing`.
    /// On `flush()`, `slot` promotes directly into `committed` with zero I/O.
    Full { slot: u64 },
    /// Explicit all-zero 4 KiB block (zero backing space used).
    FullZero,
    /// Subset of 512 B sectors (`mask` bit `i` set => sector `i` is dirty),
    /// stored at `slot + i * 512` in `backing`.
    Partial { slot: u64, mask: u8 },
}

impl DirtyBlock {
    #[inline]
    fn sector_count(self) -> u64 {
        match self {
            DirtyBlock::Full { .. } | DirtyBlock::FullZero => SECTORS_PER_BLOCK,
            DirtyBlock::Partial { mask, .. } => u64::from(mask.count_ones()),
        }
    }

    #[inline]
    fn slot(self) -> Option<u64> {
        match self {
            DirtyBlock::Full { slot } | DirtyBlock::Partial { slot, .. } => Some(slot),
            DirtyBlock::FullZero => None,
        }
    }
}

/// Computes the streaming BLAKE3 content hash of `path` by reading the open
/// file descriptor via positional `pread` (`FileExt::read_at`). Never trusts
/// stat metadata caches, because shared `mmap` writes on APFS can modify file
/// contents without changing `mtime` or `ctime`.
pub fn hash_file(path: &Path) -> Result<[u8; 32]> {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let file = File::open(&canonical)
        .with_context(|| format!("opening file for BLAKE3 hash {}", canonical.display()))?;
    hash_open_file(&canonical, &file)
}

/// Hashes the exact open file descriptor `file` via positional `pread`
/// (`FileExt::read_at`), never reopening the pathname so atomic renames cannot
/// cause the verified digest to differ from the descriptor attached to the guest.
fn hash_open_file(display_path: &Path, file: &File) -> Result<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut off = 0u64;
    loop {
        let n = file
            .read_at(&mut buf, off)
            .with_context(|| format!("hashing disk base image {}", display_path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        off = off.saturating_add(n as u64);
    }
    Ok(*hasher.finalize().as_bytes())
}

/// Policy for sealing a read-only base disk image at open time.
///
/// Production code always uses [`BaseSealPolicy::CowOrCopy`]: tries an O(1)
/// kernel CoW clone first and falls back to a private unlinked copy so host
/// writes, `mmap` mutations, renames, or unlinks never perturb guest reads or
/// checkpoint rewinds (#1067).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BaseSealPolicy {
    CowOrCopy,
    #[cfg(test)]
    CopyOnly,
    #[cfg(test)]
    Unsealed,
}

/// Attempts an O(1) kernel CoW clone of the open file descriptor `src` into a
/// private `0o600` named file `rewind-xfer-<pid>-<seq>.bin` inside `dst_dir`
/// (`fclonefileat` on macOS APFS, `FICLONE` on Linux Btrfs/XFS). Returns `None`
/// if unsupported or across filesystems.
fn try_cow_clone_named(src: &File, dst_dir: &Path, prefix: &str) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;

        unsafe extern "C" {
            fn fclonefileat(
                srcfd: libc::c_int,
                dst_dirfd: libc::c_int,
                dst: *const libc::c_char,
                flags: u32,
            ) -> libc::c_int;
        }

        fs::create_dir_all(dst_dir).ok()?;
        let dir_file = File::open(dst_dir).ok()?;
        let pid = std::process::id();
        for _ in 0..16 {
            let seq = NEXT_DISK_FILE_ID.fetch_add(1, Ordering::Relaxed);
            let name = format!("{prefix}-{pid}-{seq}.bin");
            let full = dst_dir.join(&name);
            let c_name = CString::new(name.as_bytes()).ok()?;
            // SAFETY: `src` and `dir_file` are valid open file descriptors and
            // `c_name` is a NUL-terminated relative filename.
            let rc = unsafe { fclonefileat(src.as_raw_fd(), dir_file.as_raw_fd(), c_name.as_ptr(), 0) };
            if rc == 0 {
                if let Ok(f) = File::open(&full) {
                    // SAFETY: `f` is a valid open file descriptor; restrict mode to 0o600.
                    let _ = unsafe { libc::fchmod(f.as_raw_fd(), 0o600) };
                }
                return Some(full);
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::AlreadyExists {
                continue;
            }
            return None;
        }
        None
    }
    #[cfg(target_os = "linux")]
    {
        const FICLONE: libc::c_ulong = 0x4004_9409;
        fs::create_dir_all(dst_dir).ok()?;
        let pid = std::process::id();
        for _ in 0..16 {
            let seq = NEXT_DISK_FILE_ID.fetch_add(1, Ordering::Relaxed);
            let full = dst_dir.join(format!("{prefix}-{pid}-{seq}.bin"));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&full)
            {
                Ok(dst) => {
                    // SAFETY: `dst` and `src` are valid open regular file descriptors.
                    let rc = unsafe { libc::ioctl(dst.as_raw_fd(), FICLONE as _, src.as_raw_fd()) };
                    if rc == 0 {
                        return Some(full);
                    }
                    drop(dst);
                    let _ = fs::remove_file(&full);
                    return None;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
        }
        None
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (src, dst_dir, prefix);
        None
    }
}

/// Attempts an O(1) kernel CoW clone of the open file descriptor `src` into a
/// private, immediately-unlinked `0o600` file in `spill_dir`.
fn try_cow_clone_unlinked(src: &File, spill_dir: Option<&Path>) -> Option<File> {
    #[cfg(target_os = "macos")]
    {
        let dir = resolve_spill_dir(spill_dir);
        let full = try_cow_clone_named(src, &dir, "rewind-base")?;
        let opened = File::open(&full).ok();
        let _ = fs::remove_file(&full);
        opened
    }
    #[cfg(target_os = "linux")]
    {
        const FICLONE: libc::c_ulong = 0x4004_9409;
        let dst = create_unlinked_backing_file(spill_dir).ok()?;
        // SAFETY: `dst` and `src` are valid open regular file descriptors.
        let rc = unsafe { libc::ioctl(dst.as_raw_fd(), FICLONE as _, src.as_raw_fd()) };
        if rc == 0 { Some(dst) } else { None }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (src, spill_dir);
        None
    }
}

/// Copies `src` into a private unlinked `0o600` file in `spill_dir` while
/// streaming its BLAKE3 content hash and exact byte length in a single pass.
fn copy_and_hash_to_unlinked(
    src: &File,
    display_path: &Path,
    spill_dir: Option<&Path>,
) -> Result<(File, u64, [u8; 32])> {
    let dst = create_unlinked_backing_file(spill_dir)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut off = 0u64;
    loop {
        let n = src
            .read_at(&mut buf, off)
            .with_context(|| format!("reading disk base image {}", display_path.display()))?;
        if n == 0 {
            break;
        }
        dst.write_all_at(&buf[..n], off).with_context(|| {
            format!(
                "sealing private copy of disk base image {} at offset {off}",
                display_path.display()
            )
        })?;
        hasher.update(&buf[..n]);
        off = off.saturating_add(n as u64);
    }
    Ok((dst, off, *hasher.finalize().as_bytes()))
}

#[derive(Debug)]
struct BaseDisk {
    path: PathBuf,
    file: File,
    len: u64,
    hash: [u8; 32],
}

impl BaseDisk {
    fn open(
        path: &Path,
        expected_hash: Option<[u8; 32]>,
        spill_dir: Option<&Path>,
    ) -> Result<Arc<Self>> {
        Self::open_inner(path, expected_hash, spill_dir, BaseSealPolicy::CowOrCopy)
    }

    fn open_inner(
        path: &Path,
        expected_hash: Option<[u8; 32]>,
        spill_dir: Option<&Path>,
        policy: BaseSealPolicy,
    ) -> Result<Arc<Self>> {
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let orig = File::open(&canonical)
            .with_context(|| format!("opening read-only disk base image {}", canonical.display()))?;

        let (file, len, hash) = match policy {
            BaseSealPolicy::CowOrCopy => {
                if let Some(cloned) = try_cow_clone_unlinked(&orig, spill_dir) {
                    let hash = hash_open_file(&canonical, &cloned)?;
                    let len = cloned
                        .metadata()
                        .with_context(|| format!("stat disk base image {}", canonical.display()))?
                        .len();
                    (cloned, len, hash)
                } else {
                    copy_and_hash_to_unlinked(&orig, &canonical, spill_dir)?
                }
            }
            #[cfg(test)]
            BaseSealPolicy::CopyOnly => copy_and_hash_to_unlinked(&orig, &canonical, spill_dir)?,
            #[cfg(test)]
            BaseSealPolicy::Unsealed => {
                let hash = hash_open_file(&canonical, &orig)?;
                let len = orig
                    .metadata()
                    .with_context(|| format!("stat disk base image {}", canonical.display()))?
                    .len();
                (orig, len, hash)
            }
        };

        if let Some(expected) = expected_hash
            && hash != expected
        {
            bail!(
                "base disk image {} changed on disk (content hash mismatch; expected {}, got {})",
                canonical.display(),
                blake3::Hash::from(expected).to_hex(),
                blake3::Hash::from(hash).to_hex()
            );
        }
        Ok(Arc::new(Self {
            path: canonical,
            file,
            len,
            hash,
        }))
    }

    /// Wraps an already-verified private unlinked base descriptor without
    /// rehashing its contents on import (used when the sender verified the
    /// sealed base at open time and authenticated its identity inside the
    /// transfer header, #1139).
    fn from_verified_unlinked_file(
        path: PathBuf,
        file: File,
        len: u64,
        hash: [u8; 32],
    ) -> Arc<Self> {
        Arc::new(Self {
            path,
            file,
            len,
            hash,
        })
    }

    fn read_range(&self, byte_off: u64, out: &mut [u8]) -> Result<()> {
        if byte_off >= self.len {
            out.fill(0);
            return Ok(());
        }
        let avail = (self.len - byte_off).min(out.len() as u64) as usize;
        self.file
            .read_exact_at(&mut out[..avail], byte_off)
            .with_context(|| format!("reading base disk image {}", self.path.display()))?;
        if avail < out.len() {
            out[avail..].fill(0);
        }
        Ok(())
    }
}

/// Persistent, `Arc`-CoW free-slot bitmap tracking every unreferenced 4 KiB
/// backing slot `< log_len`.
///
/// Each L2 leaf is 64 bytes (`[u64; 8]` = 512 slots = 2 MiB of backing file).
/// Retaining `N` checkpoints shares all unmodified leaves via [`Arc`] in O(1)
/// instead of copying a full hole vector per checkpoint, and popping the highest
/// slot `>= pinned_len` runs in O(1) without scanning deferred slots.
const FREE_LEAF_WORDS: usize = 8;
const FREE_LEAF_BITS: usize = FREE_LEAF_WORDS * 64;

#[derive(Clone, Debug, Default)]
struct FreeSlotBitmap {
    /// Sparse L1 table of 64-byte CoW leaves; always trimmed of trailing `None`s.
    l1: Vec<Option<Arc<[u64; FREE_LEAF_WORDS]>>>,
}

impl FreeSlotBitmap {
    fn insert(&mut self, slot_bytes: u64) {
        let idx = (slot_bytes / BLOCK_SIZE as u64) as usize;
        let l1_idx = idx / FREE_LEAF_BITS;
        let bit = idx % FREE_LEAF_BITS;
        if l1_idx >= self.l1.len() {
            self.l1.resize(l1_idx + 1, None);
        }
        let leaf =
            Arc::make_mut(self.l1[l1_idx].get_or_insert_with(|| Arc::new([0u64; FREE_LEAF_WORDS])));
        leaf[bit / 64] |= 1u64 << (bit % 64);
    }

    fn max_slot_bytes(&self) -> Option<u64> {
        let l1_idx = self.l1.len().checked_sub(1)?;
        let leaf = self.l1[l1_idx].as_ref()?;
        for w in (0..FREE_LEAF_WORDS).rev() {
            let word = leaf[w];
            if word != 0 {
                let b = 63 - word.leading_zeros() as usize;
                let idx = l1_idx * FREE_LEAF_BITS + w * 64 + b;
                return Some((idx as u64) * BLOCK_SIZE as u64);
            }
        }
        None
    }

    #[inline]
    fn has_reusable(&self, min_slot_bytes: u64) -> bool {
        self.max_slot_bytes().is_some_and(|s| s >= min_slot_bytes)
    }

    fn pop_ge(&mut self, min_slot_bytes: u64) -> Option<u64> {
        let slot = self.max_slot_bytes()?;
        if slot < min_slot_bytes {
            return None;
        }
        let idx = (slot / BLOCK_SIZE as u64) as usize;
        let l1_idx = idx / FREE_LEAF_BITS;
        let bit = idx % FREE_LEAF_BITS;
        let leaf = Arc::make_mut(self.l1[l1_idx].as_mut().expect("tail leaf is non-empty"));
        leaf[bit / 64] &= !(1u64 << (bit % 64));
        if leaf.iter().all(|&w| w == 0) {
            self.l1[l1_idx] = None;
            while self.l1.last().is_some_and(Option::is_none) {
                self.l1.pop();
            }
        }
        Some(slot)
    }

    fn remove(&mut self, slot_bytes: u64) -> bool {
        let idx = (slot_bytes / BLOCK_SIZE as u64) as usize;
        let l1_idx = idx / FREE_LEAF_BITS;
        let bit = idx % FREE_LEAF_BITS;
        let Some(Some(leaf_arc)) = self.l1.get_mut(l1_idx) else {
            return false;
        };
        let mask = 1u64 << (bit % 64);
        if (leaf_arc[bit / 64] & mask) == 0 {
            return false;
        }
        let leaf = Arc::make_mut(leaf_arc);
        leaf[bit / 64] &= !mask;
        if leaf.iter().all(|&w| w == 0) {
            self.l1[l1_idx] = None;
            while self.l1.last().is_some_and(Option::is_none) {
                self.l1.pop();
            }
        }
        true
    }

    /// Returns the 64-bit mask of slots in `(l1_idx, word_idx)` that are NOT
    /// referenced by a checkpoint pinned at `limit_bytes` with `self` as its
    /// free bitmap (i.e., either already free in the checkpoint OR `>= limit_bytes`).
    #[inline]
    fn word_or_ones_above(&self, l1_idx: usize, word_idx: usize, limit_bytes: u64) -> u64 {
        let first_slot_idx = l1_idx * FREE_LEAF_BITS + word_idx * 64;
        let limit_idx = (limit_bytes / BLOCK_SIZE as u64) as usize;
        if first_slot_idx >= limit_idx {
            return u64::MAX;
        }
        let mut free_bits = self
            .l1
            .get(l1_idx)
            .and_then(Option::as_ref)
            .map_or(0, |leaf| leaf[word_idx]);
        let rem = limit_idx - first_slot_idx;
        if rem < 64 {
            free_bits |= !((1u64 << rem) - 1);
        }
        free_bits
    }

    /// Finds any free slot in `self` that is unreferenced by every live
    /// checkpoint in `pins` (either `>= pin.len` or already free in `pin.free`),
    /// using word-parallel bitwise ANDs (#1214).
    fn find_reusable_with_pins(&self, pins: &HashMap<u64, (u64, FreeSlotBitmap)>) -> Option<u64> {
        for (l1_idx, opt) in self.l1.iter().enumerate() {
            let Some(leaf) = opt.as_ref() else {
                continue;
            };
            for (word_idx, &word) in leaf.iter().enumerate() {
                if word == 0 {
                    continue;
                }
                let mut avail = word;
                for (pin_len, pin_free) in pins.values() {
                    avail &= pin_free.word_or_ones_above(l1_idx, word_idx, *pin_len);
                    if avail == 0 {
                        break;
                    }
                }
                if avail != 0 {
                    let bit = avail.trailing_zeros() as usize;
                    let idx = l1_idx * FREE_LEAF_BITS + word_idx * 64 + bit;
                    return Some((idx as u64) * BLOCK_SIZE as u64);
                }
            }
        }
        None
    }

    fn pop_reusable_with_pins(
        &mut self,
        pins: &HashMap<u64, (u64, FreeSlotBitmap)>,
    ) -> Option<u64> {
        let slot = self.find_reusable_with_pins(pins)?;
        let removed = self.remove(slot);
        debug_assert!(removed);
        Some(slot)
    }

    fn truncate_at(&mut self, max_len_bytes: u64) {
        let limit_idx = (max_len_bytes / BLOCK_SIZE as u64) as usize;
        let keep_l1 = limit_idx.div_ceil(FREE_LEAF_BITS);
        if self.l1.len() > keep_l1 {
            self.l1.truncate(keep_l1);
        }
        let rem = limit_idx % FREE_LEAF_BITS;
        if rem != 0 && self.l1.len() == keep_l1
            && let Some(slot_opt) = self.l1.last_mut()
            && let Some(leaf_arc) = slot_opt
        {
            let leaf = Arc::make_mut(leaf_arc);
            let word_idx = rem / 64;
            let bit_idx = rem % 64;
            if bit_idx != 0 {
                leaf[word_idx] &= (1u64 << bit_idx) - 1;
                for w in &mut leaf[word_idx + 1..] {
                    *w = 0;
                }
            } else {
                for w in &mut leaf[word_idx..] {
                    *w = 0;
                }
            }
            if leaf.iter().all(|&w| w == 0) {
                *slot_opt = None;
            }
        }
        while self.l1.last().is_some_and(Option::is_none) {
            self.l1.pop();
        }
    }

    fn clear(&mut self) {
        self.l1.clear();
    }

    #[cfg(test)]
    fn contains(&self, slot_bytes: u64) -> bool {
        let idx = (slot_bytes / BLOCK_SIZE as u64) as usize;
        let l1_idx = idx / FREE_LEAF_BITS;
        let bit = idx % FREE_LEAF_BITS;
        self.l1
            .get(l1_idx)
            .and_then(Option::as_ref)
            .is_some_and(|leaf| (leaf[bit / 64] & (1u64 << (bit % 64))) != 0)
    }

    #[cfg(test)]
    fn count(&self) -> usize {
        self.l1
            .iter()
            .flatten()
            .map(|leaf| leaf.iter().map(|w| w.count_ones() as usize).sum::<usize>())
            .sum()
    }
}

/// One generation of unlinked host backing storage, shared via [`Arc`] between
/// a [`VirtualDisk`] and all [`DiskCheckpoint`]s taken against that generation.
#[derive(Debug)]
struct BackingFile {
    owner_id: u64,
    file: File,
    pins: Mutex<HashMap<u64, (u64, FreeSlotBitmap)>>,
    next_pin_id: AtomicU64,
    pin_count: AtomicUsize,
    max_pin: AtomicU64,
}

#[derive(Debug)]
struct PinGuard {
    backing: Arc<BackingFile>,
    id: u64,
}

impl Drop for PinGuard {
    fn drop(&mut self) {
        self.backing.release_pin(self.id);
    }
}

impl BackingFile {
    fn create(owner_id: u64, explicit_dir: Option<&Path>) -> Result<Arc<Self>> {
        let file = create_unlinked_backing_file(explicit_dir)?;
        Ok(Arc::new(Self {
            owner_id,
            file,
            pins: Mutex::new(HashMap::new()),
            next_pin_id: AtomicU64::new(1),
            pin_count: AtomicUsize::new(0),
            max_pin: AtomicU64::new(0),
        }))
    }

    fn add_pin(self: &Arc<Self>, len: u64, free_bitmap: FreeSlotBitmap) -> Arc<PinGuard> {
        let id = self.next_pin_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut pins) = self.pins.lock() {
            pins.insert(id, (len, free_bitmap));
            let max = pins.values().map(|(l, _)| *l).max().unwrap_or(0);
            self.max_pin.store(max, Ordering::Release);
            self.pin_count.store(pins.len(), Ordering::Release);
        }
        Arc::new(PinGuard {
            backing: Arc::clone(self),
            id,
        })
    }

    fn release_pin(&self, id: u64) {
        if let Ok(mut pins) = self.pins.lock() {
            pins.remove(&id);
            let max = pins.values().map(|(l, _)| *l).max().unwrap_or(0);
            self.max_pin.store(max, Ordering::Release);
            self.pin_count.store(pins.len(), Ordering::Release);
        }
    }

    #[inline]
    fn max_live_pin(&self) -> u64 {
        self.max_pin.load(Ordering::Acquire)
    }

    #[inline]
    fn has_live_pins(&self) -> bool {
        self.pin_count.load(Ordering::Acquire) > 0
    }
}

/// O(1)-bytes copy-on-write checkpoint of a [`VirtualDisk`].
///
/// Shares unmodified 4 MiB L2 block-table leaves, CoW free-slot bitmap leaves,
/// and its backing-file generation via [`Arc`], holding a pin on `log_len` so
/// slots needed by this checkpoint are never overwritten or truncated while it
/// stays alive.
#[derive(Clone, Debug)]
pub struct DiskCheckpoint {
    capacity_bytes: u64,
    base: Option<Arc<BaseDisk>>,
    backing: Arc<BackingFile>,
    committed: BlockMap,
    dirty: Arc<BTreeMap<u64, DirtyBlock>>,
    dirty_sector_count: u64,
    log_len: u64,
    free_bitmap: FreeSlotBitmap,
    _pin: Arc<PinGuard>,
    stats: DiskStats,
    faults: DiskFaultConfig,
    rng_state: u64,
}

/// Fully staged, verified snapshot restore ready to be installed atomically
/// into a [`VirtualDisk`] without any further fallible I/O.
#[derive(Debug)]
pub struct StagedDiskRestore {
    capacity_bytes: u64,
    base: Option<Arc<BaseDisk>>,
    backing: Arc<BackingFile>,
    committed: BlockMap,
    dirty: Arc<BTreeMap<u64, DirtyBlock>>,
    dirty_sector_count: u64,
    log_len: u64,
    stats: DiskStats,
    faults: DiskFaultConfig,
    rng_state: u64,
}

/// File-backed, sparse, deterministic virtual block device with volatile
/// write-cache power-loss semantics, optional read-only base image,
/// deterministic fault injection, and copy-on-write checkpoints.
#[derive(Debug)]
pub struct VirtualDisk {
    owner_id: u64,
    capacity_bytes: u64,
    spill_dir: Option<PathBuf>,
    base: Option<Arc<BaseDisk>>,
    backing: Arc<BackingFile>,
    log_len: u64,
    /// Persistent `Arc`-CoW bitmap of all unreferenced slots `< log_len`.
    /// Only slots `>= backing.max_live_pin()` are popped for reuse.
    free_bitmap: FreeSlotBitmap,
    /// Durable storage (4 KiB sparse CoW blocks), survives `on_power_loss()`.
    committed: BlockMap,
    /// Volatile write cache (stored in `backing`), dropped/partially flushed on
    /// `on_power_loss()`. Shared via `Arc` across checkpoints so identical
    /// checkpoints copy O(1) bytes.
    dirty: Arc<BTreeMap<u64, DirtyBlock>>,
    dirty_sector_count: u64,
    stats: DiskStats,
    faults: DiskFaultConfig,
    rng_state: u64,
}

fn splitmix64_next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[inline]
fn is_all_zero(buf: &[u8]) -> bool {
    let (chunks, suffix) = buf.as_chunks::<8>();
    chunks.iter().all(|c| u64::from_ne_bytes(*c) == 0) && suffix.iter().all(|&b| b == 0)
}

/// Resolves a real-disk directory for unlinked virtual disk spill files.
///
/// Prefers `explicit`, then `REWIND_DISK_DIR`, then `$REWIND_HOME/tmp/disks`,
/// then `$XDG_DATA_HOME/rewind/tmp/disks` / `$HOME/.local/share/rewind/tmp/disks`
/// (avoiding Linux RAM-backed `/tmp` `tmpfs` whenever possible), falling back
/// to `std::env::temp_dir()/rewind-disks`.
fn resolve_spill_dir(explicit: Option<&Path>) -> PathBuf {
    if let Some(dir) = explicit {
        return dir.to_path_buf();
    }
    if let Some(dir) = std::env::var_os("REWIND_DISK_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(home) = std::env::var_os("REWIND_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join("tmp").join("disks");
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("rewind").join("tmp").join("disks");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("rewind")
            .join("tmp")
            .join("disks");
    }
    std::env::temp_dir().join("rewind-disks")
}

/// Creates and immediately unlinks a fresh sparse backing file so the OS
/// kernel reclaims 100% of host disk space on close or `SIGKILL`.
fn create_unlinked_backing_file(explicit_dir: Option<&Path>) -> Result<File> {
    let dir = resolve_spill_dir(explicit_dir);
    fs::create_dir_all(&dir)
        .with_context(|| format!("creating virtual disk spill dir {}", dir.display()))?;
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = NEXT_DISK_FILE_ID.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("rewind-disk-{pid}-{seq}.bin"));
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => {
                if let Err(e) = fs::remove_file(&path) {
                    drop(file);
                    return Err(e).with_context(|| {
                        format!("unlinking virtual disk backing file {}", path.display())
                    });
                }
                return Ok(file);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("creating virtual disk backing file {}", path.display())
                });
            }
        }
    }
    bail!(
        "exhausted retries creating unique virtual disk backing file in {}",
        dir.display()
    )
}

const DISK_XFER_MAGIC: &[u8; 8] = b"rwdxfer\0";
const DISK_XFER_VERSION: u32 = 3;
/// Hard upper bound on serialized scalar `DiskTransferHeader` size (1 MiB) so a
/// corrupted length prefix cannot trigger unbounded allocation (#1138). Block
/// mapping tables are streamed in fixed-size records after the header (#1158).
const MAX_XFER_HEADER_BYTES: usize = 1024 * 1024;
/// Fixed-width streaming record sizes for committed `(blk: u64, raw_entry: u64)`
/// and dirty `(blk: u64, mask: u8, has_slot: u8, slot: u64)` mapping entries.
const XFER_COMMITTED_RECORD_BYTES: u64 = 16;
const XFER_DIRTY_RECORD_BYTES: u64 = 18;
const XFER_STREAM_CHUNK_RECORDS: usize = 4096;

#[derive(Serialize, Deserialize)]
enum TransferredBase {
    None,
    /// Private `0o600` sibling filename (inside the same directory as the
    /// transfer file) cloned via O(1) CoW directly from the sender's already-
    /// sealed `BaseDisk.file`, authenticated by `(dev, ino, len, mtime, ctime)`
    /// inside the BLAKE3-signed header (and content-hashed when the transfer
    /// directory is not exclusively private to the current user, #1132, #1139, #1167).
    ClonedFile {
        file_name: String,
        len: u64,
        dev: u64,
        ino: u64,
        mtime: i64,
        mtime_nsec: i64,
        ctime: i64,
        ctime_nsec: i64,
    },
    /// Sealed base bytes streamed inline after the transfer header (also used
    /// for 0-byte bases so zero length is unambiguous, #1073).
    Embedded { len: u64 },
}

#[derive(Serialize, Deserialize)]
struct DiskTransferHeader {
    capacity_bytes: u64,
    base_image: Option<PathBuf>,
    base_image_hash: Option<[u8; 32]>,
    transferred_base: TransferredBase,
    committed_count: u64,
    dirty_count: u64,
    dirty_sector_count: u64,
    log_len: u64,
    stats: DiskStats,
    faults: DiskFaultConfig,
    rng_state: u64,
}

impl VirtualDisk {
    /// Creates an empty (all-zero) file-backed virtual disk of `size_mib` MiB.
    pub fn new(size_mib: u64) -> VirtualDisk {
        Self::open(DiskOptions {
            capacity_bytes: size_mib.max(1).saturating_mul(1024 * 1024),
            base_image: None,
            expected_base_hash: None,
            spill_dir: None,
        })
        .expect("creating virtual disk backing file")
    }

    /// Creates a file-backed virtual disk with explicit capacity, optional
    /// read-only base image, and optional spill directory.
    pub fn open(opts: DiskOptions) -> Result<VirtualDisk> {
        Self::open_with_seal_policy(opts, BaseSealPolicy::CowOrCopy)
    }

    fn open_with_seal_policy(opts: DiskOptions, policy: BaseSealPolicy) -> Result<VirtualDisk> {
        let base = match &opts.base_image {
            Some(path) => Some(BaseDisk::open_inner(
                path,
                opts.expected_base_hash,
                opts.spill_dir.as_deref(),
                policy,
            )?),
            None => None,
        };
        let base_rounded = base
            .as_ref()
            .map_or(0, |b| b.len.div_ceil(BLOCK_SIZE as u64) * BLOCK_SIZE as u64);
        let req_rounded = opts
            .capacity_bytes
            .div_ceil(BLOCK_SIZE as u64)
            .saturating_mul(BLOCK_SIZE as u64);
        let capacity_bytes = req_rounded.max(base_rounded).max(1024 * 1024);
        let owner_id = NEXT_DISK_OWNER_ID.fetch_add(1, Ordering::Relaxed);
        let backing = BackingFile::create(owner_id, opts.spill_dir.as_deref())?;
        Ok(VirtualDisk {
            owner_id,
            capacity_bytes,
            spill_dir: opts.spill_dir,
            base,
            backing,
            log_len: 0,
            free_bitmap: FreeSlotBitmap::default(),
            committed: BlockMap::default(),
            dirty: Arc::new(BTreeMap::new()),
            dirty_sector_count: 0,
            stats: DiskStats {
                capacity_bytes,
                ..DiskStats::default()
            },
            faults: DiskFaultConfig::default(),
            rng_state: 0,
        })
    }

    /// Convenience constructor from node/VM config fields (`disk_mib`,
    /// `disk_image`, `disk_image_hash`, `disk_dir`). Returns `Ok(None)` when
    /// neither `disk_mib` nor `disk_image` is configured.
    pub fn from_config(
        disk_mib: Option<u64>,
        disk_image: Option<&Path>,
        disk_image_hash: Option<[u8; 32]>,
        disk_dir: Option<&Path>,
    ) -> Result<Option<VirtualDisk>> {
        if disk_mib.is_none() && disk_image.is_none() {
            return Ok(None);
        }
        let capacity_bytes = disk_mib.map_or(0, |m| m.max(1).saturating_mul(1024 * 1024));
        Ok(Some(Self::open(DiskOptions {
            capacity_bytes,
            base_image: disk_image.map(Path::to_path_buf),
            expected_base_hash: disk_image_hash,
            spill_dir: disk_dir.map(Path::to_path_buf),
        })?))
    }

    /// Configures deterministic disk latency, I/O error, partial-flush, and
    /// torn-write fault injection. Re-seeds the disk PRNG from `faults.seed`.
    pub fn set_faults(&mut self, faults: DiskFaultConfig) {
        self.faults = faults;
        self.rng_state = faults.seed;
    }

    /// Active disk fault configuration.
    pub fn faults(&self) -> DiskFaultConfig {
        self.faults
    }

    /// Samples deterministic virtual-time delay (ns) for a disk operation with
    /// base latency `base_us` plus configured uniform `[0, jitter_us]`.
    pub fn sample_io_delay_ns(&mut self, base_us: u64) -> u64 {
        let jitter = if self.faults.jitter_us > 0 {
            splitmix64_next(&mut self.rng_state) % (self.faults.jitter_us + 1)
        } else {
            0
        };
        let ns = base_us.saturating_add(jitter).saturating_mul(1_000);
        self.stats.total_delay_ns = self.stats.total_delay_ns.saturating_add(ns);
        ns
    }

    /// Returns `true` if the current I/O operation should deterministically
    /// fail with `BLK_STATUS_IOERR` (`EIO`).
    pub fn should_fail_io(&mut self) -> bool {
        let ppm = self.faults.io_error_ppm;
        if ppm == 0 {
            return false;
        }
        let roll = (splitmix64_next(&mut self.rng_state) % 1_000_000) as u32;
        if roll < ppm.min(1_000_000) {
            self.stats.io_errors_injected += 1;
            true
        } else {
            false
        }
    }

    /// Total capacity in bytes.
    pub fn capacity_bytes(&self) -> u64 {
        self.capacity_bytes
    }

    /// Total capacity in 512-byte sectors.
    pub fn sectors(&self) -> u64 {
        self.capacity_bytes / SECTOR_SIZE as u64
    }

    /// Current physical length (bytes) of the unlinked host backing file.
    pub fn backing_file_bytes(&self) -> u64 {
        self.log_len
    }

    /// Current I/O and durability statistics.
    pub fn stats(&self) -> DiskStats {
        let mut s = self.stats;
        s.committed_blocks = self.committed.len();
        s.dirty_sectors = self.dirty_sector_count;
        s.backing_file_bytes = self.log_len;
        s
    }

    /// BLAKE3 content hash of the attached read-only base image, if any.
    pub fn base_image_hash(&self) -> Option<[u8; 32]> {
        self.base.as_ref().map(|b| b.hash)
    }

    fn has_reusable_slot(&self) -> bool {
        if self.free_bitmap.l1.is_empty() {
            return false;
        }
        let pinned = self.backing.max_live_pin();
        if self.free_bitmap.has_reusable(pinned) {
            return true;
        }
        if !self.backing.has_live_pins() {
            return false;
        }
        self.backing
            .pins
            .lock()
            .ok()
            .is_some_and(|pins| self.free_bitmap.find_reusable_with_pins(&pins).is_some())
    }

    /// Shrinks `self.log_len` and physically truncates the backing file over
    /// any contiguous free tail above `max_live_pin()` so rolling checkpoints
    /// never pin already-free tail space (#1214).
    fn reclaim_free_tail(&mut self) {
        let min_len = self.backing.max_live_pin();
        let orig_len = self.log_len;
        while self.log_len > min_len {
            let last_slot = self.log_len - BLOCK_SIZE as u64;
            if self.free_bitmap.remove(last_slot) {
                self.log_len = last_slot;
            } else {
                break;
            }
        }
        if self.log_len < orig_len {
            let _ = self.backing.file.set_len(self.log_len);
        }
    }

    #[inline]
    fn alloc_slot(&mut self) -> u64 {
        let pinned = self.backing.max_live_pin();
        if let Some(slot) = self.free_bitmap.pop_ge(pinned) {
            debug_assert!(slot >= pinned);
            return slot;
        }
        // Also reuse slots `< pinned` that were ALREADY free in every live
        // checkpoint so rolling checkpoints never grow host disk (#1214).
        if !self.free_bitmap.l1.is_empty()
            && self.backing.has_live_pins()
            && let Ok(pins) = self.backing.pins.lock()
            && let Some(slot) = self.free_bitmap.pop_reusable_with_pins(&pins)
        {
            return slot;
        }
        let slot = self.log_len;
        self.log_len += BLOCK_SIZE as u64;
        slot
    }

    fn release_unused_slot(&mut self, slot: u64) {
        let pinned = self.backing.max_live_pin();
        if slot + BLOCK_SIZE as u64 == self.log_len && slot >= pinned {
            self.log_len = slot;
        } else {
            self.recycle_slot(slot);
        }
    }

    /// Truncates the unlinked backing file back to `self.log_len` (respecting
    /// any live checkpoint pin) so rolled-back writes do not leave unreferenced
    /// spill bytes past `self.log_len`.
    fn truncate_backing_tail(&self) {
        let target = self.log_len.max(self.backing.max_live_pin());
        let _ = self.backing.file.set_len(target);
    }

    #[inline]
    fn recycle_slot(&mut self, slot: u64) {
        self.free_bitmap.insert(slot);
    }

    fn read_backing_block(&self, slot: u64, out: &mut [u8; BLOCK_SIZE]) -> Result<()> {
        self.backing
            .file
            .read_exact_at(out, slot)
            .with_context(|| format!("reading virtual disk backing block at offset {slot}"))
    }

    fn write_backing_block(&self, slot: u64, data: &[u8; BLOCK_SIZE]) -> Result<()> {
        self.backing
            .file
            .write_all_at(data, slot)
            .with_context(|| format!("writing virtual disk backing block at offset {slot}"))
    }

    /// Allocates a fresh unused slot and writes `data` into it. If the host
    /// write fails (including a short write on `EFBIG`/`ENOSPC`), the unused
    /// slot is released back to the allocator, any unpinned tail past `log_len`
    /// is truncated, and no live mapping is touched.
    fn write_new_slot(&mut self, data: &[u8; BLOCK_SIZE]) -> Result<u64> {
        let slot = self.alloc_slot();
        if let Err(e) = self.write_backing_block(slot, data) {
            self.release_unused_slot(slot);
            self.truncate_backing_tail();
            return Err(e);
        }
        Ok(slot)
    }

    fn read_committed_block(&self, blk_idx: u64, out: &mut [u8; BLOCK_SIZE]) -> Result<()> {
        self.read_committed_sectors(blk_idx, 0, SECTORS_PER_BLOCK as usize, out)
    }

    /// Reads ONLY the requested `[sub .. sub + take]` committed sectors within
    /// `blk_idx`, never reading unrelated sectors of `base_image` or backing.
    fn read_committed_sectors(
        &self,
        blk_idx: u64,
        sub: usize,
        take: usize,
        out: &mut [u8],
    ) -> Result<()> {
        debug_assert_eq!(out.len(), take * SECTOR_SIZE);
        let sub_off = (sub * SECTOR_SIZE) as u64;
        match self.committed.get(blk_idx) {
            BlockEntry::Slot(slot) => self
                .backing
                .file
                .read_exact_at(out, slot + sub_off)
                .with_context(|| format!("reading committed backing sectors at offset {slot}")),
            BlockEntry::ExplicitZero => {
                out.fill(0);
                Ok(())
            }
            BlockEntry::Unmapped => match &self.base {
                Some(base) => {
                    let byte_off = blk_idx.saturating_mul(BLOCK_SIZE as u64) + sub_off;
                    base.read_range(byte_off, out)
                }
                None => {
                    out.fill(0);
                    Ok(())
                }
            },
        }
    }

    /// Reads `take` sectors starting at sub-sector `sub` within `blk_idx`
    /// directly into `out`, reading ONLY the exact requested clean/dirty sector
    /// ranges and never touching unrelated sectors of `base_image` or backing.
    fn read_effective_sectors(
        &self,
        blk_idx: u64,
        sub: usize,
        take: usize,
        out: &mut [u8],
    ) -> Result<()> {
        debug_assert_eq!(out.len(), take * SECTOR_SIZE);
        let src_off = sub * SECTOR_SIZE;
        let mut req_mask = 0u8;
        for k in 0..take {
            req_mask |= 1u8 << (sub + k);
        }
        match self.dirty.get(&blk_idx) {
            Some(&DirtyBlock::Full { slot }) => self
                .backing
                .file
                .read_exact_at(out, slot + src_off as u64)
                .with_context(|| format!("reading dirty backing sectors at offset {slot}")),
            Some(&DirtyBlock::FullZero) => {
                out.fill(0);
                Ok(())
            }
            Some(&DirtyBlock::Partial { slot, mask }) if (mask & req_mask) == req_mask => self
                .backing
                .file
                .read_exact_at(out, slot + src_off as u64)
                .with_context(|| format!("reading partial dirty sectors at offset {slot}")),
            Some(&DirtyBlock::Partial { slot, mask }) if (mask & req_mask) != 0 => {
                let mut k = 0usize;
                while k < take {
                    let is_dirty = (mask & (1u8 << (sub + k))) != 0;
                    let mut run = 1usize;
                    while k + run < take && ((mask & (1u8 << (sub + k + run))) != 0) == is_dirty {
                        run += 1;
                    }
                    let lane_start = sub + k;
                    let dst_off = k * SECTOR_SIZE;
                    let byte_len = run * SECTOR_SIZE;
                    if is_dirty {
                        self.backing
                            .file
                            .read_exact_at(
                                &mut out[dst_off..dst_off + byte_len],
                                slot + (lane_start * SECTOR_SIZE) as u64,
                            )
                            .with_context(|| {
                                format!("reading partial dirty sectors at offset {slot}")
                            })?;
                    } else {
                        self.read_committed_sectors(
                            blk_idx,
                            lane_start,
                            run,
                            &mut out[dst_off..dst_off + byte_len],
                        )?;
                    }
                    k += run;
                }
                Ok(())
            }
            Some(&DirtyBlock::Partial { .. }) | None => {
                self.read_committed_sectors(blk_idx, sub, take, out)
            }
        }
    }

    /// Reads `out.len()` bytes starting at 512-byte `sector`. `out.len()` must
    /// be a non-zero multiple of 512 and stay within disk bounds.
    pub fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> bool {
        if out.is_empty() || !out.len().is_multiple_of(SECTOR_SIZE) {
            return false;
        }
        let count = (out.len() / SECTOR_SIZE) as u64;
        let Some(end_sector) = sector.checked_add(count) else {
            return false;
        };
        if end_sector > self.sectors() {
            return false;
        }

        let res = if sector.is_multiple_of(SECTORS_PER_BLOCK)
            && out.len().is_multiple_of(BLOCK_SIZE)
        {
            self.read_aligned_blocks(sector / SECTORS_PER_BLOCK, out)
        } else {
            self.read_unaligned_sectors(sector, out)
        };
        if res.is_err() {
            return false;
        }
        self.stats.reads += 1;
        self.stats.bytes_read += out.len() as u64;
        true
    }

    fn read_aligned_blocks(&self, start_blk: u64, out: &mut [u8]) -> Result<()> {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Src {
            Zero,
            Backing(u64),
            Base(u64),
            Partial,
        }

        let num_blocks = out.len() / BLOCK_SIZE;
        let mut i = 0usize;
        while i < num_blocks {
            let blk = start_blk + i as u64;
            let classify = |b: u64| -> Src {
                if let Some(db) = self.dirty.get(&b) {
                    match *db {
                        DirtyBlock::Full { slot } => Src::Backing(slot),
                        DirtyBlock::FullZero => Src::Zero,
                        DirtyBlock::Partial { .. } => Src::Partial,
                    }
                } else {
                    match self.committed.get(b) {
                        BlockEntry::Slot(slot) => Src::Backing(slot),
                        BlockEntry::ExplicitZero => Src::Zero,
                        BlockEntry::Unmapped => {
                            if self.base.is_some() {
                                Src::Base(b * BLOCK_SIZE as u64)
                            } else {
                                Src::Zero
                            }
                        }
                    }
                }
            };

            let src = classify(blk);
            match src {
                Src::Partial => {
                    let mut tmp = [0u8; BLOCK_SIZE];
                    self.read_effective_sectors(blk, 0, SECTORS_PER_BLOCK as usize, &mut tmp)?;
                    out[i * BLOCK_SIZE..(i + 1) * BLOCK_SIZE].copy_from_slice(&tmp);
                    i += 1;
                }
                Src::Zero => {
                    let mut run = 1usize;
                    while i + run < num_blocks && classify(start_blk + (i + run) as u64) == Src::Zero
                    {
                        run += 1;
                    }
                    out[i * BLOCK_SIZE..(i + run) * BLOCK_SIZE].fill(0);
                    i += run;
                }
                Src::Backing(start_slot) => {
                    let mut run = 1usize;
                    while i + run < num_blocks {
                        if classify(start_blk + (i + run) as u64)
                            == Src::Backing(start_slot + (run as u64) * BLOCK_SIZE as u64)
                        {
                            run += 1;
                        } else {
                            break;
                        }
                    }
                    self.backing
                        .file
                        .read_exact_at(
                            &mut out[i * BLOCK_SIZE..(i + run) * BLOCK_SIZE],
                            start_slot,
                        )
                        .with_context(|| {
                            format!("coalesced backing read at offset {start_slot}")
                        })?;
                    i += run;
                }
                Src::Base(start_off) => {
                    let mut run = 1usize;
                    while i + run < num_blocks {
                        if classify(start_blk + (i + run) as u64)
                            == Src::Base(start_off + (run as u64) * BLOCK_SIZE as u64)
                        {
                            run += 1;
                        } else {
                            break;
                        }
                    }
                    if let Some(base) = &self.base {
                        base.read_range(
                            start_off,
                            &mut out[i * BLOCK_SIZE..(i + run) * BLOCK_SIZE],
                        )?;
                    } else {
                        out[i * BLOCK_SIZE..(i + run) * BLOCK_SIZE].fill(0);
                    }
                    i += run;
                }
            }
        }
        Ok(())
    }

    fn read_unaligned_sectors(&self, sector: u64, out: &mut [u8]) -> Result<()> {
        let total_sectors = (out.len() / SECTOR_SIZE) as u64;
        let mut done = 0u64;
        while done < total_sectors {
            let cur = sector + done;
            let blk = cur / SECTORS_PER_BLOCK;
            let sub = (cur % SECTORS_PER_BLOCK) as usize;
            let take = ((SECTORS_PER_BLOCK as usize) - sub).min((total_sectors - done) as usize);
            let dst_off = (done as usize) * SECTOR_SIZE;
            let byte_len = take * SECTOR_SIZE;
            self.read_effective_sectors(blk, sub, take, &mut out[dst_off..dst_off + byte_len])?;
            done += take as u64;
        }
        Ok(())
    }

    /// Writes `data` starting at 512-byte `sector`.
    /// - When `fua` is `false`, writes go only into the volatile `dirty` cache.
    /// - When `fua` is `true` (`REQ_FUA`), writes commit directly to `committed`
    ///   (and clear any superseded volatile copy of those sectors).
    pub fn write_sectors(&mut self, sector: u64, data: &[u8], fua: bool) -> bool {
        if data.is_empty() || !data.len().is_multiple_of(SECTOR_SIZE) {
            return false;
        }
        let count = (data.len() / SECTOR_SIZE) as u64;
        let Some(end_sector) = sector.checked_add(count) else {
            return false;
        };
        if end_sector > self.sectors() {
            return false;
        }

        let res = if sector.is_multiple_of(SECTORS_PER_BLOCK)
            && data.len().is_multiple_of(BLOCK_SIZE)
        {
            self.write_aligned_blocks(sector / SECTORS_PER_BLOCK, data, fua)
        } else {
            self.write_unaligned_sectors(sector, data, fua)
        };
        if res.is_err() {
            return false;
        }
        self.stats.writes += 1;
        if fua {
            self.stats.fua_writes += 1;
        }
        self.stats.bytes_written += data.len() as u64;
        true
    }

    fn set_dirty_entry(&mut self, blk_idx: u64, new_entry: DirtyBlock) {
        if let Some(old) = Arc::make_mut(&mut self.dirty).insert(blk_idx, new_entry) {
            self.dirty_sector_count -= old.sector_count();
            if let Some(old_slot) = old.slot()
                && new_entry.slot() != Some(old_slot)
            {
                self.recycle_slot(old_slot);
            }
        }
        self.dirty_sector_count += new_entry.sector_count();
    }

    fn remove_dirty_entry(&mut self, blk_idx: u64) {
        if let Some(old) = Arc::make_mut(&mut self.dirty).remove(&blk_idx) {
            self.dirty_sector_count -= old.sector_count();
            if let Some(old_slot) = old.slot() {
                self.recycle_slot(old_slot);
            }
        }
    }

    fn write_aligned_blocks(&mut self, start_blk: u64, data: &[u8], fua: bool) -> Result<()> {
        let num_blocks = data.len() / BLOCK_SIZE;

        // Fast contiguous append path when no recycled slots are pending:
        // stage every contiguous non-zero run past `self.log_len` in coalesced
        // `pwrite` syscalls, and only advance `self.log_len` + publish mappings
        // once all runs succeed.
        if !self.has_reusable_slot() {
            let mut staged: Vec<(u64, Option<u64>)> = Vec::with_capacity(num_blocks);
            let mut next_log_len = self.log_len;
            let mut i = 0usize;
            while i < num_blocks {
                let slice = &data[i * BLOCK_SIZE..(i + 1) * BLOCK_SIZE];
                let blk = start_blk + i as u64;
                if is_all_zero(slice) {
                    staged.push((blk, None));
                    i += 1;
                    continue;
                }
                let mut run = 1usize;
                while i + run < num_blocks
                    && !is_all_zero(&data[(i + run) * BLOCK_SIZE..(i + run + 1) * BLOCK_SIZE])
                {
                    run += 1;
                }
                let run_off = next_log_len;
                let run_bytes = run * BLOCK_SIZE;
                if let Err(e) = self
                    .backing
                    .file
                    .write_all_at(&data[i * BLOCK_SIZE..i * BLOCK_SIZE + run_bytes], run_off)
                    .with_context(|| {
                        format!("coalesced backing write of {run_bytes}B at offset {run_off}")
                    })
                {
                    self.truncate_backing_tail();
                    return Err(e);
                }
                next_log_len += run_bytes as u64;
                for k in 0..run {
                    let b = start_blk + (i + k) as u64;
                    let slot = run_off + (k as u64) * BLOCK_SIZE as u64;
                    staged.push((b, Some(slot)));
                }
                i += run;
            }
            self.log_len = next_log_len;
            for (blk, slot_opt) in staged {
                match (fua, slot_opt) {
                    (true, None) => {
                        let entry = if self.base.is_some() {
                            BlockEntry::ExplicitZero
                        } else {
                            BlockEntry::Unmapped
                        };
                        if let BlockEntry::Slot(old) = self.committed.set(blk, entry) {
                            self.recycle_slot(old);
                        }
                        self.remove_dirty_entry(blk);
                    }
                    (true, Some(slot)) => {
                        if let BlockEntry::Slot(old) =
                            self.committed.set(blk, BlockEntry::Slot(slot))
                        {
                            self.recycle_slot(old);
                        }
                        self.remove_dirty_entry(blk);
                    }
                    (false, None) => {
                        self.set_dirty_entry(blk, DirtyBlock::FullZero);
                    }
                    (false, Some(slot)) => {
                        self.set_dirty_entry(blk, DirtyBlock::Full { slot });
                    }
                }
            }
            return Ok(());
        }

        // Steady-state freelist CoW path: stage all fresh slots before updating
        // any committed/dirty mapping so a short or failed host write never
        // tears acknowledged data or leaks reserved slots.
        let mut staged: Vec<(u64, Option<u64>)> = Vec::with_capacity(num_blocks);
        for i in 0..num_blocks {
            let blk = start_blk + i as u64;
            let slice: &[u8; BLOCK_SIZE] = data[i * BLOCK_SIZE..(i + 1) * BLOCK_SIZE]
                .try_into()
                .expect("4 KiB block");
            if is_all_zero(slice) {
                staged.push((blk, None));
            } else {
                match self.write_new_slot(slice) {
                    Ok(slot) => staged.push((blk, Some(slot))),
                    Err(e) => {
                        for (_, s) in staged.into_iter().rev() {
                            if let Some(slot) = s {
                                self.release_unused_slot(slot);
                            }
                        }
                        self.truncate_backing_tail();
                        return Err(e);
                    }
                }
            }
        }
        for (blk, slot_opt) in staged {
            match (fua, slot_opt) {
                (true, None) => {
                    let entry = if self.base.is_some() {
                        BlockEntry::ExplicitZero
                    } else {
                        BlockEntry::Unmapped
                    };
                    if let BlockEntry::Slot(old) = self.committed.set(blk, entry) {
                        self.recycle_slot(old);
                    }
                    self.remove_dirty_entry(blk);
                }
                (true, Some(slot)) => {
                    if let BlockEntry::Slot(old) = self.committed.set(blk, BlockEntry::Slot(slot)) {
                        self.recycle_slot(old);
                    }
                    self.remove_dirty_entry(blk);
                }
                (false, None) => {
                    self.set_dirty_entry(blk, DirtyBlock::FullZero);
                }
                (false, Some(slot)) => {
                    self.set_dirty_entry(blk, DirtyBlock::Full { slot });
                }
            }
        }
        Ok(())
    }

    fn write_unaligned_sectors(&mut self, sector: u64, data: &[u8], fua: bool) -> Result<()> {
        let total_sectors = (data.len() / SECTOR_SIZE) as u64;

        enum StagedDirtyOp {
            Keep,
            Remove,
            Set(DirtyBlock),
        }
        struct StagedUnaligned {
            blk: u64,
            committed: Option<BlockEntry>,
            dirty: StagedDirtyOp,
            allocated: Vec<u64>,
        }

        let mut staged: Vec<StagedUnaligned> = Vec::new();
        let rollback = |disk: &mut Self, items: Vec<StagedUnaligned>| {
            for item in items.into_iter().rev() {
                for slot in item.allocated.into_iter().rev() {
                    disk.release_unused_slot(slot);
                }
            }
            disk.truncate_backing_tail();
        };

        let mut done = 0u64;
        while done < total_sectors {
            let cur = sector + done;
            let blk = cur / SECTORS_PER_BLOCK;
            let sub = (cur % SECTORS_PER_BLOCK) as usize;
            let take = ((SECTORS_PER_BLOCK as usize) - sub).min((total_sectors - done) as usize);
            let src_off = (done as usize) * SECTOR_SIZE;
            let byte_len = take * SECTOR_SIZE;
            let chunk = &data[src_off..src_off + byte_len];

            let mut write_mask = 0u8;
            for k in 0..take {
                write_mask |= 1u8 << (sub + k);
            }

            let mut allocated = Vec::new();
            let step_res: Result<(Option<BlockEntry>, StagedDirtyOp)> = (|| {
                if fua {
                    // Stage durable replacement first, plus any materialized dirty
                    // zero-mask slot, BEFORE publishing either mapping.
                    let mut cblk = [0u8; BLOCK_SIZE];
                    if !(sub == 0 && take == SECTORS_PER_BLOCK as usize) {
                        self.read_committed_block(blk, &mut cblk)?;
                    }
                    cblk[sub * SECTOR_SIZE..sub * SECTOR_SIZE + byte_len].copy_from_slice(chunk);
                    let committed_entry = if is_all_zero(&cblk) {
                        if self.base.is_some() {
                            BlockEntry::ExplicitZero
                        } else {
                            BlockEntry::Unmapped
                        }
                    } else {
                        let slot = self.write_new_slot(&cblk)?;
                        allocated.push(slot);
                        BlockEntry::Slot(slot)
                    };

                    let dirty_op = if let Some(&existing_dirty) = self.dirty.get(&blk) {
                        let old_mask = match existing_dirty {
                            DirtyBlock::Full { .. } | DirtyBlock::FullZero => 0xFF,
                            DirtyBlock::Partial { mask, .. } => mask,
                        };
                        let remaining_mask = old_mask & !write_mask;
                        if remaining_mask == 0 {
                            StagedDirtyOp::Remove
                        } else {
                            match existing_dirty {
                                DirtyBlock::Full { slot } | DirtyBlock::Partial { slot, .. } => {
                                    StagedDirtyOp::Set(DirtyBlock::Partial {
                                        slot,
                                        mask: remaining_mask,
                                    })
                                }
                                DirtyBlock::FullZero => {
                                    let new_slot = self.write_new_slot(&[0u8; BLOCK_SIZE])?;
                                    allocated.push(new_slot);
                                    StagedDirtyOp::Set(DirtyBlock::Partial {
                                        slot: new_slot,
                                        mask: remaining_mask,
                                    })
                                }
                            }
                        }
                    } else {
                        StagedDirtyOp::Keep
                    };

                    Ok((Some(committed_entry), dirty_op))
                } else {
                    // Normal buffered write: always stage into a fresh CoW slot
                    // (or FullZero) so a short/failed write never tears an
                    // existing acknowledged dirty block.
                    if sub == 0 && take == SECTORS_PER_BLOCK as usize {
                        if is_all_zero(chunk) {
                            return Ok((None, StagedDirtyOp::Set(DirtyBlock::FullZero)));
                        }
                        let block: &[u8; BLOCK_SIZE] = chunk.try_into().expect("4 KiB block");
                        let new_slot = self.write_new_slot(block)?;
                        allocated.push(new_slot);
                        return Ok((None, StagedDirtyOp::Set(DirtyBlock::Full { slot: new_slot })));
                    }

                    let existing = self.dirty.get(&blk).copied();
                    let mut buf = [0u8; BLOCK_SIZE];
                    let new_mask = match existing {
                        Some(DirtyBlock::Full { slot }) => {
                            self.read_backing_block(slot, &mut buf)?;
                            0xFF
                        }
                        Some(DirtyBlock::FullZero) => 0xFF,
                        Some(DirtyBlock::Partial { slot, mask }) => {
                            self.read_backing_block(slot, &mut buf)?;
                            mask | write_mask
                        }
                        None => write_mask,
                    };
                    buf[sub * SECTOR_SIZE..sub * SECTOR_SIZE + byte_len].copy_from_slice(chunk);

                    let dirty_entry = if new_mask == 0xFF && is_all_zero(&buf) {
                        DirtyBlock::FullZero
                    } else {
                        let new_slot = self.write_new_slot(&buf)?;
                        allocated.push(new_slot);
                        if new_mask == 0xFF {
                            DirtyBlock::Full { slot: new_slot }
                        } else {
                            DirtyBlock::Partial {
                                slot: new_slot,
                                mask: new_mask,
                            }
                        }
                    };
                    Ok((None, StagedDirtyOp::Set(dirty_entry)))
                }
            })();

            match step_res {
                Ok((committed, dirty)) => {
                    staged.push(StagedUnaligned {
                        blk,
                        committed,
                        dirty,
                        allocated,
                    });
                }
                Err(e) => {
                    for slot in allocated.into_iter().rev() {
                        self.release_unused_slot(slot);
                    }
                    rollback(self, staged);
                    return Err(e);
                }
            }

            done += take as u64;
        }

        // All I/O succeeded; publish every staged committed/dirty update atomically.
        for item in staged {
            if let Some(entry) = item.committed
                && let BlockEntry::Slot(old) = self.committed.set(item.blk, entry)
            {
                self.recycle_slot(old);
            }
            match item.dirty {
                StagedDirtyOp::Keep => {}
                StagedDirtyOp::Remove => self.remove_dirty_entry(item.blk),
                StagedDirtyOp::Set(entry) => self.set_dirty_entry(item.blk, entry),
            }
        }
        Ok(())
    }

    /// Commits every sector in the volatile write cache (`dirty`) into durable
    /// storage (`committed`), modeling `REQ_OP_FLUSH` / `SYNCHRONIZE CACHE`.
    ///
    /// Full 4 KiB dirty blocks promote to `committed` via pure pointer swap
    /// with zero extra disk I/O. Partial 4 KiB merges perform all fallible I/O
    /// before mutating `dirty` or `committed`, so any host I/O error leaves
    /// outstanding dirty sectors intact and returns `Err`.
    pub fn flush(&mut self) -> Result<()> {
        // Phase 1: materialize every partial dirty block into a freshly
        // allocated slot without modifying `self.dirty` or `self.committed`.
        let mut prepared_partials: Vec<(u64, BlockEntry, u64)> = Vec::new();
        let mut allocated_slots: Vec<u64> = Vec::new();

        let partial_list: Vec<(u64, u64, u8)> = self
            .dirty
            .iter()
            .filter_map(|(&blk_idx, &db)| match db {
                DirtyBlock::Partial { slot, mask } => Some((blk_idx, slot, mask)),
                DirtyBlock::Full { .. } | DirtyBlock::FullZero => None,
            })
            .collect();

        for (blk_idx, dirty_slot, mask) in partial_list {
            let mut cblk = [0u8; BLOCK_SIZE];
            let mut dblk = [0u8; BLOCK_SIZE];
            if let Err(e) = self
                .read_committed_block(blk_idx, &mut cblk)
                .and_then(|()| self.read_backing_block(dirty_slot, &mut dblk))
            {
                for s in allocated_slots.into_iter().rev() {
                    self.release_unused_slot(s);
                }
                self.truncate_backing_tail();
                return Err(e);
            }
            for sub in 0..8usize {
                if (mask & (1u8 << sub)) != 0 {
                    let off = sub * SECTOR_SIZE;
                    cblk[off..off + SECTOR_SIZE].copy_from_slice(&dblk[off..off + SECTOR_SIZE]);
                }
            }
            let entry = if is_all_zero(&cblk) {
                if self.base.is_some() {
                    BlockEntry::ExplicitZero
                } else {
                    BlockEntry::Unmapped
                }
            } else {
                let new_slot = self.alloc_slot();
                if let Err(e) = self.write_backing_block(new_slot, &cblk) {
                    self.release_unused_slot(new_slot);
                    for s in allocated_slots.into_iter().rev() {
                        self.release_unused_slot(s);
                    }
                    self.truncate_backing_tail();
                    return Err(e);
                }
                allocated_slots.push(new_slot);
                BlockEntry::Slot(new_slot)
            };
            prepared_partials.push((blk_idx, entry, dirty_slot));
        }

        // Phase 2: all fallible I/O succeeded; commit atomically in memory.
        let mut partial_iter = prepared_partials.into_iter().peekable();
        let dirty = Arc::try_unwrap(std::mem::take(&mut self.dirty))
            .unwrap_or_else(|a| (*a).clone());
        self.dirty_sector_count = 0;
        for (blk_idx, db) in dirty {
            match db {
                DirtyBlock::Full { slot } => {
                    if let BlockEntry::Slot(old) =
                        self.committed.set(blk_idx, BlockEntry::Slot(slot))
                    {
                        self.recycle_slot(old);
                    }
                }
                DirtyBlock::FullZero => {
                    let entry = if self.base.is_some() {
                        BlockEntry::ExplicitZero
                    } else {
                        BlockEntry::Unmapped
                    };
                    if let BlockEntry::Slot(old) = self.committed.set(blk_idx, entry) {
                        self.recycle_slot(old);
                    }
                }
                DirtyBlock::Partial { .. } => {
                    let (p_blk, entry, old_dirty_slot) = partial_iter
                        .next()
                        .expect("partial dirty block prepared in phase 1");
                    debug_assert_eq!(p_blk, blk_idx);
                    if let BlockEntry::Slot(old) = self.committed.set(blk_idx, entry) {
                        self.recycle_slot(old);
                    }
                    self.recycle_slot(old_dirty_slot);
                }
            }
        }
        self.stats.flushes += 1;
        Ok(())
    }

    /// Simulates sudden power loss on the volatile write cache (`dirty`):
    /// - With default faults (`partial_flush_on_crash_ppm == 0` and
    ///   `torn_write_on_crash_ppm == 0`), discards every uncommitted sector
    ///   with zero disk I/O while keeping `committed` durable blocks intact.
    /// - With `torn_write_on_crash_ppm > 0` or `partial_flush_on_crash_ppm > 0`,
    ///   deterministically tears or out-of-order commits a subset of volatile
    ///   sectors before discarding the rest.
    ///
    /// Returns the number of volatile sectors dropped without persisting, or an
    /// error if host backing storage fails while staging torn/partial-flush
    /// crash persistence (preserving pre-crash state untouched for retry, #1215).
    pub fn on_power_loss(&mut self) -> Result<u64> {
        Ok(self.on_power_loss_detail()?.dirty_dropped)
    }

    /// Simulates sudden power loss on the volatile write cache, returning the
    /// exact per-crash breakdown of dropped, partially flushed, and torn sectors.
    pub fn on_power_loss_detail(&mut self) -> Result<PowerLossOutcome> {
        let torn_ppm = self.faults.torn_write_on_crash_ppm.min(1_000_000);
        let partial_ppm = self.faults.partial_flush_on_crash_ppm.min(1_000_000);
        let total_dirty = self.dirty_sector_count;

        if torn_ppm == 0 && partial_ppm == 0 {
            let dirty = Arc::try_unwrap(std::mem::take(&mut self.dirty))
                .unwrap_or_else(|a| (*a).clone());
            self.dirty_sector_count = 0;
            for (_, db) in dirty {
                if let Some(slot) = db.slot() {
                    self.recycle_slot(slot);
                }
            }
            self.stats.dirty_dropped_on_crash += total_dirty;
            self.stats.power_losses += 1;
            return Ok(PowerLossOutcome {
                dirty_dropped: total_dirty,
                partial_flushed: 0,
                torn_sectors: 0,
            });
        }

        // Stage all host backing reads and replacement slot writes BEFORE
        // mutating `committed`, `dirty`, `stats`, or `rng_state` so a host
        // storage error (`EFBIG`/`ENOSPC`/`EIO`) never silently turns a
        // deterministic persisted sector into a dropped sector (#1215).
        let dirty_entries: Vec<(u64, DirtyBlock)> =
            self.dirty.iter().map(|(&k, &v)| (k, v)).collect();
        let mut next_rng = self.rng_state;
        let mut staged_commits: Vec<(u64, BlockEntry)> = Vec::new();
        let mut allocated_slots: Vec<u64> = Vec::new();
        let mut total_torn = 0u64;
        let mut total_partial = 0u64;
        let mut dropped = 0u64;

        let stage_res: Result<()> = (|| {
            for &(blk_idx, db) in &dirty_entries {
                let mask = match db {
                    DirtyBlock::Full { .. } | DirtyBlock::FullZero => 0xFF,
                    DirtyBlock::Partial { mask, .. } => mask,
                };
                let mut actions: [(u8, usize); 8] = [(0, 0); 8]; // 0=drop, 1=partial, 2=torn(split)
                let mut blk_torn = 0u64;
                let mut blk_partial = 0u64;
                let mut blk_dropped = 0u64;
                for (sub, action) in actions.iter_mut().enumerate() {
                    if (mask & (1u8 << sub)) == 0 {
                        continue;
                    }
                    let roll_torn = if torn_ppm > 0 {
                        (splitmix64_next(&mut next_rng) % 1_000_000) as u32
                    } else {
                        u32::MAX
                    };
                    if roll_torn < torn_ppm {
                        let split =
                            1 + (splitmix64_next(&mut next_rng) as usize % (SECTOR_SIZE - 1));
                        *action = (2, split);
                        blk_torn += 1;
                        continue;
                    }
                    let roll_partial = if partial_ppm > 0 {
                        (splitmix64_next(&mut next_rng) % 1_000_000) as u32
                    } else {
                        u32::MAX
                    };
                    if roll_partial < partial_ppm {
                        *action = (1, 0);
                        blk_partial += 1;
                    } else {
                        blk_dropped += 1;
                    }
                }

                if blk_torn > 0 || blk_partial > 0 {
                    let mut cblk = [0u8; BLOCK_SIZE];
                    let mut dblk = [0u8; BLOCK_SIZE];
                    match db {
                        DirtyBlock::Full { slot } | DirtyBlock::Partial { slot, .. } => {
                            self.read_backing_block(slot, &mut dblk)?;
                        }
                        DirtyBlock::FullZero => {}
                    }
                    self.read_committed_block(blk_idx, &mut cblk)?;
                    for (sub, &(act, split)) in actions.iter().enumerate() {
                        let off = sub * SECTOR_SIZE;
                        match act {
                            1 => cblk[off..off + SECTOR_SIZE]
                                .copy_from_slice(&dblk[off..off + SECTOR_SIZE]),
                            2 => cblk[off..off + split].copy_from_slice(&dblk[off..off + split]),
                            _ => {}
                        }
                    }
                    let entry = if is_all_zero(&cblk) {
                        if self.base.is_some() {
                            BlockEntry::ExplicitZero
                        } else {
                            BlockEntry::Unmapped
                        }
                    } else {
                        let slot = self.write_new_slot(&cblk)?;
                        allocated_slots.push(slot);
                        BlockEntry::Slot(slot)
                    };
                    staged_commits.push((blk_idx, entry));
                    total_torn += blk_torn;
                    total_partial += blk_partial;
                    dropped += blk_dropped;
                } else {
                    dropped += blk_dropped;
                }
            }
            Ok(())
        })();

        if let Err(e) = stage_res {
            for slot in allocated_slots.into_iter().rev() {
                self.release_unused_slot(slot);
            }
            self.truncate_backing_tail();
            return Err(e);
        }

        // All host I/O succeeded; commit atomically.
        for (blk_idx, entry) in staged_commits {
            if let BlockEntry::Slot(old) = self.committed.set(blk_idx, entry) {
                self.recycle_slot(old);
            }
        }
        let dirty = Arc::try_unwrap(std::mem::take(&mut self.dirty))
            .unwrap_or_else(|a| (*a).clone());
        self.dirty_sector_count = 0;
        for (_, db) in dirty {
            if let Some(slot) = db.slot() {
                self.recycle_slot(slot);
            }
        }
        self.rng_state = next_rng;
        self.stats.torn_sectors_on_crash += total_torn;
        self.stats.partial_flushed_on_crash += total_partial;
        self.stats.dirty_dropped_on_crash += dropped;
        self.stats.power_losses += 1;
        Ok(PowerLossOutcome {
            dirty_dropped: dropped,
            partial_flushed: total_partial,
            torn_sectors: total_torn,
        })
    }

    /// Injects byte-level corruption directly into durable storage at `offset`,
    /// also updating any overlapping volatile `dirty` sectors without altering
    /// I/O counters or dirty-cache membership (preserving pre-file-backed
    /// fault-injection API semantics). Stages all replacement slots before
    /// publishing so any host I/O error leaves live state completely untouched.
    pub fn corrupt_bytes(&mut self, offset: u64, bytes: &[u8]) -> bool {
        let Some(end) = offset.checked_add(bytes.len() as u64) else {
            return false;
        };
        if end > self.capacity_bytes {
            return false;
        }
        if bytes.is_empty() {
            return true;
        }

        struct StagedCorrupt {
            blk_idx: u64,
            committed: BlockEntry,
            dirty: Option<DirtyBlock>,
            allocated: Vec<u64>,
        }

        let mut staged: Vec<StagedCorrupt> = Vec::new();
        let rollback = |disk: &mut Self, items: Vec<StagedCorrupt>| {
            for item in items.into_iter().rev() {
                for slot in item.allocated.into_iter().rev() {
                    disk.release_unused_slot(slot);
                }
            }
            disk.truncate_backing_tail();
        };

        let mut done = 0usize;
        while done < bytes.len() {
            let pos = offset + done as u64;
            let blk_idx = pos / BLOCK_SIZE as u64;
            let b_off = (pos % BLOCK_SIZE as u64) as usize;
            let take = (BLOCK_SIZE - b_off).min(bytes.len() - done);
            let slice = &bytes[done..done + take];

            let mut allocated = Vec::new();
            let step_res: Result<(BlockEntry, Option<DirtyBlock>)> = (|| {
                // 1. Stage durable committed replacement via pure CoW.
                let mut cblk = [0u8; BLOCK_SIZE];
                self.read_committed_block(blk_idx, &mut cblk)?;
                cblk[b_off..b_off + take].copy_from_slice(slice);
                let committed = if is_all_zero(&cblk) {
                    if self.base.is_some() {
                        BlockEntry::ExplicitZero
                    } else {
                        BlockEntry::Unmapped
                    }
                } else {
                    let slot = self.write_new_slot(&cblk)?;
                    allocated.push(slot);
                    BlockEntry::Slot(slot)
                };

                // 2. Stage any overlapping dirty replacement via pure CoW.
                let mut dirty_update = None;
                if let Some(&db) = self.dirty.get(&blk_idx) {
                    let mask = match db {
                        DirtyBlock::Full { .. } | DirtyBlock::FullZero => 0xFF,
                        DirtyBlock::Partial { mask, .. } => mask,
                    };
                    let mut dblk = [0u8; BLOCK_SIZE];
                    match db {
                        DirtyBlock::Full { slot } | DirtyBlock::Partial { slot, .. } => {
                            self.read_backing_block(slot, &mut dblk)?;
                        }
                        DirtyBlock::FullZero => {}
                    }
                    let mut touched_dirty = false;
                    for (i, &b) in slice.iter().enumerate() {
                        let off = b_off + i;
                        let sub = off / SECTOR_SIZE;
                        if (mask & (1u8 << sub)) != 0 {
                            dblk[off] = b;
                            touched_dirty = true;
                        }
                    }
                    if touched_dirty {
                        let new_dirty = match db {
                            DirtyBlock::Full { .. } | DirtyBlock::FullZero => {
                                if is_all_zero(&dblk) {
                                    DirtyBlock::FullZero
                                } else {
                                    let new_slot = self.write_new_slot(&dblk)?;
                                    allocated.push(new_slot);
                                    DirtyBlock::Full { slot: new_slot }
                                }
                            }
                            DirtyBlock::Partial { mask, .. } => {
                                let new_slot = self.write_new_slot(&dblk)?;
                                allocated.push(new_slot);
                                DirtyBlock::Partial {
                                    slot: new_slot,
                                    mask,
                                }
                            }
                        };
                        dirty_update = Some(new_dirty);
                    }
                }
                Ok((committed, dirty_update))
            })();

            match step_res {
                Ok((committed, dirty)) => {
                    staged.push(StagedCorrupt {
                        blk_idx,
                        committed,
                        dirty,
                        allocated,
                    });
                }
                Err(_) => {
                    for slot in allocated.into_iter().rev() {
                        self.release_unused_slot(slot);
                    }
                    rollback(self, staged);
                    return false;
                }
            }

            done += take;
        }

        // All I/O succeeded; publish every staged block atomically.
        for item in staged {
            if let BlockEntry::Slot(old) = self.committed.set(item.blk_idx, item.committed) {
                self.recycle_slot(old);
            }
            if let Some(new_dirty) = item.dirty {
                self.set_dirty_entry(item.blk_idx, new_dirty);
            }
        }
        true
    }

    /// Captures a fast, zero-byte-copy in-memory checkpoint sharing all
    /// unmodified 4 MiB block-table leaves, CoW free-slot bitmap leaves, and
    /// the backing-file generation via [`Arc`], pinning the current backing
    /// length until dropped.
    pub fn checkpoint(&mut self) -> DiskCheckpoint {
        self.reclaim_free_tail();
        let pin = self.backing.add_pin(self.log_len, self.free_bitmap.clone());
        DiskCheckpoint {
            capacity_bytes: self.capacity_bytes,
            base: self.base.clone(),
            backing: Arc::clone(&self.backing),
            committed: self.committed.clone(),
            dirty: self.dirty.clone(),
            dirty_sector_count: self.dirty_sector_count,
            log_len: self.log_len,
            free_bitmap: self.free_bitmap.clone(),
            _pin: pin,
            stats: self.stats,
            faults: self.faults,
            rng_state: self.rng_state,
        }
    }

    /// Rewinds the disk back to an in-memory [`DiskCheckpoint`] without copying
    /// block bytes, switching back to its backing generation if needed and
    /// truncating the backing file to reclaim all space written after the
    /// highest still-live checkpoint pin.
    ///
    /// # Panics
    ///
    /// Panics if `cp` was created by a different [`VirtualDisk`] instance, to
    /// enforce exclusive ownership of each backing file generation.
    pub fn rewind(&mut self, cp: &DiskCheckpoint) {
        assert_eq!(
            cp.backing.owner_id, self.owner_id,
            "cannot rewind a VirtualDisk to a DiskCheckpoint created by a different VirtualDisk"
        );
        let same_gen = Arc::ptr_eq(&self.backing, &cp.backing);
        if !same_gen {
            self.backing = Arc::clone(&cp.backing);
            self.log_len = self
                .backing
                .file
                .metadata()
                .map(|m| m.len())
                .unwrap_or(cp.log_len)
                .max(cp.log_len);
        }
        self.capacity_bytes = cp.capacity_bytes;
        self.base = cp.base.clone();
        self.committed = cp.committed.clone();
        self.dirty = cp.dirty.clone();
        self.dirty_sector_count = cp.dirty_sector_count;
        self.stats = cp.stats;
        self.faults = cp.faults;
        self.rng_state = cp.rng_state;

        let pinned = self.backing.max_live_pin();
        let target_len = cp.log_len.max(pinned);
        if self.log_len > target_len {
            let _ = self.backing.file.set_len(target_len);
            self.log_len = target_len;
        }
        // Restore the CoW free-slot bitmap from `cp` and mark any slots in
        // `[cp.log_len, self.log_len)` free so they are reclaimed as soon as
        // checkpoints pinning them drop.
        self.free_bitmap = cp.free_bitmap.clone();
        self.free_bitmap.truncate_at(self.log_len);
        let mut s = cp.log_len;
        while s < self.log_len {
            self.free_bitmap.insert(s);
            s += BLOCK_SIZE as u64;
        }
        self.reclaim_free_tail();
    }

    /// Captures a compact, content-addressed [`DiskSnapshot`] by streaming
    /// committed and dirty 4 KiB blocks into `pages` in 1 MiB batches.
    pub fn snapshot_to_pages(&self, pages: &mut dyn Pages) -> Result<DiskSnapshot> {
        let mut committed_hashes = Vec::with_capacity(self.committed.len() as usize);
        let mut batch_keys: Vec<u64> = Vec::with_capacity(SNAPSHOT_BATCH_BLOCKS);
        let mut batch_buf: Vec<[u8; BLOCK_SIZE]> = Vec::with_capacity(SNAPSHOT_BATCH_BLOCKS);

        let flush_committed = |keys: &mut Vec<u64>,
                               buf: &mut Vec<[u8; BLOCK_SIZE]>,
                               out: &mut Vec<(u64, [u8; 32])>,
                               pages: &mut dyn Pages|
         -> Result<()> {
            if keys.is_empty() {
                return Ok(());
            }
            let slices: Vec<&[u8]> = buf.iter().map(|b| b.as_slice()).collect();
            let hashes = pages.put_all(&slices)?;
            if hashes.len() != keys.len() {
                bail!(
                    "page store put_all returned {} hashes for {} committed disk blocks",
                    hashes.len(),
                    keys.len()
                );
            }
            for (&blk, hash) in keys.iter().zip(hashes) {
                out.push((blk, hash));
            }
            keys.clear();
            buf.clear();
            Ok(())
        };

        for (blk_idx, entry) in self.committed.iter() {
            match entry {
                BlockEntry::Unmapped => {}
                BlockEntry::ExplicitZero => {
                    committed_hashes.push((blk_idx, ZERO_PAGE));
                }
                BlockEntry::Slot(slot) => {
                    let mut block = [0u8; BLOCK_SIZE];
                    self.read_backing_block(slot, &mut block)?;
                    batch_keys.push(blk_idx);
                    batch_buf.push(block);
                    if batch_keys.len() >= SNAPSHOT_BATCH_BLOCKS {
                        flush_committed(
                            &mut batch_keys,
                            &mut batch_buf,
                            &mut committed_hashes,
                            pages,
                        )?;
                    }
                }
            }
        }
        flush_committed(
            &mut batch_keys,
            &mut batch_buf,
            &mut committed_hashes,
            pages,
        )?;
        committed_hashes.sort_unstable_by_key(|&(blk, _)| blk);

        let mut dirty_hashes = Vec::with_capacity(self.dirty.len());
        let mut dirty_keys: Vec<(u64, u8)> = Vec::with_capacity(SNAPSHOT_BATCH_BLOCKS);
        let flush_dirty = |keys: &mut Vec<(u64, u8)>,
                           buf: &mut Vec<[u8; BLOCK_SIZE]>,
                           out: &mut Vec<(u64, u8, [u8; 32])>,
                           pages: &mut dyn Pages|
         -> Result<()> {
            if keys.is_empty() {
                return Ok(());
            }
            let slices: Vec<&[u8]> = buf.iter().map(|b| b.as_slice()).collect();
            let hashes = pages.put_all(&slices)?;
            if hashes.len() != keys.len() {
                bail!(
                    "page store put_all returned {} hashes for {} dirty disk blocks",
                    hashes.len(),
                    keys.len()
                );
            }
            for (&(blk, mask), hash) in keys.iter().zip(hashes) {
                out.push((blk, mask, hash));
            }
            keys.clear();
            buf.clear();
            Ok(())
        };

        for (&blk_idx, &db) in self.dirty.as_ref() {
            match db {
                DirtyBlock::FullZero => {
                    dirty_hashes.push((blk_idx, 0xFF, ZERO_PAGE));
                }
                DirtyBlock::Full { slot } => {
                    let mut block = [0u8; BLOCK_SIZE];
                    self.read_backing_block(slot, &mut block)?;
                    dirty_keys.push((blk_idx, 0xFF));
                    batch_buf.push(block);
                    if dirty_keys.len() >= SNAPSHOT_BATCH_BLOCKS {
                        flush_dirty(&mut dirty_keys, &mut batch_buf, &mut dirty_hashes, pages)?;
                    }
                }
                DirtyBlock::Partial { slot, mask } => {
                    let mut block = [0u8; BLOCK_SIZE];
                    self.read_backing_block(slot, &mut block)?;
                    // Zero out non-dirty sector lanes so the content hash is deterministic.
                    for sub in 0..8usize {
                        if (mask & (1u8 << sub)) == 0 {
                            let off = sub * SECTOR_SIZE;
                            block[off..off + SECTOR_SIZE].fill(0);
                        }
                    }
                    dirty_keys.push((blk_idx, mask));
                    batch_buf.push(block);
                    if dirty_keys.len() >= SNAPSHOT_BATCH_BLOCKS {
                        flush_dirty(&mut dirty_keys, &mut batch_buf, &mut dirty_hashes, pages)?;
                    }
                }
            }
        }
        flush_dirty(&mut dirty_keys, &mut batch_buf, &mut dirty_hashes, pages)?;
        dirty_hashes.sort_unstable_by_key(|&(blk, _, _)| blk);

        Ok(DiskSnapshot {
            capacity_bytes: self.capacity_bytes,
            base_image: self.base.as_ref().map(|b| b.path.clone()),
            base_image_hash: self.base.as_ref().map(|b| b.hash),
            committed_hashes,
            dirty_hashes,
            stats: self.stats(),
            faults: self.faults,
            rng_state: self.rng_state,
        })
    }

    /// Stages a full snapshot restore into a fresh unlinked backing generation
    /// without mutating `self`. Always opens and verifies `snap.base_image`
    /// against `snap.base_image_hash` so in-place base mutations are rejected
    /// even when restoring back into the original disk.
    pub fn stage_restore_from_pages(
        &self,
        snap: &DiskSnapshot,
        pages: &dyn Pages,
    ) -> Result<StagedDiskRestore> {
        Self::stage_restore_internal(self.owner_id, self.spill_dir.as_deref(), snap, pages)
    }

    /// Stages a brand-new [`VirtualDisk`] directly from a [`DiskSnapshot`]
    /// (used when restoring a disk for a node that had no active disk yet).
    pub fn from_snapshot(
        snap: &DiskSnapshot,
        pages: &dyn Pages,
        spill_dir: Option<&Path>,
    ) -> Result<VirtualDisk> {
        let owner_id = NEXT_DISK_OWNER_ID.fetch_add(1, Ordering::Relaxed);
        let staged = Self::stage_restore_internal(owner_id, spill_dir, snap, pages)?;
        Ok(VirtualDisk {
            owner_id,
            capacity_bytes: staged.capacity_bytes,
            spill_dir: spill_dir.map(Path::to_path_buf),
            base: staged.base,
            backing: staged.backing,
            log_len: staged.log_len,
            free_bitmap: FreeSlotBitmap::default(),
            committed: staged.committed,
            dirty: staged.dirty,
            dirty_sector_count: staged.dirty_sector_count,
            stats: staged.stats,
            faults: staged.faults,
            rng_state: staged.rng_state,
        })
    }

    fn stage_restore_internal(
        owner_id: u64,
        spill_dir: Option<&Path>,
        snap: &DiskSnapshot,
        pages: &dyn Pages,
    ) -> Result<StagedDiskRestore> {
        snap.validate_structure()?;
        let base = if let (Some(path), Some(expected_hash)) = (&snap.base_image, snap.base_image_hash)
        {
            Some(BaseDisk::open(path, Some(expected_hash), spill_dir)?)
        } else {
            None
        };
        let capacity_bytes = snap.capacity_bytes.max(1024 * 1024);

        let new_backing = BackingFile::create(owner_id, spill_dir)?;
        let mut new_committed = BlockMap::default();
        let mut new_dirty: BTreeMap<u64, DirtyBlock> = BTreeMap::new();
        let mut new_dirty_sector_count = 0u64;
        let mut new_log_len = 0u64;

        let mut io_buf: Vec<u8> = Vec::with_capacity(SNAPSHOT_BATCH_BLOCKS * BLOCK_SIZE);
        let mut pending_blks: Vec<u64> = Vec::with_capacity(SNAPSHOT_BATCH_BLOCKS);

        let flush_write_committed = |blks: &mut Vec<u64>,
                                     buf: &mut Vec<u8>,
                                     backing: &File,
                                     log_len: &mut u64,
                                     committed: &mut BlockMap|
         -> Result<()> {
            if blks.is_empty() {
                return Ok(());
            }
            let base_off = *log_len;
            backing
                .write_all_at(buf, base_off)
                .context("restoring committed disk blocks to backing file")?;
            *log_len += buf.len() as u64;
            for (k, &blk) in blks.iter().enumerate() {
                let slot = base_off + (k as u64) * BLOCK_SIZE as u64;
                committed.set(blk, BlockEntry::Slot(slot));
            }
            blks.clear();
            buf.clear();
            Ok(())
        };

        for &(blk_idx, hash) in &snap.committed_hashes {
            if hash == ZERO_PAGE {
                let entry = if base.is_some() {
                    BlockEntry::ExplicitZero
                } else {
                    BlockEntry::Unmapped
                };
                new_committed.set(blk_idx, entry);
                continue;
            }
            let start = io_buf.len();
            io_buf.resize(start + BLOCK_SIZE, 0);
            pages.get(&hash, &mut io_buf[start..start + BLOCK_SIZE])?;
            pending_blks.push(blk_idx);
            if pending_blks.len() >= SNAPSHOT_BATCH_BLOCKS {
                flush_write_committed(
                    &mut pending_blks,
                    &mut io_buf,
                    &new_backing.file,
                    &mut new_log_len,
                    &mut new_committed,
                )?;
            }
        }
        flush_write_committed(
            &mut pending_blks,
            &mut io_buf,
            &new_backing.file,
            &mut new_log_len,
            &mut new_committed,
        )?;

        let mut pending_dirty: Vec<(u64, u8)> = Vec::with_capacity(SNAPSHOT_BATCH_BLOCKS);
        let flush_write_dirty = |blks: &mut Vec<(u64, u8)>,
                                 buf: &mut Vec<u8>,
                                 backing: &File,
                                 log_len: &mut u64,
                                 dirty: &mut BTreeMap<u64, DirtyBlock>,
                                 dirty_count: &mut u64|
         -> Result<()> {
            if blks.is_empty() {
                return Ok(());
            }
            let base_off = *log_len;
            backing
                .write_all_at(buf, base_off)
                .context("restoring dirty disk blocks to backing file")?;
            *log_len += buf.len() as u64;
            for (k, &(blk, mask)) in blks.iter().enumerate() {
                let slot = base_off + (k as u64) * BLOCK_SIZE as u64;
                let entry = if mask == 0xFF {
                    DirtyBlock::Full { slot }
                } else {
                    DirtyBlock::Partial { slot, mask }
                };
                *dirty_count += entry.sector_count();
                dirty.insert(blk, entry);
            }
            blks.clear();
            buf.clear();
            Ok(())
        };

        for &(blk_idx, mask, hash) in &snap.dirty_hashes {
            if mask == 0xFF && hash == ZERO_PAGE {
                new_dirty.insert(blk_idx, DirtyBlock::FullZero);
                new_dirty_sector_count += SECTORS_PER_BLOCK;
                continue;
            }
            let start = io_buf.len();
            io_buf.resize(start + BLOCK_SIZE, 0);
            if hash != ZERO_PAGE {
                pages.get(&hash, &mut io_buf[start..start + BLOCK_SIZE])?;
            }
            pending_dirty.push((blk_idx, mask));
            if pending_dirty.len() >= SNAPSHOT_BATCH_BLOCKS {
                flush_write_dirty(
                    &mut pending_dirty,
                    &mut io_buf,
                    &new_backing.file,
                    &mut new_log_len,
                    &mut new_dirty,
                    &mut new_dirty_sector_count,
                )?;
            }
        }
        flush_write_dirty(
            &mut pending_dirty,
            &mut io_buf,
            &new_backing.file,
            &mut new_log_len,
            &mut new_dirty,
            &mut new_dirty_sector_count,
        )?;

        Ok(StagedDiskRestore {
            capacity_bytes,
            base,
            backing: new_backing,
            committed: new_committed,
            dirty: Arc::new(new_dirty),
            dirty_sector_count: new_dirty_sector_count,
            log_len: new_log_len,
            stats: snap.stats,
            faults: snap.faults,
            rng_state: snap.rng_state,
        })
    }

    /// Atomically installs a previously staged restore without performing any
    /// fallible I/O.
    pub fn apply_staged_restore(&mut self, staged: StagedDiskRestore) {
        assert_eq!(
            staged.backing.owner_id, self.owner_id,
            "cannot apply a StagedDiskRestore created for a different VirtualDisk"
        );
        self.capacity_bytes = staged.capacity_bytes;
        self.base = staged.base;
        self.backing = staged.backing;
        self.log_len = staged.log_len;
        self.free_bitmap.clear();
        self.committed = staged.committed;
        self.dirty = staged.dirty;
        self.dirty_sector_count = staged.dirty_sector_count;
        self.stats = staged.stats;
        self.faults = staged.faults;
        self.rng_state = staged.rng_state;
    }

    /// Creates an isolated deep clone of this disk on a fresh unlinked backing
    /// file by streaming `0..self.log_len` in 1 MiB chunks without buffering
    /// bulk bytes in RAM or reopening `base_image` by pathname.
    pub fn clone_isolated(&self, spill_dir: Option<&Path>) -> Result<VirtualDisk> {
        let target_dir = spill_dir.or(self.spill_dir.as_deref());
        let owner_id = NEXT_DISK_OWNER_ID.fetch_add(1, Ordering::Relaxed);
        let new_backing = BackingFile::create(owner_id, target_dir)?;
        let mut buf = vec![0u8; 1024 * 1024];
        let mut off = 0u64;
        while off < self.log_len {
            let chunk = ((self.log_len - off) as usize).min(buf.len());
            self.backing
                .file
                .read_exact_at(&mut buf[..chunk], off)
                .with_context(|| format!("cloning virtual disk backing at offset {off}"))?;
            new_backing
                .file
                .write_all_at(&buf[..chunk], off)
                .with_context(|| format!("writing cloned virtual disk backing at offset {off}"))?;
            off += chunk as u64;
        }
        Ok(VirtualDisk {
            owner_id,
            capacity_bytes: self.capacity_bytes,
            spill_dir: target_dir.map(Path::to_path_buf),
            base: self.base.clone(),
            backing: new_backing,
            log_len: self.log_len,
            free_bitmap: self.free_bitmap.clone(),
            committed: self.committed.clone(),
            dirty: self.dirty.clone(),
            dirty_sector_count: self.dirty_sector_count,
            stats: self.stats,
            faults: self.faults,
            rng_state: self.rng_state,
        })
    }

    /// Streams ONLY live overlay blocks and fixed-width mapping tables
    /// (compacted so zero holes or obsolete overwritten guest blocks are
    /// exported, with inactive partial-dirty sector lanes zeroed, a sealed base
    /// transfer that never reopens the mutable external base path, and a
    /// trailing BLAKE3 integrity digest) to a private `0600` exclusive transfer
    /// file in bounded memory (#1015, #1016, #1025, #1071, #1072, #1073, #1075,
    /// #1158).
    pub fn export_transfer_file(&self, path: &Path) -> Result<()> {
        // Count live committed/dirty mappings and compacted overlay length in
        // one O(1)-memory pass so arbitrarily large disks (16 GiB+) never
        // allocate monolithic header vectors (#1158).
        let mut committed_count = 0u64;
        let mut compact_log_len = 0u64;
        for (_, entry) in self.committed.iter() {
            match entry {
                BlockEntry::Unmapped => {}
                BlockEntry::ExplicitZero => {
                    committed_count += 1;
                }
                BlockEntry::Slot(_) => {
                    committed_count += 1;
                    compact_log_len = compact_log_len
                        .checked_add(BLOCK_SIZE as u64)
                        .context("compacted disk overlay length overflow")?;
                }
            }
        }
        let dirty_count = self.dirty.len() as u64;
        for &db in self.dirty.as_ref().values() {
            match db {
                DirtyBlock::FullZero => {}
                DirtyBlock::Full { .. } | DirtyBlock::Partial { .. } => {
                    compact_log_len = compact_log_len
                        .checked_add(BLOCK_SIZE as u64)
                        .context("compacted disk overlay length overflow")?;
                }
            }
        }

        // Transfer the already-sealed private `BaseDisk.file` directly (never
        // reopening the external mutable path, which APFS `mmap` writes or
        // renames could alter, #1072, #1073): O(1) CoW clone into a sibling
        // `0o600` file when possible, or inline stream (including 0-byte bases).
        let mut cloned_base_path: Option<PathBuf> = None;
        let transferred_base = match &self.base {
            None => TransferredBase::None,
            Some(base) if base.len == 0 => TransferredBase::Embedded { len: 0 },
            Some(base) => {
                let dst_dir = match path.parent() {
                    Some(p) if !p.as_os_str().is_empty() => p,
                    _ => Path::new("."),
                };
                if let Some(cloned) = try_cow_clone_named(&base.file, dst_dir, "rewind-xfer")
                    && let Some(file_name) =
                        cloned.file_name().and_then(|n| n.to_str()).map(str::to_owned)
                    && let Ok(meta) = fs::metadata(&cloned)
                    && meta.len() == base.len
                {
                    cloned_base_path = Some(cloned);
                    TransferredBase::ClonedFile {
                        file_name,
                        len: base.len,
                        dev: meta.dev(),
                        ino: meta.ino(),
                        mtime: meta.mtime(),
                        mtime_nsec: meta.mtime_nsec(),
                        ctime: meta.ctime(),
                        ctime_nsec: meta.ctime_nsec(),
                    }
                } else {
                    TransferredBase::Embedded { len: base.len }
                }
            }
        };

        let header = DiskTransferHeader {
            capacity_bytes: self.capacity_bytes,
            base_image: self.base.as_ref().map(|b| b.path.clone()),
            base_image_hash: self.base.as_ref().map(|b| b.hash),
            transferred_base,
            committed_count,
            dirty_count,
            dirty_sector_count: self.dirty_sector_count,
            log_len: compact_log_len,
            stats: self.stats,
            faults: self.faults,
            rng_state: self.rng_state,
        };
        let hdr_bytes = match bincode::serialize(&header) {
            Ok(b) => b,
            Err(e) => {
                if let Some(p) = &cloned_base_path {
                    let _ = fs::remove_file(p);
                }
                return Err(e.into());
            }
        };

        let mut out = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("creating private disk transfer file {}", path.display()))
        {
            Ok(f) => f,
            Err(e) => {
                if let Some(p) = &cloned_base_path {
                    let _ = fs::remove_file(p);
                }
                return Err(e);
            }
        };
        let write_res: Result<()> = (|| {
            let mut hasher = blake3::Hasher::new();
            let mut write_hashed = |data: &[u8]| -> Result<()> {
                hasher.update(data);
                out.write_all(data)?;
                Ok(())
            };
            write_hashed(DISK_XFER_MAGIC)?;
            write_hashed(&DISK_XFER_VERSION.to_le_bytes())?;
            write_hashed(&(hdr_bytes.len() as u64).to_le_bytes())?;
            write_hashed(&hdr_bytes)?;

            // Stream committed mapping records in fixed 16-byte LE entries (#1158).
            let mut next_compact_slot = 0u64;
            let mut rec_buf = Vec::with_capacity(
                XFER_STREAM_CHUNK_RECORDS * XFER_DIRTY_RECORD_BYTES as usize,
            );
            for (blk, entry) in self.committed.iter() {
                let encoded = match entry {
                    BlockEntry::Unmapped => continue,
                    BlockEntry::ExplicitZero => BlockEntry::ExplicitZero.encode(),
                    BlockEntry::Slot(_) => {
                        let dst_slot = next_compact_slot;
                        next_compact_slot += BLOCK_SIZE as u64;
                        BlockEntry::Slot(dst_slot).encode()
                    }
                };
                rec_buf.extend_from_slice(&blk.to_le_bytes());
                rec_buf.extend_from_slice(&encoded.to_le_bytes());
                if rec_buf.len() >= XFER_STREAM_CHUNK_RECORDS * XFER_COMMITTED_RECORD_BYTES as usize
                {
                    write_hashed(&rec_buf)?;
                    rec_buf.clear();
                }
            }
            if !rec_buf.is_empty() {
                write_hashed(&rec_buf)?;
                rec_buf.clear();
            }

            // Stream dirty mapping records in fixed 18-byte LE entries (#1158).
            for (&blk, &db) in self.dirty.as_ref() {
                let (mask, has_slot, slot) = match db {
                    DirtyBlock::FullZero => (0xFFu8, 0u8, 0u64),
                    DirtyBlock::Full { .. } => {
                        let dst_slot = next_compact_slot;
                        next_compact_slot += BLOCK_SIZE as u64;
                        (0xFFu8, 1u8, dst_slot)
                    }
                    DirtyBlock::Partial { mask, .. } => {
                        let dst_slot = next_compact_slot;
                        next_compact_slot += BLOCK_SIZE as u64;
                        (mask, 1u8, dst_slot)
                    }
                };
                rec_buf.extend_from_slice(&blk.to_le_bytes());
                rec_buf.push(mask);
                rec_buf.push(has_slot);
                rec_buf.extend_from_slice(&slot.to_le_bytes());
                if rec_buf.len() >= XFER_STREAM_CHUNK_RECORDS * XFER_DIRTY_RECORD_BYTES as usize {
                    write_hashed(&rec_buf)?;
                    rec_buf.clear();
                }
            }
            if !rec_buf.is_empty() {
                write_hashed(&rec_buf)?;
                rec_buf.clear();
            }
            debug_assert_eq!(next_compact_slot, compact_log_len);

            if let TransferredBase::Embedded { len } = header.transferred_base
                && len > 0
                && let Some(base) = &self.base
            {
                let mut buf = vec![0u8; 1024 * 1024];
                let mut off = 0u64;
                while off < len {
                    let chunk = ((len - off) as usize).min(buf.len());
                    base.file
                        .read_exact_at(&mut buf[..chunk], off)
                        .with_context(|| format!("exporting live base descriptor at offset {off}"))?;
                    write_hashed(&buf[..chunk])?;
                    off += chunk as u64;
                }
            }

            // Stream compacted overlay blocks in the exact same committed-then-dirty
            // order used to assign `dst_slot` above.
            let mut batch_buf = Vec::with_capacity(SNAPSHOT_BATCH_BLOCKS * BLOCK_SIZE);
            let mut blk_buf = [0u8; BLOCK_SIZE];
            for (_, entry) in self.committed.iter() {
                if let BlockEntry::Slot(src_slot) = entry {
                    self.read_backing_block(src_slot, &mut blk_buf)?;
                    batch_buf.extend_from_slice(&blk_buf);
                    if batch_buf.len() >= SNAPSHOT_BATCH_BLOCKS * BLOCK_SIZE {
                        write_hashed(&batch_buf)?;
                        batch_buf.clear();
                    }
                }
            }
            for &db in self.dirty.as_ref().values() {
                let (src_slot, mask) = match db {
                    DirtyBlock::FullZero => continue,
                    DirtyBlock::Full { slot } => (slot, 0xFFu8),
                    DirtyBlock::Partial { slot, mask } => (slot, mask),
                };
                self.read_backing_block(src_slot, &mut blk_buf)?;
                if mask != 0xFF {
                    for sec in 0..8usize {
                        if (mask & (1u8 << sec)) == 0 {
                            blk_buf[sec * SECTOR_SIZE..(sec + 1) * SECTOR_SIZE].fill(0);
                        }
                    }
                }
                batch_buf.extend_from_slice(&blk_buf);
                if batch_buf.len() >= SNAPSHOT_BATCH_BLOCKS * BLOCK_SIZE {
                    write_hashed(&batch_buf)?;
                    batch_buf.clear();
                }
            }
            if !batch_buf.is_empty() {
                write_hashed(&batch_buf)?;
            }
            let digest = hasher.finalize();
            out.write_all(digest.as_bytes())?;
            out.flush()?;
            Ok(())
        })();
        if let Err(e) = write_res {
            drop(out);
            let _ = fs::remove_file(path);
            if let Some(p) = &cloned_base_path {
                let _ = fs::remove_file(p);
            }
            return Err(e);
        }
        Ok(())
    }

    /// Reconstructs a [`VirtualDisk`] from a compacted transfer file written by
    /// [`VirtualDisk::export_transfer_file`], unlinking `path` immediately on
    /// open and verifying the streaming BLAKE3 integrity digest over the entire
    /// header, streamed mapping tables, and payload BEFORE touching any sidecar
    /// clone (#1020, #1075, #1132, #1138, #1139, #1158, #1167).
    pub fn import_transfer_file(path: &Path, spill_dir: Option<&Path>) -> Result<VirtualDisk> {
        let transfer_dir = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let mut inp = File::open(path)
            .with_context(|| format!("opening disk transfer file {}", path.display()))?;
        let _ = fs::remove_file(path);
        let file_meta = inp
            .metadata()
            .with_context(|| format!("stat disk transfer file {}", path.display()))?;
        if !file_meta.is_file() {
            bail!("disk transfer path {} is not a regular file", path.display());
        }
        let file_len = file_meta.len();
        // Fixed envelope: 8-byte magic + 4-byte version + 8-byte hdr_len + 32-byte digest.
        const ENVELOPE_OVERHEAD: u64 = 8 + 4 + 8 + 32;
        if file_len < ENVELOPE_OVERHEAD {
            bail!("disk transfer file truncated ({file_len} bytes)");
        }

        let mut hasher = blake3::Hasher::new();
        let read_hashed = |inp: &mut File, hasher: &mut blake3::Hasher, buf: &mut [u8]| -> Result<()> {
            inp.read_exact(buf)?;
            hasher.update(buf);
            Ok(())
        };

        let mut magic = [0u8; 8];
        read_hashed(&mut inp, &mut hasher, &mut magic)?;
        if &magic != DISK_XFER_MAGIC {
            bail!("invalid disk transfer magic");
        }
        let mut ver_buf = [0u8; 4];
        read_hashed(&mut inp, &mut hasher, &mut ver_buf)?;
        let version = u32::from_le_bytes(ver_buf);
        if version != DISK_XFER_VERSION {
            bail!("unsupported disk transfer version {version} (expected {DISK_XFER_VERSION})");
        }
        let mut len_buf = [0u8; 8];
        read_hashed(&mut inp, &mut hasher, &mut len_buf)?;
        let hdr_len_u64 = u64::from_le_bytes(len_buf);
        let max_hdr = (file_len - ENVELOPE_OVERHEAD).min(MAX_XFER_HEADER_BYTES as u64);
        if hdr_len_u64 > max_hdr {
            bail!(
                "disk transfer header length {hdr_len_u64} exceeds file/limit bound ({max_hdr})"
            );
        }
        let hdr_len = hdr_len_u64 as usize;
        let mut hdr_bytes = Vec::new();
        hdr_bytes
            .try_reserve_exact(hdr_len)
            .context("allocating disk transfer header buffer")?;
        hdr_bytes.resize(hdr_len, 0);
        read_hashed(&mut inp, &mut hasher, &mut hdr_bytes)?;
        let mut hdr_cur: &[u8] = &hdr_bytes;
        let hdr: DiskTransferHeader = bincode::deserialize_from(&mut hdr_cur)?;
        if !hdr_cur.is_empty() {
            bail!(
                "disk transfer header has {} unexpected trailing byte(s)",
                hdr_cur.len()
            );
        }

        let capacity_bytes = hdr.capacity_bytes.max(1024 * 1024);
        let max_blocks = capacity_bytes.div_ceil(BLOCK_SIZE as u64);
        if hdr.committed_count > max_blocks {
            bail!(
                "disk transfer committed_count {} exceeds capacity ({max_blocks} blocks)",
                hdr.committed_count
            );
        }
        if hdr.dirty_count > max_blocks {
            bail!(
                "disk transfer dirty_count {} exceeds capacity ({max_blocks} blocks)",
                hdr.dirty_count
            );
        }
        if !hdr.log_len.is_multiple_of(BLOCK_SIZE as u64) {
            bail!("disk transfer overlay length {} is not block-aligned", hdr.log_len);
        }

        let committed_bytes = hdr
            .committed_count
            .checked_mul(XFER_COMMITTED_RECORD_BYTES)
            .context("disk transfer committed table length overflow")?;
        let dirty_bytes = hdr
            .dirty_count
            .checked_mul(XFER_DIRTY_RECORD_BYTES)
            .context("disk transfer dirty table length overflow")?;
        let embedded_len = match &hdr.transferred_base {
            TransferredBase::Embedded { len } => *len,
            _ => 0,
        };
        let expected_payload = committed_bytes
            .checked_add(dirty_bytes)
            .and_then(|n| n.checked_add(embedded_len))
            .and_then(|n| n.checked_add(hdr.log_len))
            .context("disk transfer payload length overflow")?;
        let actual_payload = file_len - ENVELOPE_OVERHEAD - hdr_len_u64;
        if expected_payload != actual_payload {
            bail!(
                "disk transfer payload length mismatch (header declares {expected_payload}, file holds {actual_payload})"
            );
        }

        // Stream committed mapping records in bounded chunks (#1158).
        let mut committed = BlockMap::default();
        let mut rec_buf = vec![0u8; XFER_STREAM_CHUNK_RECORDS * XFER_DIRTY_RECORD_BYTES as usize];
        let mut remaining = hdr.committed_count;
        while remaining > 0 {
            let take = (remaining as usize).min(XFER_STREAM_CHUNK_RECORDS);
            let byte_len = take * XFER_COMMITTED_RECORD_BYTES as usize;
            read_hashed(&mut inp, &mut hasher, &mut rec_buf[..byte_len])?;
            for chunk in rec_buf[..byte_len]
                .as_chunks::<{ XFER_COMMITTED_RECORD_BYTES as usize }>()
                .0
            {
                let blk = u64::from_le_bytes(chunk[0..8].try_into().expect("8 bytes"));
                let raw = u64::from_le_bytes(chunk[8..16].try_into().expect("8 bytes"));
                if blk >= max_blocks {
                    bail!("disk transfer committed block {blk} exceeds capacity");
                }
                let entry = BlockEntry::decode(raw);
                if entry == BlockEntry::Unmapped {
                    bail!("disk transfer committed block {blk} has unmapped entry");
                }
                if committed.get(blk) != BlockEntry::Unmapped {
                    bail!("disk transfer contains duplicate committed block {blk}");
                }
                if let BlockEntry::Slot(slot) = entry
                    && (!slot.is_multiple_of(BLOCK_SIZE as u64)
                        || slot.saturating_add(BLOCK_SIZE as u64) > hdr.log_len)
                {
                    bail!(
                        "disk transfer committed slot {slot} is misaligned or exceeds overlay length"
                    );
                }
                committed.set(blk, entry);
            }
            remaining -= take as u64;
        }

        // Stream dirty mapping records in bounded chunks (#1158).
        let mut dirty = BTreeMap::new();
        let mut dirty_sector_count = 0u64;
        let mut remaining_dirty = hdr.dirty_count;
        while remaining_dirty > 0 {
            let take = (remaining_dirty as usize).min(XFER_STREAM_CHUNK_RECORDS);
            let byte_len = take * XFER_DIRTY_RECORD_BYTES as usize;
            read_hashed(&mut inp, &mut hasher, &mut rec_buf[..byte_len])?;
            for chunk in rec_buf[..byte_len]
                .as_chunks::<{ XFER_DIRTY_RECORD_BYTES as usize }>()
                .0
            {
                let blk = u64::from_le_bytes(chunk[0..8].try_into().expect("8 bytes"));
                let mask = chunk[8];
                let has_slot = chunk[9];
                let slot_val = u64::from_le_bytes(chunk[10..18].try_into().expect("8 bytes"));
                if blk >= max_blocks {
                    bail!("disk transfer dirty block {blk} exceeds capacity");
                }
                if mask == 0 {
                    bail!("disk transfer dirty block {blk} has empty sector mask");
                }
                let slot_opt = match has_slot {
                    0 => None,
                    1 => Some(slot_val),
                    other => bail!("disk transfer dirty block {blk} has invalid slot tag {other}"),
                };
                if let Some(slot) = slot_opt
                    && (!slot.is_multiple_of(BLOCK_SIZE as u64)
                        || slot.saturating_add(BLOCK_SIZE as u64) > hdr.log_len)
                {
                    bail!("disk transfer dirty slot {slot} is misaligned or exceeds overlay length");
                }
                let entry = match (mask, slot_opt) {
                    (0xFF, None) => DirtyBlock::FullZero,
                    (0xFF, Some(slot)) => DirtyBlock::Full { slot },
                    (m, Some(slot)) => DirtyBlock::Partial { slot, mask: m },
                    (_, None) => {
                        bail!("disk transfer partial dirty block {blk} missing backing slot")
                    }
                };
                dirty_sector_count += entry.sector_count();
                if dirty.insert(blk, entry).is_some() {
                    bail!("disk transfer contains duplicate dirty block {blk}");
                }
            }
            remaining_dirty -= take as u64;
        }

        // Stream embedded base (if any) into an unlinked file while hashing in
        // a single pass. Do NOT touch any ClonedFile sidecar until AFTER the
        // transfer file's BLAKE3 digest passes (#1132).
        let embedded_base = if let TransferredBase::Embedded { len } = &hdr.transferred_base {
            let base_file = create_unlinked_backing_file(spill_dir)?;
            let mut base_hasher = blake3::Hasher::new();
            let mut buf = vec![0u8; 1024 * 1024];
            let mut off = 0u64;
            while off < *len {
                let chunk = ((*len - off) as usize).min(buf.len());
                read_hashed(&mut inp, &mut hasher, &mut buf[..chunk])?;
                base_hasher.update(&buf[..chunk]);
                base_file
                    .write_all_at(&buf[..chunk], off)
                    .with_context(|| {
                        format!("importing embedded base image at offset {off}")
                    })?;
                off += chunk as u64;
            }
            Some((base_file, *len, *base_hasher.finalize().as_bytes()))
        } else {
            None
        };

        let owner_id = NEXT_DISK_OWNER_ID.fetch_add(1, Ordering::Relaxed);
        let new_backing = BackingFile::create(owner_id, spill_dir)?;
        let mut buf = vec![0u8; 1024 * 1024];
        let mut off = 0u64;
        while off < hdr.log_len {
            let chunk = ((hdr.log_len - off) as usize).min(buf.len());
            read_hashed(&mut inp, &mut hasher, &mut buf[..chunk])?;
            new_backing
                .file
                .write_all_at(&buf[..chunk], off)
                .with_context(|| format!("importing disk overlay at offset {off}"))?;
            off += chunk as u64;
        }

        // Verify the trailing 32-byte BLAKE3 integrity digest covering the
        // entire transfer header, streamed tables, and payload BEFORE touching
        // any ClonedFile sidecar (#1075, #1132), and reject trailing junk.
        let mut expected_digest = [0u8; 32];
        inp.read_exact(&mut expected_digest)
            .context("reading disk transfer integrity digest")?;
        let computed = hasher.finalize();
        if computed.as_bytes() != &expected_digest {
            bail!(
                "disk transfer integrity check failed (expected {}, got {})",
                blake3::Hash::from(expected_digest).to_hex(),
                computed.to_hex()
            );
        }
        let mut trailing = [0u8; 1];
        if inp.read(&mut trailing)? != 0 {
            bail!("disk transfer file contains unexpected trailing bytes");
        }

        let base = match (&hdr.transferred_base, embedded_base) {
            (TransferredBase::None, _) => None,
            (
                TransferredBase::ClonedFile {
                    file_name,
                    len,
                    dev,
                    ino,
                    mtime,
                    mtime_nsec,
                    ctime,
                    ctime_nsec,
                },
                _,
            ) => {
                // Only accept a strict sibling filename inside `transfer_dir`.
                let valid_sibling = file_name
                    .strip_prefix("rewind-xfer-")
                    .and_then(|r| r.strip_suffix(".bin"))
                    .and_then(|s| s.split_once('-'))
                    .is_some_and(|(a, b)| {
                        !a.is_empty()
                            && !b.is_empty()
                            && a.bytes().all(|c| c.is_ascii_digit())
                            && b.bytes().all(|c| c.is_ascii_digit())
                    });
                if !valid_sibling {
                    bail!("disk transfer cloned base filename {file_name:?} is invalid");
                }
                let base_xfer = transfer_dir.join(file_name);
                let base_file = File::open(&base_xfer).with_context(|| {
                    format!("opening transferred base clone {}", base_xfer.display())
                })?;
                let meta = base_file.metadata().with_context(|| {
                    format!("stat transferred base clone {}", base_xfer.display())
                })?;
                // SAFETY: `geteuid` has no preconditions and returns the effective UID.
                let euid = unsafe { libc::geteuid() };
                if meta.len() != *len
                    || meta.dev() != *dev
                    || meta.ino() != *ino
                    || meta.mtime() != *mtime
                    || meta.mtime_nsec() != *mtime_nsec
                    || meta.ctime() != *ctime
                    || meta.ctime_nsec() != *ctime_nsec
                    || meta.nlink() != 1
                    || meta.uid() != euid
                    || (meta.mode() & 0o077) != 0
                {
                    bail!(
                        "transferred base clone {} metadata or ownership changed before import",
                        base_xfer.display()
                    );
                }
                let base_hash = hdr
                    .base_image_hash
                    .context("disk transfer cloned base missing base_image_hash")?;
                // Keep O(1) import inside private `0o700` transfer directories
                // owned by the current user (`TempDiskTransferFile`). When the
                // caller chose a non-private directory, seal into a private
                // unlinked copy while hashing so neither a concurrent handle
                // nor a failed unlink can mutate guest-visible bytes (#1139,
                // #1167, #1208).
                let dir_is_private = fs::metadata(&transfer_dir)
                    .map(|m| (m.mode() & 0o077) == 0 && m.uid() == euid)
                    .unwrap_or(false);
                let adopted_file = if dir_is_private {
                    let _ = fs::remove_file(&base_xfer);
                    base_file
                } else {
                    let (private_copy, copied_len, actual_hash) =
                        copy_and_hash_to_unlinked(&base_file, &base_xfer, spill_dir)?;
                    let _ = fs::remove_file(&base_xfer);
                    if copied_len != *len || actual_hash != base_hash {
                        bail!(
                            "transferred cloned base {} failed content hash verification (expected {}, got {})",
                            base_xfer.display(),
                            blake3::Hash::from(base_hash).to_hex(),
                            blake3::Hash::from(actual_hash).to_hex()
                        );
                    }
                    private_copy
                };
                let display_path = hdr
                    .base_image
                    .clone()
                    .unwrap_or_else(|| PathBuf::from("<transferred-base>"));
                Some(BaseDisk::from_verified_unlinked_file(
                    display_path,
                    adopted_file,
                    *len,
                    base_hash,
                ))
            }
            (TransferredBase::Embedded { .. }, Some((base_file, len, computed_hash))) => {
                if let Some(expected) = hdr.base_image_hash
                    && computed_hash != expected
                {
                    bail!(
                        "transferred embedded base image failed content hash verification (expected {}, got {})",
                        blake3::Hash::from(expected).to_hex(),
                        blake3::Hash::from(computed_hash).to_hex()
                    );
                }
                let display_path = hdr
                    .base_image
                    .clone()
                    .unwrap_or_else(|| PathBuf::from("<transferred-base>"));
                Some(BaseDisk::from_verified_unlinked_file(
                    display_path,
                    base_file,
                    len,
                    computed_hash,
                ))
            }
            (TransferredBase::Embedded { .. }, None) => unreachable!(),
        };
        let _ = hdr.dirty_sector_count;

        Ok(VirtualDisk {
            owner_id,
            capacity_bytes,
            spill_dir: spill_dir.map(Path::to_path_buf),
            base,
            backing: new_backing,
            log_len: hdr.log_len,
            free_bitmap: FreeSlotBitmap::default(),
            committed,
            dirty: Arc::new(dirty),
            dirty_sector_count,
            stats: hdr.stats,
            faults: hdr.faults,
            rng_state: hdr.rng_state,
        })
    }

    /// Restores committed and volatile disk state from a content-addressed
    /// [`DiskSnapshot`] atomically: stages all reads and writes into a fresh
    /// unlinked backing generation and swaps it in only after every page
    /// succeeds, leaving the live disk untouched on error and keeping prior
    /// [`DiskCheckpoint`]s valid on their own backing generation.
    pub fn restore_from_pages(&mut self, snap: &DiskSnapshot, pages: &dyn Pages) -> Result<()> {
        let staged = self.stage_restore_from_pages(snap, pages)?;
        self.apply_staged_restore(staged);
        Ok(())
    }

    /// Spill directory override configured on this disk, if any.
    pub fn spill_dir(&self) -> Option<&Path> {
        self.spill_dir.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[derive(Default)]
    struct MemPages {
        map: HashMap<[u8; 32], Vec<u8>>,
    }

    impl Pages for MemPages {
        fn put_all(&mut self, pages: &[&[u8]]) -> Result<Vec<[u8; 32]>> {
            let mut out = Vec::with_capacity(pages.len());
            for p in pages {
                if is_all_zero(p) {
                    out.push(ZERO_PAGE);
                } else {
                    let mut h = [0u8; 32];
                    let mut state = 0xcbf2_9ce4_8422_2325u64;
                    for &b in *p {
                        state = state.wrapping_mul(0x1000_0000_01b3) ^ u64::from(b);
                    }
                    for chunk in h.as_chunks_mut::<8>().0 {
                        *chunk = splitmix64_next(&mut state).to_le_bytes();
                    }
                    if h == ZERO_PAGE {
                        h[0] = 1;
                    }
                    self.map.entry(h).or_insert_with(|| p.to_vec());
                    out.push(h);
                }
            }
            Ok(out)
        }

        fn get(&self, hash: &[u8; 32], out: &mut [u8]) -> Result<()> {
            if *hash == ZERO_PAGE {
                out.fill(0);
                return Ok(());
            }
            let bytes = self
                .map
                .get(hash)
                .ok_or_else(|| anyhow::anyhow!("missing page hash"))?;
            out.copy_from_slice(bytes);
            Ok(())
        }
    }

    #[test]
    fn power_loss_drops_unflushed_writes_and_preserves_flushed_writes() {
        let mut disk = VirtualDisk::new(4);
        let a = [0xAAu8; SECTOR_SIZE];
        let b = [0xBBu8; SECTOR_SIZE];
        let c = [0xCCu8; SECTOR_SIZE];

        // Write sector 0 + flush -> durable.
        assert!(disk.write_sectors(0, &a, false));
        disk.flush().unwrap();

        // Write sector 1 without flush -> visible before crash, lost after crash.
        assert!(disk.write_sectors(1, &b, false));
        // FUA write to sector 2 -> durable immediately without flush.
        assert!(disk.write_sectors(2, &c, true));

        let mut buf = [0u8; SECTOR_SIZE * 3];
        assert!(disk.read_sectors(0, &mut buf));
        assert_eq!(&buf[0..512], &a);
        assert_eq!(&buf[512..1024], &b);
        assert_eq!(&buf[1024..1536], &c);

        // Sudden power loss drops only sector 1.
        assert_eq!(disk.on_power_loss().unwrap(), 1);
        assert!(disk.read_sectors(0, &mut buf));
        assert_eq!(&buf[0..512], &a);
        assert_eq!(&buf[512..1024], &[0u8; 512]);
        assert_eq!(&buf[1024..1536], &c);
        assert_eq!(disk.stats().power_losses, 1);
        assert_eq!(disk.stats().dirty_dropped_on_crash, 1);
    }

    #[test]
    fn snapshot_restore_round_trips_committed_and_dirty_via_content_store() {
        let mut disk = VirtualDisk::new(2);
        let mut pages = MemPages::default();
        let durable = [0x11u8; BLOCK_SIZE];
        let volatile = [0x22u8; SECTOR_SIZE];
        assert!(disk.write_sectors(8, &durable, false));
        disk.flush().unwrap();
        assert!(disk.write_sectors(9, &volatile, false));

        let snap = disk.snapshot_to_pages(&mut pages).unwrap();
        assert!(!snap.committed_hashes.is_empty());
        assert!(!snap.dirty_hashes.is_empty());
        assert!(snap.referenced_hashes().count() >= 2);

        let mut restored = VirtualDisk::new(1);
        restored.restore_from_pages(&snap, &pages).unwrap();

        let mut out = [0u8; BLOCK_SIZE];
        assert!(restored.read_sectors(8, &mut out));
        assert_eq!(&out[0..512], &[0x11u8; 512]);
        assert_eq!(&out[512..1024], &[0x22u8; 512]);
        assert_eq!(&out[1024..], &[0x11u8; 3072]);

        // Power loss on restored disk drops the volatile overwrite of sector 9.
        assert_eq!(restored.on_power_loss().unwrap(), 1);
        assert!(restored.read_sectors(8, &mut out));
        assert_eq!(out, durable);
    }

    #[test]
    fn checkpoint_rewinds_and_truncates_backing_file_to_reclaim_space() {
        let mut disk = VirtualDisk::new(16);
        let base_data = vec![0x42u8; BLOCK_SIZE * 16]; // 64 KiB
        assert!(disk.write_sectors(0, &base_data, false));
        disk.flush().unwrap();
        let root_len = disk.backing_file_bytes();
        assert_eq!(root_len, (BLOCK_SIZE * 16) as u64);

        let cp = disk.checkpoint();

        // Branch writes 2 MiB (512 blocks) of new data and overwrites block 0.
        let branch_data = vec![0x99u8; BLOCK_SIZE * 512];
        assert!(disk.write_sectors(0, &branch_data, false));
        disk.flush().unwrap();
        assert!(disk.backing_file_bytes() > root_len + (BLOCK_SIZE * 256) as u64);

        // Rewind restores original data AND ftruncates backing file back to `root_len`.
        disk.rewind(&cp);
        assert_eq!(disk.backing_file_bytes(), root_len);

        let mut out = vec![0u8; BLOCK_SIZE * 16];
        assert!(disk.read_sectors(0, &mut out));
        assert_eq!(out, base_data);
        let mut tail = [0u8; BLOCK_SIZE];
        assert!(disk.read_sectors(16 * SECTORS_PER_BLOCK, &mut tail));
        assert_eq!(tail, [0u8; BLOCK_SIZE]);
    }

    #[test]
    fn steady_state_overwrites_reuse_slots_without_growing_backing_file() {
        let mut disk = VirtualDisk::new(8);
        let payload = vec![0x5Au8; BLOCK_SIZE * 32]; // 128 KiB
        assert!(disk.write_sectors(0, &payload, false));
        disk.flush().unwrap();
        let initial_len = disk.backing_file_bytes();

        // Overwrite the same 128 KiB region 20 times (2.5 MiB total writes).
        for iter in 0u8..20 {
            let p = vec![iter.wrapping_add(1); BLOCK_SIZE * 32];
            assert!(disk.write_sectors(0, &p, false));
            disk.flush().unwrap();
        }
        // Backing file must stay bounded (at most ~2x live size during double-buffering
        // between committed and dirty before flush), never 20x.
        assert!(
            disk.backing_file_bytes() <= initial_len * 2,
            "backing file grew unboundedly: {} vs initial {}",
            disk.backing_file_bytes(),
            initial_len
        );
        let mut check = vec![0u8; BLOCK_SIZE * 32];
        assert!(disk.read_sectors(0, &mut check));
        assert_eq!(check, vec![20u8; BLOCK_SIZE * 32]);
    }

    #[test]
    fn multiverse_checkpoint_pins_protect_newer_checkpoints_and_reclaim_on_drop() {
        let mut disk = VirtualDisk::new(8);
        assert!(disk.write_sectors(0, &[0x11u8; BLOCK_SIZE], false));
        disk.flush().unwrap();
        let cp1 = disk.checkpoint();
        let len1 = disk.backing_file_bytes();

        assert!(disk.write_sectors(0, &[0x22u8; BLOCK_SIZE * 8], false));
        disk.flush().unwrap();
        let cp2 = disk.checkpoint();
        let len2 = disk.backing_file_bytes();
        assert!(len2 > len1);

        // Rewinding to cp1 while cp2 is still alive must NOT truncate cp2's data.
        disk.rewind(&cp1);
        assert_eq!(disk.backing_file_bytes(), len2);

        // Rewinding to cp2 still reads cp2's exact bytes!
        disk.rewind(&cp2);
        let mut out = [0u8; BLOCK_SIZE * 8];
        assert!(disk.read_sectors(0, &mut out));
        assert_eq!(out, [0x22u8; BLOCK_SIZE * 8]);

        // Once cp2 is dropped, rewinding to cp1 reclaims down to len1!
        drop(cp2);
        disk.rewind(&cp1);
        assert_eq!(disk.backing_file_bytes(), len1);
        let mut b0 = [0u8; BLOCK_SIZE];
        assert!(disk.read_sectors(0, &mut b0));
        assert_eq!(b0, [0x11u8; BLOCK_SIZE]);
    }

    #[test]
    fn read_only_base_image_fallthrough_zero_shadowing_and_cow_isolation() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-base-disk-test-{}.img",
            std::process::id()
        ));
        let mut img = vec![0x77u8; BLOCK_SIZE * 4];
        img[BLOCK_SIZE..BLOCK_SIZE * 2].fill(0x88);
        fs::write(&tmp, &img).unwrap();

        let mut disk = VirtualDisk::open(DiskOptions {
            capacity_bytes: (BLOCK_SIZE * 8) as u64,
            base_image: Some(tmp.clone()),
            expected_base_hash: None,
            spill_dir: None,
        })
        .unwrap();

        // Reads fall through to base image with zero backing-file usage.
        assert_eq!(disk.backing_file_bytes(), 0);
        let mut out = vec![0u8; BLOCK_SIZE * 2];
        assert!(disk.read_sectors(0, &mut out));
        assert_eq!(&out[..BLOCK_SIZE], &[0x77u8; BLOCK_SIZE]);
        assert_eq!(&out[BLOCK_SIZE..], &[0x88u8; BLOCK_SIZE]);

        // Overwrite block 0 with all-zeros: shadows base image without using backing space!
        assert!(disk.write_sectors(0, &[0u8; BLOCK_SIZE], false));
        disk.flush().unwrap();
        assert_eq!(disk.backing_file_bytes(), 0);
        assert!(disk.read_sectors(0, &mut out));
        assert_eq!(&out[..BLOCK_SIZE], &[0u8; BLOCK_SIZE]);
        assert_eq!(&out[BLOCK_SIZE..], &[0x88u8; BLOCK_SIZE]);

        // Base image file on host disk is completely untouched.
        let disk_img = fs::read(&tmp).unwrap();
        assert_eq!(disk_img, img);

        // Snapshot + restore preserves base_image + ExplicitZero shadow.
        let mut pages = MemPages::default();
        let snap = disk.snapshot_to_pages(&mut pages).unwrap();
        let mut restored = VirtualDisk::new(1);
        restored.restore_from_pages(&snap, &pages).unwrap();
        assert!(restored.read_sectors(0, &mut out));
        assert_eq!(&out[..BLOCK_SIZE], &[0u8; BLOCK_SIZE]);
        assert_eq!(&out[BLOCK_SIZE..], &[0x88u8; BLOCK_SIZE]);

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn disk_fault_injection_partial_flush_torn_write_latency_and_eio_are_deterministic() {
        let faults = DiskFaultConfig {
            seed: 42,
            read_latency_us: 100,
            write_latency_us: 250,
            flush_latency_us: 500,
            jitter_us: 50,
            partial_flush_on_crash_ppm: 500_000,
            torn_write_on_crash_ppm: 250_000,
            io_error_ppm: 200_000,
        };
        assert!(faults.is_active());

        let mut d1 = VirtualDisk::new(2);
        let mut d2 = VirtualDisk::new(2);
        d1.set_faults(faults);
        d2.set_faults(faults);

        // Commit initial pattern 0x11 on sectors 0..32.
        let init = [0x11u8; SECTOR_SIZE * 32];
        assert!(d1.write_sectors(0, &init, true));
        assert!(d2.write_sectors(0, &init, true));

        // Sample delays + EIO decisions and verify identical determinism.
        let delays1: Vec<u64> = (0..16).map(|_| d1.sample_io_delay_ns(250)).collect();
        let delays2: Vec<u64> = (0..16).map(|_| d2.sample_io_delay_ns(250)).collect();
        assert_eq!(delays1, delays2);
        assert!(delays1.iter().all(|&ns| (250_000..=300_000).contains(&ns)));

        let errs1: Vec<bool> = (0..32).map(|_| d1.should_fail_io()).collect();
        let errs2: Vec<bool> = (0..32).map(|_| d2.should_fail_io()).collect();
        assert_eq!(errs1, errs2);
        assert!(errs1.iter().any(|&e| e));

        // Write 32 uncommitted sectors of 0xEE and simulate sudden power loss.
        let dirty = [0xEEu8; SECTOR_SIZE * 32];
        assert!(d1.write_sectors(0, &dirty, false));
        assert!(d2.write_sectors(0, &dirty, false));

        let drop1 = d1.on_power_loss().unwrap();
        let drop2 = d2.on_power_loss().unwrap();
        assert_eq!(drop1, drop2);

        let mut out1 = [0u8; SECTOR_SIZE * 32];
        let mut out2 = [0u8; SECTOR_SIZE * 32];
        assert!(d1.read_sectors(0, &mut out1));
        assert!(d2.read_sectors(0, &mut out2));
        assert_eq!(out1, out2);

        let s1 = d1.stats();
        assert!(s1.torn_sectors_on_crash > 0, "expected torn sectors: {s1:?}");
        assert!(
            s1.partial_flushed_on_crash > 0,
            "expected partial flushed sectors: {s1:?}"
        );
        assert!(
            s1.dirty_dropped_on_crash > 0,
            "expected dropped sectors: {s1:?}"
        );
        assert_eq!(
            s1.torn_sectors_on_crash + s1.partial_flushed_on_crash + s1.dirty_dropped_on_crash,
            32
        );
        assert!(s1.io_errors_injected > 0);
        assert!(s1.total_delay_ns > 0);

        // Verify torn sectors actually contain a prefix of 0xEE and suffix of 0x11.
        let mut found_torn = false;
        for sec in 0..32 {
            let slice = &out1[sec * SECTOR_SIZE..(sec + 1) * SECTOR_SIZE];
            if slice[0] == 0xEE && slice[SECTOR_SIZE - 1] == 0x11 {
                found_torn = true;
                break;
            }
        }
        assert!(
            found_torn,
            "expected at least one mid-sector torn write mixing 0xEE and 0x11"
        );
    }

    #[test]
    fn failed_partial_flush_preserves_dirty_sectors_and_returns_error() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-flush-err-test-{}.img",
            std::process::id()
        ));
        fs::write(&tmp, vec![9u8; BLOCK_SIZE]).unwrap();

        let mut disk = VirtualDisk::open_with_seal_policy(
            DiskOptions {
                capacity_bytes: BLOCK_SIZE as u64 * 4,
                base_image: Some(tmp.clone()),
                expected_base_hash: None,
                spill_dir: None,
            },
            BaseSealPolicy::Unsealed,
        )
        .unwrap();

        // Buffer a 1-sector partial write (byte 7) over the base image (byte 9).
        assert!(disk.write_sectors(0, &[7u8; SECTOR_SIZE], false));
        assert_eq!(disk.stats().dirty_sectors, 1);

        // Truncate the base file to 0 so reading the committed base block fails.
        fs::write(&tmp, []).unwrap();
        let err = disk.flush();
        assert!(err.is_err(), "flush must fail when base read fails");
        assert_eq!(disk.stats().flushes, 0);
        assert_eq!(disk.stats().dirty_sectors, 1);

        // Restore the base file; dirty sector 0 must still hold 7 and flush cleanly!
        fs::write(&tmp, vec![9u8; BLOCK_SIZE]).unwrap();
        let mut sec = [0u8; SECTOR_SIZE];
        assert!(disk.read_sectors(0, &mut sec));
        assert_eq!(sec, [7u8; SECTOR_SIZE]);
        disk.flush().unwrap();
        assert_eq!(disk.stats().flushes, 1);
        assert_eq!(disk.stats().dirty_sectors, 0);
        let mut blk = [0u8; BLOCK_SIZE];
        assert!(disk.read_sectors(0, &mut blk));
        assert_eq!(&blk[..SECTOR_SIZE], &[7u8; SECTOR_SIZE]);
        assert_eq!(&blk[SECTOR_SIZE..], &[9u8; BLOCK_SIZE - SECTOR_SIZE]);

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn snapshot_restore_preserves_live_checkpoints_and_is_atomic_on_error() {
        let mut disk = VirtualDisk::new(4);
        let mut pages = MemPages::default();

        // Checkpoint 1 with byte 1.
        assert!(disk.write_sectors(0, &[1u8; BLOCK_SIZE], false));
        disk.flush().unwrap();
        let cp1 = disk.checkpoint();

        // Write byte 2 and take a snapshot.
        assert!(disk.write_sectors(0, &[2u8; BLOCK_SIZE], false));
        disk.flush().unwrap();
        let snap2 = disk.snapshot_to_pages(&mut pages).unwrap();

        // Write byte 3, then attempt restoring a snapshot with a missing page ->
        // must error AND leave byte 3 intact!
        assert!(disk.write_sectors(0, &[3u8; BLOCK_SIZE], false));
        disk.flush().unwrap();
        let empty_pages = MemPages::default();
        assert!(disk.restore_from_pages(&snap2, &empty_pages).is_err());
        let mut out = [0u8; BLOCK_SIZE];
        assert!(disk.read_sectors(0, &mut out));
        assert_eq!(out, [3u8; BLOCK_SIZE]);

        // Now restore snap2 cleanly (switches to a new backing generation),
        // then rewind back to cp1 -> must read byte 1, NOT byte 2!
        disk.restore_from_pages(&snap2, &pages).unwrap();
        assert!(disk.read_sectors(0, &mut out));
        assert_eq!(out, [2u8; BLOCK_SIZE]);

        disk.rewind(&cp1);
        assert!(disk.read_sectors(0, &mut out));
        assert_eq!(out, [1u8; BLOCK_SIZE]);
    }

    #[test]
    fn mutated_base_image_is_rejected_on_snapshot_restore() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-base-hash-test-{}.img",
            std::process::id()
        ));
        fs::write(&tmp, vec![0xAAu8; BLOCK_SIZE * 2]).unwrap();

        let mut disk = VirtualDisk::open(DiskOptions {
            capacity_bytes: BLOCK_SIZE as u64 * 4,
            base_image: Some(tmp.clone()),
            expected_base_hash: None,
            spill_dir: None,
        })
        .unwrap();
        let orig_mtime = fs::metadata(&tmp).unwrap().modified().unwrap();
        let mut pages = MemPages::default();
        let snap = disk.snapshot_to_pages(&mut pages).unwrap();
        assert!(snap.base_image_hash.is_some());

        // Rewrite same-length bytes AND restore the original modification time
        // to test both ctime-based cache invalidation (#850) and in-place
        // restore verification on the original VirtualDisk (#849).
        fs::write(&tmp, vec![0xBBu8; BLOCK_SIZE * 2]).unwrap();
        OpenOptions::new()
            .write(true)
            .open(&tmp)
            .unwrap()
            .set_modified(orig_mtime)
            .unwrap();

        let err_orig = disk
            .restore_from_pages(&snap, &pages)
            .expect_err("mutated base image must be rejected even on original disk");
        assert!(
            err_orig.to_string().contains("content hash mismatch"),
            "unexpected error: {err_orig:#}"
        );

        let mut restored = VirtualDisk::new(1);
        let err = restored
            .restore_from_pages(&snap, &pages)
            .expect_err("mutated base image must be rejected");
        assert!(
            err.to_string().contains("content hash mismatch"),
            "unexpected error: {err:#}"
        );

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn repeated_checkpoint_rewind_drop_preserves_holes_and_bounds_backing_file() {
        let mut disk = VirtualDisk::new(4);
        for iter in 0u8..100 {
            assert!(disk.write_sectors(0, &[iter.wrapping_add(1); BLOCK_SIZE], false));
            disk.flush().unwrap();
            let cp = disk.checkpoint();
            disk.rewind(&cp);
            drop(cp);
        }
        assert!(
            disk.backing_file_bytes() <= (BLOCK_SIZE * 3) as u64,
            "rewind forgot holes below checkpoint watermark: {} bytes",
            disk.backing_file_bytes()
        );
        let mut out = [0u8; BLOCK_SIZE];
        assert!(disk.read_sectors(0, &mut out));
        assert_eq!(out, [100u8; BLOCK_SIZE]);
    }

    #[test]
    #[should_panic(expected = "different VirtualDisk")]
    fn rewinding_disk_to_another_disks_checkpoint_panics() {
        let mut disk_a = VirtualDisk::new(2);
        let mut disk_b = VirtualDisk::new(2);
        assert!(disk_a.write_sectors(0, &[1u8; BLOCK_SIZE], true));
        let cp_a = disk_a.checkpoint();
        disk_b.rewind(&cp_a);
    }

    #[test]
    fn buffered_sector_read_succeeds_even_if_unrelated_base_is_unreadable() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-dirty-read-test-{}.img",
            std::process::id()
        ));
        fs::write(&tmp, vec![0x99u8; BLOCK_SIZE]).unwrap();

        let mut disk = VirtualDisk::open_with_seal_policy(
            DiskOptions {
                capacity_bytes: BLOCK_SIZE as u64 * 4,
                base_image: Some(tmp.clone()),
                expected_base_hash: None,
                spill_dir: None,
            },
            BaseSealPolicy::Unsealed,
        )
        .unwrap();
        // Buffer sector 1 (offset 512..1024) with 0x55 while sector 0 stays on base (0x99).
        assert!(disk.write_sectors(1, &[0x55u8; SECTOR_SIZE], false));

        // Truncate base file to 512 bytes so sector 0 is readable on base, sector 1 is
        // buffered in overlay, and sectors 2..8 on base are unreadable!
        fs::write(&tmp, vec![0x99u8; SECTOR_SIZE]).unwrap();

        // Reading only buffered sector 1 succeeds.
        let mut sec = [0u8; SECTOR_SIZE];
        assert!(disk.read_sectors(1, &mut sec));
        assert_eq!(sec, [0x55u8; SECTOR_SIZE]);

        // Reading only clean base sector 0 succeeds (#863).
        assert!(disk.read_sectors(0, &mut sec));
        assert_eq!(sec, [0x99u8; SECTOR_SIZE]);

        // Reading combined clean sector 0 + dirty sector 1 succeeds (#863).
        let mut pair = [0u8; SECTOR_SIZE * 2];
        assert!(disk.read_sectors(0, &mut pair));
        assert_eq!(&pair[..SECTOR_SIZE], &[0x99u8; SECTOR_SIZE]);
        assert_eq!(&pair[SECTOR_SIZE..], &[0x55u8; SECTOR_SIZE]);

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn pinned_overwrites_reclaim_deferred_slots_without_quadratic_scans() {
        let mut disk = VirtualDisk::new(32);
        let init = vec![1u8; BLOCK_SIZE * 512];
        assert!(disk.write_sectors(0, &init, true));
        let cp = disk.checkpoint();
        for b in 0u64..512 {
            assert!(disk.write_sectors(b * SECTORS_PER_BLOCK, &[2u8; BLOCK_SIZE], true));
        }
        assert_eq!(disk.free_bitmap.count(), 512);
        assert!(!disk.free_bitmap.has_reusable(disk.backing.max_live_pin()));
        drop(cp);
        assert!(disk.free_bitmap.has_reusable(disk.backing.max_live_pin()));
        // Next write pops one reclaimed slot from free_bitmap without growing backing file.
        let len_before = disk.backing_file_bytes();
        assert!(disk.write_sectors(0, &[3u8; BLOCK_SIZE], true));
        assert_eq!(disk.backing_file_bytes(), len_before);
        assert_eq!(disk.free_bitmap.count(), 512);
    }

    #[test]
    fn retaining_many_checkpoints_shares_free_bitmap_via_cow() {
        let mut disk = VirtualDisk::new(32);
        let mut cps = Vec::with_capacity(1000);
        for iter in 0u32..1000 {
            let mut blk = [0u8; BLOCK_SIZE];
            blk[..4].copy_from_slice(&iter.to_le_bytes());
            assert!(disk.write_sectors(0, &blk, true));
            cps.push(disk.checkpoint());
        }
        // Rewind to the first checkpoint and verify exact bytes.
        disk.rewind(&cps[0]);
        let mut out = [0u8; BLOCK_SIZE];
        assert!(disk.read_sectors(0, &mut out));
        assert_eq!(&out[..4], &0u32.to_le_bytes());
        // Drop all checkpoints and verify next write reclaims old slots without growing.
        let peak = disk.backing_file_bytes();
        cps.clear();
        assert!(disk.write_sectors(0, &[0xAB; BLOCK_SIZE], true));
        assert_eq!(disk.backing_file_bytes(), peak);
    }

    #[test]
    fn export_and_import_transfer_file_preserves_committed_and_dirty() {
        use std::os::unix::fs::PermissionsExt;

        let base_path = std::env::temp_dir().join(format!(
            "rewind-xfer-base-{}.img",
            std::process::id()
        ));
        let renamed_base = std::env::temp_dir().join(format!(
            "rewind-xfer-base-renamed-{}.img",
            std::process::id()
        ));
        fs::write(&base_path, vec![0x77u8; BLOCK_SIZE * 2]).unwrap();

        let mut disk = VirtualDisk::open(DiskOptions {
            capacity_bytes: 4 * 1024 * 1024,
            base_image: Some(base_path.clone()),
            expected_base_hash: None,
            spill_dir: None,
        })
        .unwrap();
        // Commit 1 MiB, then zero it to create 1 MiB of holes (#1016).
        assert!(disk.write_sectors(0, &vec![0x33u8; 1024 * 1024], true));
        assert!(disk.write_sectors(0, &vec![0u8; 1024 * 1024], true));
        // Now commit block 0 with 0x11 and buffer sector 1 with 0x22.
        assert!(disk.write_sectors(0, &[0x11u8; BLOCK_SIZE], true));
        assert!(disk.write_sectors(1, &[0x22u8; SECTOR_SIZE], false));

        // Rename the live base file before exporting (#1015).
        fs::rename(&base_path, &renamed_base).unwrap();

        let xfer = std::env::temp_dir().join(format!("rewind-xfer-{}.bin", std::process::id()));
        let _ = fs::remove_file(&xfer);
        disk.export_transfer_file(&xfer).unwrap();
        // Verify private 0600 permissions (#1025).
        let mode = fs::metadata(&xfer).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "transfer file must be mode 0600");

        let mut imported = VirtualDisk::import_transfer_file(&xfer, None).unwrap();
        // Importer must immediately unlink the transfer file (#1020).
        assert!(!xfer.exists());
        // Export was compacted to only the 2 live blocks (8 KiB), NOT 1 MiB of holes (#1016).
        assert_eq!(imported.backing_file_bytes(), (BLOCK_SIZE * 2) as u64);

        let mut out = [0u8; BLOCK_SIZE];
        assert!(imported.read_sectors(0, &mut out));
        assert_eq!(&out[..SECTOR_SIZE], &[0x11u8; SECTOR_SIZE]);
        assert_eq!(&out[SECTOR_SIZE..SECTOR_SIZE * 2], &[0x22u8; SECTOR_SIZE]);
        // Block 1 was zero-shadowed; let's verify power loss restores 0x11 on block 0.
        assert_eq!(imported.on_power_loss().unwrap(), 1);
        assert!(imported.read_sectors(0, &mut out));
        assert_eq!(out, [0x11u8; BLOCK_SIZE]);

        let _ = fs::remove_file(&renamed_base);
    }

    #[test]
    fn duplicate_dirty_block_in_snapshot_is_rejected() {
        let mut disk = VirtualDisk::new(2);
        let mut pages = MemPages::default();
        assert!(disk.write_sectors(0, &[0u8; BLOCK_SIZE], false));
        let mut snap = disk.snapshot_to_pages(&mut pages).unwrap();
        snap.dirty_hashes.push(snap.dirty_hashes[0]);
        let err = disk
            .restore_from_pages(&snap, &pages)
            .expect_err("duplicate dirty block must be rejected");
        assert!(err.to_string().contains("duplicate dirty block"));
    }

    #[test]
    fn checkpoint_rewind_is_immune_to_inplace_base_edits() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-base-rewind-test-{}.img",
            std::process::id()
        ));
        fs::write(&tmp, vec![0x11u8; BLOCK_SIZE]).unwrap();
        let mut disk = VirtualDisk::open(DiskOptions {
            capacity_bytes: BLOCK_SIZE as u64 * 4,
            base_image: Some(tmp.clone()),
            expected_base_hash: None,
            spill_dir: None,
        })
        .unwrap();
        let cp = disk.checkpoint();
        fs::write(&tmp, vec![0x22u8; BLOCK_SIZE]).unwrap();
        disk.rewind(&cp);
        let mut out = [0u8; SECTOR_SIZE];
        assert!(disk.read_sectors(0, &mut out));
        assert_eq!(out, [0x11u8; SECTOR_SIZE]);
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn ephemeral_dropped_checkpoints_reclaim_slots_across_overwrites() {
        let mut disk = VirtualDisk::new(4);
        assert!(disk.write_sectors(0, &[1u8; BLOCK_SIZE], false));
        disk.flush().unwrap();

        // Repeatedly create and immediately drop a checkpoint before overwriting
        // a single 4 KiB block 100 times.
        for iter in 0u8..100 {
            let cp = disk.checkpoint();
            drop(cp);
            assert!(disk.write_sectors(0, &[iter.wrapping_add(2); BLOCK_SIZE], false));
            disk.flush().unwrap();
        }
        assert!(
            disk.backing_file_bytes() <= (BLOCK_SIZE * 3) as u64,
            "ephemeral dropped checkpoints leaked backing space: {} bytes",
            disk.backing_file_bytes()
        );
        let mut out = [0u8; BLOCK_SIZE];
        assert!(disk.read_sectors(0, &mut out));
        assert_eq!(out, [101u8; BLOCK_SIZE]);
    }

    #[test]
    fn corrupt_bytes_updates_committed_and_overlapping_dirty_without_changing_stats() {
        let mut disk = VirtualDisk::new(2);
        assert!(disk.write_sectors(0, &[0x11u8; BLOCK_SIZE], false));
        disk.flush().unwrap();
        // Also buffer sector 0 with 0x22.
        assert!(disk.write_sectors(0, &[0x22u8; SECTOR_SIZE], false));
        let stats_before = disk.stats();

        assert!(disk.corrupt_bytes(510, &[0xDE, 0xAD, 0xBE, 0xEF]));
        let stats_after = disk.stats();
        assert_eq!(stats_after.writes, stats_before.writes);
        assert_eq!(stats_after.flushes, stats_before.flushes);
        assert_eq!(stats_after.dirty_sectors, stats_before.dirty_sectors);

        // Before power loss: sector 0 is dirty (0x22) with bytes 510..512 corrupted to DE AD;
        // sector 1 is committed (0x11) with bytes 512..514 corrupted to BE EF.
        let mut out = [0u8; SECTOR_SIZE * 2];
        assert!(disk.read_sectors(0, &mut out));
        assert_eq!(&out[510..514], &[0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(out[0], 0x22);
        assert_eq!(out[514], 0x11);

        // After power loss: sector 0 reverts to committed (0x11) PLUS bytes 510..514 = DE AD BE EF!
        assert_eq!(disk.on_power_loss().unwrap(), 1);
        assert!(disk.read_sectors(0, &mut out));
        assert_eq!(&out[510..514], &[0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(out[0], 0x11);
        assert_eq!(out[514], 0x11);
    }

    impl VirtualDisk {
        /// Checks every structural and slot-conservation invariant of a live
        /// [`VirtualDisk`]. Any leaked slot, double-allocated slot, out-of-range
        /// block index, zero-mask dirty entry, or counter drift panics here.
        fn assert_invariants(&self) {
            assert_eq!(
                self.log_len % BLOCK_SIZE as u64,
                0,
                "log_len {} is not block-aligned",
                self.log_len
            );
            let max_blocks = self.capacity_bytes / BLOCK_SIZE as u64;
            let mut live_slots = HashSet::<u64>::new();
            let mut committed_count = 0u64;
            for (blk_idx, entry) in self.committed.iter() {
                assert!(
                    blk_idx < max_blocks,
                    "committed block {blk_idx} out of range (max {max_blocks})"
                );
                committed_count += 1;
                if let BlockEntry::Slot(slot) = entry {
                    assert_eq!(slot % BLOCK_SIZE as u64, 0, "committed slot {slot} unaligned");
                    assert!(
                        slot < self.log_len,
                        "committed slot {slot} >= log_len {}",
                        self.log_len
                    );
                    assert!(
                        live_slots.insert(slot),
                        "duplicate live backing slot {slot} in committed block {blk_idx}"
                    );
                    assert!(
                        !self.free_bitmap.contains(slot),
                        "committed slot {slot} is also marked free in free_bitmap"
                    );
                }
            }
            assert_eq!(
                self.committed.mapped_count, committed_count,
                "BlockMap::mapped_count drifted"
            );

            let mut dirty_sectors = 0u64;
            for (&blk_idx, db) in self.dirty.iter() {
                assert!(
                    blk_idx < max_blocks,
                    "dirty block {blk_idx} out of range (max {max_blocks})"
                );
                let (mask, slot_opt) = match *db {
                    DirtyBlock::FullZero => (0xFFu8, None),
                    DirtyBlock::Full { slot } => (0xFFu8, Some(slot)),
                    DirtyBlock::Partial { slot, mask } => {
                        assert_ne!(mask, 0, "dirty block {blk_idx} has zero sector mask");
                        (mask, Some(slot))
                    }
                };
                dirty_sectors += mask.count_ones() as u64;
                if let Some(slot) = slot_opt {
                    assert_eq!(slot % BLOCK_SIZE as u64, 0, "dirty slot {slot} unaligned");
                    assert!(
                        slot < self.log_len,
                        "dirty slot {slot} >= log_len {}",
                        self.log_len
                    );
                    assert!(
                        live_slots.insert(slot),
                        "duplicate live backing slot {slot} in dirty block {blk_idx}"
                    );
                    assert!(
                        !self.free_bitmap.contains(slot),
                        "dirty slot {slot} is also marked free in free_bitmap"
                    );
                }
            }
            assert_eq!(
                self.dirty_sector_count, dirty_sectors,
                "dirty_sector_count drifted"
            );

            assert!(
                !self.free_bitmap.l1.last().is_some_and(Option::is_none),
                "free_bitmap retains trailing empty L1 entries"
            );
            if let Some(max_free) = self.free_bitmap.max_slot_bytes() {
                assert!(
                    max_free < self.log_len,
                    "free_bitmap contains slot {max_free} >= log_len {}",
                    self.log_len
                );
            }
            let total_slots = self.log_len / BLOCK_SIZE as u64;
            let free_slots = self.free_bitmap.count() as u64;
            assert_eq!(
                live_slots.len() as u64 + free_slots,
                total_slots,
                "slot conservation violated: live={} + free={} != total={}",
                live_slots.len(),
                free_slots,
                total_slots
            );
        }
    }

    #[test]
    fn adversarial_disk_model_and_fault_injection_invariants() {
        use std::os::unix::fs::PermissionsExt;

        // 16 blocks = 64 KiB disk backed by a non-zero read-only base image so
        // every read/write exercises fallthrough, zero-shadowing, partial merges,
        // FUA, flush, power-loss, checkpoints, snapshots, corruption, EIO, and
        // transfer files against a byte-exact reference model.
        const NUM_BLOCKS: usize = 16;
        const DISK_BYTES: usize = NUM_BLOCKS * BLOCK_SIZE;
        const NUM_SECTORS: usize = DISK_BYTES / SECTOR_SIZE;

        let dir = std::env::temp_dir().join(format!(
            "rewind-disk-prop-{}",
            NEXT_DISK_FILE_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let base_path = dir.join("base.img");
        let mut base_bytes = vec![0u8; DISK_BYTES];
        for (i, b) in base_bytes.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(31) ^ (i >> 8)) as u8).wrapping_add(1);
        }
        fs::write(&base_path, &base_bytes).unwrap();

        let mut disk = VirtualDisk::open(DiskOptions {
            capacity_bytes: DISK_BYTES as u64,
            base_image: Some(base_path.clone()),
            expected_base_hash: None,
            spill_dir: Some(dir.clone()),
        })
        .unwrap();
        let mut committed_model = base_bytes.clone();
        let mut visible_model = base_bytes.clone();

        struct SavedCp {
            cp: DiskCheckpoint,
            committed: Vec<u8>,
            visible: Vec<u8>,
        }
        struct SavedSnap {
            snap: DiskSnapshot,
            committed: Vec<u8>,
            visible: Vec<u8>,
        }

        let mut pages = MemPages::default();
        let mut checkpoints: Vec<SavedCp> = Vec::new();
        let mut snapshots: Vec<SavedSnap> = Vec::new();
        let mut rng: u64 = 0x5EED_C0DE_1234_5678;

        let check_state = |disk: &mut VirtualDisk, visible: &[u8], step: usize| {
            disk.assert_invariants();
            let mut got = vec![0u8; DISK_BYTES];
            assert!(
                disk.read_sectors(0, &mut got),
                "step {step}: full disk read failed"
            );
            assert_eq!(got, visible, "step {step}: visible disk bytes diverged from model");
        };

        check_state(&mut disk, &visible_model, 0);

        for step in 1..=350usize {
            let op = splitmix64_next(&mut rng) % 100;
            match op {
                // Normal or FUA write (including all-zero writes & unaligned multi-sector writes).
                0..=44 => {
                    let start_sec = (splitmix64_next(&mut rng) as usize) % NUM_SECTORS;
                    let max_len = (NUM_SECTORS - start_sec).min(12);
                    let sec_len = ((splitmix64_next(&mut rng) as usize) % max_len) + 1;
                    let fua = (splitmix64_next(&mut rng) & 1) == 1;
                    let all_zero = splitmix64_next(&mut rng).is_multiple_of(5);
                    let mut payload = vec![0u8; sec_len * SECTOR_SIZE];
                    if !all_zero {
                        let fill = ((splitmix64_next(&mut rng) & 0xFF) as u8).max(1);
                        for (i, b) in payload.iter_mut().enumerate() {
                            *b = fill.wrapping_add((i & 0x1F) as u8);
                        }
                    }
                    let byte_off = start_sec * SECTOR_SIZE;
                    assert!(disk.write_sectors(start_sec as u64, &payload, fua));
                    visible_model[byte_off..byte_off + payload.len()].copy_from_slice(&payload);
                    if fua {
                        committed_model[byte_off..byte_off + payload.len()]
                            .copy_from_slice(&payload);
                    }
                }
                // Adversarial out-of-bounds write + fault-injected crash (partial flush & torn sector):
                // OOB write must fail without mutating state; crash must preserve invariants and leave
                // every sector as committed, visible, or a valid torn prefix+suffix.
                45..=52 => {
                    let fua = (splitmix64_next(&mut rng) & 1) == 1;
                    assert!(
                        !disk.write_sectors(disk.sectors() - 1, &[0xEEu8; SECTOR_SIZE * 2], fua),
                        "step {step}: out-of-bounds write must fail"
                    );
                    check_state(&mut disk, &visible_model, step);

                    let saved_faults = disk.faults();
                    disk.set_faults(DiskFaultConfig {
                        seed: step as u64,
                        partial_flush_on_crash_ppm: 500_000,
                        torn_write_on_crash_ppm: 300_000,
                        ..Default::default()
                    });
                    disk.on_power_loss().unwrap();
                    disk.set_faults(saved_faults);
                    disk.assert_invariants();

                    let mut after = vec![0u8; DISK_BYTES];
                    assert!(disk.read_sectors(0, &mut after));
                    for sec in 0..NUM_SECTORS {
                        let s = sec * SECTOR_SIZE;
                        let e = s + SECTOR_SIZE;
                        let got_sec = &after[s..e];
                        let old_c = &committed_model[s..e];
                        let old_v = &visible_model[s..e];
                        if got_sec != old_c && got_sec != old_v {
                            // Must be a valid torn sector: prefix from visible, suffix from committed.
                            let split = got_sec
                                .iter()
                                .zip(old_v.iter())
                                .take_while(|(a, b)| a == b)
                                .count();
                            assert_eq!(
                                &got_sec[split..],
                                &old_c[split..],
                                "step {step} sector {sec}: post-crash bytes are neither committed, visible, nor a valid torn sector"
                            );
                        }
                    }
                    committed_model.copy_from_slice(&after);
                    visible_model.copy_from_slice(&after);
                }
                // Flush volatile cache to durable storage.
                53..=62 => {
                    disk.flush().unwrap();
                    committed_model.copy_from_slice(&visible_model);
                }
                // Clean power loss: visible reverts exactly to committed.
                63..=70 => {
                    disk.on_power_loss().unwrap();
                    visible_model.copy_from_slice(&committed_model);
                }
                // Checkpoint (retain up to 6 live checkpoints, dropping randomly to stress pins).
                71..=78 => {
                    if checkpoints.len() >= 6 {
                        let drop_idx = (splitmix64_next(&mut rng) as usize) % checkpoints.len();
                        checkpoints.remove(drop_idx);
                    }
                    let cp = disk.checkpoint();
                    checkpoints.push(SavedCp {
                        cp,
                        committed: committed_model.clone(),
                        visible: visible_model.clone(),
                    });
                }
                // Rewind to a random live checkpoint.
                79..=84 if !checkpoints.is_empty() => {
                    let idx = (splitmix64_next(&mut rng) as usize) % checkpoints.len();
                    disk.rewind(&checkpoints[idx].cp);
                    committed_model.copy_from_slice(&checkpoints[idx].committed);
                    visible_model.copy_from_slice(&checkpoints[idx].visible);
                }
                // Snapshot + restore (plus occasional missing-page rollback check).
                85..=90 => {
                    let snap = disk.snapshot_to_pages(&mut pages).unwrap();
                    if snapshots.len() >= 4 {
                        snapshots.remove(0);
                    }
                    snapshots.push(SavedSnap {
                        snap,
                        committed: committed_model.clone(),
                        visible: visible_model.clone(),
                    });
                    if !snapshots.is_empty() && (splitmix64_next(&mut rng) & 1) == 0 {
                        let idx = (splitmix64_next(&mut rng) as usize) % snapshots.len();
                        // First verify a missing-page snapshot fails atomically without altering live state.
                        let mut broken = snapshots[idx].snap.clone();
                        broken.committed_hashes.push((0, [0x99u8; 32]));
                        assert!(
                            disk.restore_from_pages(&broken, &pages).is_err(),
                            "step {step}: missing page must fail restore"
                        );
                        check_state(&mut disk, &visible_model, step);

                        // Then restore the valid snapshot.
                        disk.restore_from_pages(&snapshots[idx].snap, &pages)
                            .unwrap();
                        committed_model.copy_from_slice(&snapshots[idx].committed);
                        visible_model.copy_from_slice(&snapshots[idx].visible);
                    }
                }
                // Silent corruption across arbitrary byte ranges (updates both committed and dirty).
                91..=94 => {
                    let off = (splitmix64_next(&mut rng) as usize) % (DISK_BYTES - 16);
                    let len = ((splitmix64_next(&mut rng) as usize) % 16) + 1;
                    let bytes: Vec<u8> = (0..len)
                        .map(|i| ((step + i) as u8).wrapping_mul(17).max(1))
                        .collect();
                    assert!(disk.corrupt_bytes(off as u64, &bytes));
                    committed_model[off..off + len].copy_from_slice(&bytes);
                    visible_model[off..off + len].copy_from_slice(&bytes);
                }
                // Export + import transfer file: verify 0600 mode, immediate unlink, zero bloat, exact state.
                _ => {
                    let xfer = dir.join(format!("prop-xfer-{step}.bin"));
                    disk.export_transfer_file(&xfer).unwrap();
                    let mode = fs::metadata(&xfer).unwrap().permissions().mode() & 0o777;
                    assert_eq!(mode, 0o600, "step {step}: transfer file mode must be 0600");
                    let mut imported =
                        VirtualDisk::import_transfer_file(&xfer, Some(&dir)).unwrap();
                    assert!(
                        !xfer.exists(),
                        "step {step}: import_transfer_file must unlink transfer file"
                    );
                    imported.assert_invariants();
                    // Verify visible bytes before power loss AND committed bytes after power loss.
                    let mut got_vis = vec![0u8; DISK_BYTES];
                    assert!(imported.read_sectors(0, &mut got_vis));
                    assert_eq!(got_vis, visible_model, "step {step}: transfer visible mismatch");
                    imported.on_power_loss().unwrap();
                    imported.assert_invariants();
                    let mut got_com = vec![0u8; DISK_BYTES];
                    assert!(imported.read_sectors(0, &mut got_com));
                    assert_eq!(
                        got_com, committed_model,
                        "step {step}: transfer committed mismatch"
                    );
                }
            }
            check_state(&mut disk, &visible_model, step);
        }

        // Finally drop all checkpoints, flush, and confirm invariants hold.
        checkpoints.clear();
        disk.flush().unwrap();
        committed_model.copy_from_slice(&visible_model);
        check_state(&mut disk, &visible_model, 999);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_fallback_seals_base_against_host_edits_and_rewinds_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "rewind-disk-copy-seal-{}",
            NEXT_DISK_FILE_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let base_path = dir.join("base.img");
        fs::write(&base_path, vec![17u8; BLOCK_SIZE]).unwrap();

        // Force CopyOnly fallback (simulating non-CoW or cross-volume filesystem, #1067).
        let mut disk = VirtualDisk::open_with_seal_policy(
            DiskOptions {
                capacity_bytes: 1024 * 1024,
                base_image: Some(base_path.clone()),
                expected_base_hash: None,
                spill_dir: Some(dir.clone()),
            },
            BaseSealPolicy::CopyOnly,
        )
        .unwrap();
        let cp = disk.checkpoint();

        // Overwrite the host base file in place; guest reads and rewind must stay sealed.
        fs::write(&base_path, vec![34u8; BLOCK_SIZE]).unwrap();
        let mut out = [0u8; SECTOR_SIZE];
        assert!(disk.read_sectors(0, &mut out));
        assert_eq!(out, [17u8; SECTOR_SIZE]);
        disk.rewind(&cp);
        assert!(disk.read_sectors(0, &mut out));
        assert_eq!(out, [17u8; SECTOR_SIZE]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn transfer_clears_inactive_dirty_lanes_rejects_bitflips_and_handles_empty_renamed_base() {
        let dir = std::env::temp_dir().join(format!(
            "rewind-disk-xfer-hardening-{}",
            NEXT_DISK_FILE_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. Overwritten sector inside a partial dirty slot must NOT appear in transfer (#1071).
        let mut disk = VirtualDisk::open(DiskOptions {
            capacity_bytes: 1024 * 1024,
            base_image: None,
            expected_base_hash: None,
            spill_dir: Some(dir.clone()),
        })
        .unwrap();
        let secret = [0xA7u8; SECTOR_SIZE];
        let mut full_block = [0x33u8; BLOCK_SIZE];
        full_block[..SECTOR_SIZE].copy_from_slice(&secret);
        assert!(disk.write_sectors(0, &full_block, false));
        // FUA-overwrite sector 0 so sector 0 leaves the dirty mask while sectors 1..8 stay dirty.
        assert!(disk.write_sectors(0, &[0x55u8; SECTOR_SIZE], true));
        let xfer1 = dir.join("xfer-privacy.bin");
        disk.export_transfer_file(&xfer1).unwrap();
        let raw = fs::read(&xfer1).unwrap();
        assert!(
            !raw.windows(64).any(|w| w == [0xA7u8; 64]),
            "transfer file leaked overwritten inactive dirty sector bytes"
        );

        // 2. Flipping a single bit in the transfer file must be rejected on import (#1075).
        let mut corrupted = raw.clone();
        let flip_pos = corrupted.len() - 40;
        corrupted[flip_pos] ^= 0x01;
        let xfer_bad = dir.join("xfer-corrupt.bin");
        fs::write(&xfer_bad, &corrupted).unwrap();
        assert!(
            VirtualDisk::import_transfer_file(&xfer_bad, Some(&dir)).is_err(),
            "corrupted transfer overlay bitflip must be rejected"
        );
        // Valid transfer imports cleanly.
        let mut imported = VirtualDisk::import_transfer_file(&xfer1, Some(&dir)).unwrap();
        imported.assert_invariants();
        let mut check = [0u8; BLOCK_SIZE];
        assert!(imported.read_sectors(0, &mut check));
        assert_eq!(&check[..SECTOR_SIZE], &[0x55u8; SECTOR_SIZE]);
        assert_eq!(&check[SECTOR_SIZE..], &[0x33u8; BLOCK_SIZE - SECTOR_SIZE]);

        // 3. Zero-byte base image renamed before transfer must import cleanly (#1073).
        let empty_base = dir.join("empty.img");
        fs::write(&empty_base, []).unwrap();
        let empty_disk = VirtualDisk::open(DiskOptions {
            capacity_bytes: 1024 * 1024,
            base_image: Some(empty_base.clone()),
            expected_base_hash: None,
            spill_dir: Some(dir.clone()),
        })
        .unwrap();
        fs::rename(&empty_base, dir.join("empty-renamed.img")).unwrap();
        let xfer_empty = dir.join("xfer-empty-base.bin");
        empty_disk.export_transfer_file(&xfer_empty).unwrap();
        let mut imported_empty =
            VirtualDisk::import_transfer_file(&xfer_empty, Some(&dir)).unwrap();
        imported_empty.assert_invariants();
        let mut z = [0xFFu8; SECTOR_SIZE];
        assert!(imported_empty.read_sectors(0, &mut z));
        assert_eq!(z, [0u8; SECTOR_SIZE]);

        // 4. Corrupting a copy of a base-backed transfer must NOT delete the
        // genuine CoW sidecar needed by the intact transfer (#1132), and a
        // huge bogus header length must fail cleanly without OOM (#1138).
        let live_base = dir.join("live-base.img");
        fs::write(&live_base, vec![0x44u8; BLOCK_SIZE * 4]).unwrap();
        let base_disk = VirtualDisk::open(DiskOptions {
            capacity_bytes: 1024 * 1024,
            base_image: Some(live_base),
            expected_base_hash: None,
            spill_dir: Some(dir.clone()),
        })
        .unwrap();
        let xfer_orig = dir.join("xfer-base-orig.bin");
        base_disk.export_transfer_file(&xfer_orig).unwrap();
        let orig_bytes = fs::read(&xfer_orig).unwrap();
        let mut bad_digest = orig_bytes.clone();
        *bad_digest.last_mut().unwrap() ^= 0x01;
        let xfer_bad_copy = dir.join("xfer-base-bad-digest.bin");
        fs::write(&xfer_bad_copy, &bad_digest).unwrap();
        assert!(
            VirtualDisk::import_transfer_file(&xfer_bad_copy, Some(&dir)).is_err(),
            "damaged digest copy must fail without deleting genuine sidecar"
        );
        // Huge header length prefix must fail cleanly (#1138).
        let mut huge_hdr = orig_bytes.clone();
        huge_hdr[12..20].copy_from_slice(&u64::MAX.to_le_bytes());
        let xfer_huge = dir.join("xfer-huge-hdr.bin");
        fs::write(&xfer_huge, &huge_hdr).unwrap();
        assert!(
            VirtualDisk::import_transfer_file(&xfer_huge, Some(&dir)).is_err(),
            "huge bogus header length must return Err"
        );
        // Intact original transfer still succeeds with its sidecar intact!
        let mut imported_base =
            VirtualDisk::import_transfer_file(&xfer_orig, Some(&dir)).unwrap();
        imported_base.assert_invariants();
        let mut b = [0u8; SECTOR_SIZE];
        assert!(imported_base.read_sectors(0, &mut b));
        assert_eq!(b, [0x44u8; SECTOR_SIZE]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_to_pages_rejects_short_put_all() {
        struct ShortPages;
        impl Pages for ShortPages {
            fn put_all(&mut self, pages: &[&[u8]]) -> Result<Vec<[u8; 32]>> {
                Ok(vec![[1u8; 32]; pages.len().saturating_sub(1)])
            }
            fn get(&self, _hash: &[u8; 32], _out: &mut [u8]) -> Result<()> {
                bail!("unused")
            }
        }

        let mut disk = VirtualDisk::new(2);
        assert!(disk.write_sectors(0, &[0x11u8; BLOCK_SIZE], true));
        assert!(disk.write_sectors(8, &[0x22u8; BLOCK_SIZE], true));
        let mut short = ShortPages;
        assert!(
            disk.snapshot_to_pages(&mut short).is_err(),
            "committed batch must reject short put_all hash count (#1162)"
        );

        let mut dirty_only = VirtualDisk::new(2);
        assert!(dirty_only.write_sectors(0, &[0x33u8; BLOCK_SIZE], false));
        assert!(dirty_only.write_sectors(8, &[0x44u8; BLOCK_SIZE], false));
        assert!(
            dirty_only.snapshot_to_pages(&mut short).is_err(),
            "dirty batch must reject short put_all hash count (#1162)"
        );
    }

    #[test]
    fn streamed_transfer_handles_multi_chunk_mappings_and_public_dir_hash_check() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "rewind-stream-xfer-{}-{}",
            std::process::id(),
            NEXT_DISK_OWNER_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        // 1. Multi-chunk mapping table (> XFER_STREAM_CHUNK_RECORDS) on a 16 GiB
        // virtual capacity with a small base image (#1158).
        let base_path = dir.join("base.img");
        fs::write(&base_path, vec![0x77u8; BLOCK_SIZE * 2]).unwrap();
        let mut disk = VirtualDisk::open(DiskOptions {
            capacity_bytes: 16 * 1024 * 1024 * 1024,
            base_image: Some(base_path),
            expected_base_hash: None,
            spill_dir: Some(dir.clone()),
        })
        .unwrap();
        let zero_block = [0u8; BLOCK_SIZE];
        let count = (XFER_STREAM_CHUNK_RECORDS as u64) + 512;
        for blk in 0..count {
            assert!(disk.write_sectors(blk * 8, &zero_block, true));
        }
        assert!(disk.write_sectors(count * 8, &[0x9Au8; BLOCK_SIZE], true));
        assert!(disk.write_sectors((count + 1) * 8, &[0x5Bu8; SECTOR_SIZE], false));

        // Put transfer file in a non-private `0o755` directory to exercise the
        // full-content hash check path on ClonedFile (#1167).
        let public_dir = dir.join("public-xfer");
        fs::create_dir_all(&public_dir).unwrap();
        fs::set_permissions(&public_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let xfer = public_dir.join("large-map.bin");
        disk.export_transfer_file(&xfer).unwrap();

        let mut imported = VirtualDisk::import_transfer_file(&xfer, Some(&dir)).unwrap();
        imported.assert_invariants();
        assert_eq!(imported.capacity_bytes(), 16 * 1024 * 1024 * 1024);
        assert_eq!(imported.committed.len(), count + 1);
        let mut buf = [0u8; BLOCK_SIZE];
        assert!(imported.read_sectors(0, &mut buf));
        assert_eq!(buf, [0u8; BLOCK_SIZE]);
        assert!(imported.read_sectors(count * 8, &mut buf));
        assert_eq!(buf, [0x9Au8; BLOCK_SIZE]);
        let mut sec = [0u8; SECTOR_SIZE];
        assert!(imported.read_sectors((count + 1) * 8, &mut sec));
        assert_eq!(sec, [0x5Bu8; SECTOR_SIZE]);

        // 2. DiskSnapshot with `base_image` but missing `base_image_hash` (or
        // vice versa) must be rejected on restore (#1207).
        let mut pages = MemPages::default();
        let snap = disk.snapshot_to_pages(&mut pages).unwrap();
        let mut missing_hash = snap.clone();
        missing_hash.base_image_hash = None;
        assert!(
            VirtualDisk::from_snapshot(&missing_hash, &pages, Some(&dir)).is_err(),
            "DiskSnapshot with base_image and no base_image_hash must fail"
        );
        let mut missing_path = snap;
        missing_path.base_image = None;
        assert!(
            VirtualDisk::from_snapshot(&missing_path, &pages, Some(&dir)).is_err(),
            "DiskSnapshot with base_image_hash and no base_image must fail"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rolling_checkpoints_do_not_grow_backing_file() {
        // 1. Tail-empty rolling checkpoints (repro for #1214): 64 cycles of
        // writing 1 MiB, zeroing 1 MiB, dropping old checkpoint, taking new one.
        let mut disk = VirtualDisk::new(1);
        let one_mib = vec![0xA5u8; 1024 * 1024];
        let zeros = vec![0u8; 1024 * 1024];
        let mut cp = Some(disk.checkpoint());
        for _ in 0..64 {
            assert!(disk.write_sectors(0, &one_mib, true));
            assert!(disk.write_sectors(0, &zeros, true));
            drop(cp.take());
            cp = Some(disk.checkpoint());
            assert_eq!(disk.backing_file_bytes(), 0);
            assert_eq!(disk.backing.file.metadata().unwrap().len(), 0);
            disk.assert_invariants();
        }
        drop(cp);

        // 2. Fragmented rolling checkpoints: keep the final 4 KiB block pinned
        // at the tail while repeatedly overwriting and zeroing blocks 0..255
        // and replacing the checkpoint. Backing size must remain bounded (#1214).
        let mut frag = VirtualDisk::new(1);
        let tail_sec = 255 * SECTORS_PER_BLOCK;
        let front_bytes = vec![0x3Cu8; 255 * BLOCK_SIZE];
        let front_zeros = vec![0u8; 255 * BLOCK_SIZE];
        assert!(frag.write_sectors(0, &front_bytes, true));
        assert!(frag.write_sectors(tail_sec, &[0x7Eu8; BLOCK_SIZE], true));
        assert!(frag.write_sectors(0, &front_zeros, true));
        let mut frag_cp = Some(frag.checkpoint());
        for cycle in 0u8..16 {
            let pat = vec![cycle.wrapping_add(1); 255 * BLOCK_SIZE];
            assert!(frag.write_sectors(0, &pat, true));
            assert!(frag.write_sectors(0, &front_zeros, true));
            drop(frag_cp.take());
            frag_cp = Some(frag.checkpoint());
            assert!(
                frag.backing_file_bytes() <= 2 * 1024 * 1024,
                "cycle {cycle}: fragmented rolling checkpoint leaked backing space ({} bytes)",
                frag.backing_file_bytes()
            );
            frag.assert_invariants();
        }
        let mut tail_out = [0u8; BLOCK_SIZE];
        assert!(frag.read_sectors(tail_sec, &mut tail_out));
        assert_eq!(tail_out, [0x7Eu8; BLOCK_SIZE]);
    }

    #[test]
    fn on_power_loss_propagates_host_io_error_without_mutating_state() {
        let dir = std::env::temp_dir().join(format!(
            "rewind-crash-ioerr-{}-{}",
            std::process::id(),
            NEXT_DISK_OWNER_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        let mut disk = VirtualDisk::new(1);
        disk.rng_state = 7;
        disk.set_faults(DiskFaultConfig {
            partial_flush_on_crash_ppm: 1_000_000,
            ..DiskFaultConfig::default()
        });
        assert!(disk.write_sectors(0, &[0x64u8; SECTOR_SIZE], false));
        let pre_stats = disk.stats();
        let pre_rng = disk.rng_state;

        // Swap the backing fd with a read-only copy so `on_power_loss` reads
        // the dirty block cleanly and fails on the persistence `pwrite` (#1215).
        let ro_path = dir.join("ro-backing.bin");
        let mut snap_bytes = vec![0u8; disk.log_len as usize];
        disk.backing.file.read_exact_at(&mut snap_bytes, 0).unwrap();
        fs::write(&ro_path, &snap_bytes).unwrap();
        let ro_file = File::open(&ro_path).unwrap();
        let orig_backing = Arc::clone(&disk.backing);
        disk.backing = Arc::new(BackingFile {
            owner_id: orig_backing.owner_id,
            file: ro_file,
            pins: Mutex::new(HashMap::new()),
            next_pin_id: AtomicU64::new(1),
            pin_count: AtomicUsize::new(0),
            max_pin: AtomicU64::new(0),
        });

        assert!(
            disk.on_power_loss().is_err(),
            "host write failure during crash persistence must return Err (#1215)"
        );
        assert_eq!(disk.stats(), pre_stats);
        assert_eq!(disk.rng_state, pre_rng);
        let mut sec = [0u8; SECTOR_SIZE];
        assert!(disk.read_sectors(0, &mut sec));
        assert_eq!(sec, [0x64u8; SECTOR_SIZE]);
        disk.assert_invariants();

        // Restoring the writable backing allows retry to persist `0x64` deterministically.
        disk.backing = orig_backing;
        assert_eq!(disk.on_power_loss().unwrap(), 0);
        assert_eq!(disk.stats().partial_flushed_on_crash, 1);
        assert_eq!(disk.stats().dirty_dropped_on_crash, 0);
        assert!(disk.read_sectors(0, &mut sec));
        assert_eq!(sec, [0x64u8; SECTOR_SIZE]);
        disk.assert_invariants();

        let _ = fs::remove_dir_all(&dir);
    }
}
