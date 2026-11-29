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

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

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
    /// Optional host directory for the unlinked CoW backing file (defaults to
    /// `REWIND_DISK_DIR`, `$REWIND_HOME/tmp/disks`, or `$XDG_DATA_HOME/rewind/tmp/disks`).
    pub spill_dir: Option<PathBuf>,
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

type FileHashCacheKey = (PathBuf, u64, u64, u64, i64, i64);

fn file_hash_cache() -> &'static Mutex<HashMap<FileHashCacheKey, [u8; 32]>> {
    static CACHE: OnceLock<Mutex<HashMap<FileHashCacheKey, [u8; 32]>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Computes the streaming BLAKE3 content hash of `path`, cached in-process by
/// `(canonical_path, dev, ino, len, mtime_sec, mtime_nsec)` so repeated opens
/// of an unchanged multi-GiB base image pay zero re-hash cost.
pub fn hash_file_cached(path: &Path) -> Result<[u8; 32]> {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let file = File::open(&canonical)
        .with_context(|| format!("opening file for BLAKE3 hash {}", canonical.display()))?;
    hash_open_file_cached(&canonical, &file)
}

fn hash_open_file_cached(canonical: &Path, file: &File) -> Result<[u8; 32]> {
    let meta = file
        .metadata()
        .with_context(|| format!("stat disk base image {}", canonical.display()))?;
    let key: FileHashCacheKey = (
        canonical.to_path_buf(),
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
    );
    if let Ok(cache) = file_hash_cache().lock()
        && let Some(&h) = cache.get(&key)
    {
        return Ok(h);
    }
    let mut reader = File::open(canonical)
        .with_context(|| format!("opening disk base image {} for hashing", canonical.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("hashing disk base image {}", canonical.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let hash = *hasher.finalize().as_bytes();
    if let Ok(mut cache) = file_hash_cache().lock() {
        cache.insert(key, hash);
    }
    Ok(hash)
}

#[derive(Debug)]
struct BaseDisk {
    path: PathBuf,
    file: File,
    len: u64,
    hash: [u8; 32],
}

impl BaseDisk {
    fn open(path: &Path) -> Result<Arc<Self>> {
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let file = File::open(&canonical)
            .with_context(|| format!("opening read-only disk base image {}", canonical.display()))?;
        let len = file
            .metadata()
            .with_context(|| format!("stat disk base image {}", canonical.display()))?
            .len();
        let hash = hash_open_file_cached(&canonical, &file)?;
        Ok(Arc::new(Self {
            path: canonical,
            file,
            len,
            hash,
        }))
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

    fn read_block(&self, blk_idx: u64, out: &mut [u8; BLOCK_SIZE]) -> Result<()> {
        self.read_range(blk_idx.saturating_mul(BLOCK_SIZE as u64), out)
    }
}

/// One generation of unlinked host backing storage, shared via [`Arc`] between
/// a [`VirtualDisk`] and all [`DiskCheckpoint`]s taken against that generation.
#[derive(Debug)]
struct BackingFile {
    file: File,
    pins: Mutex<Vec<Weak<u64>>>,
}

impl BackingFile {
    fn create(explicit_dir: Option<&Path>) -> Result<Arc<Self>> {
        let file = create_unlinked_backing_file(explicit_dir)?;
        Ok(Arc::new(Self {
            file,
            pins: Mutex::new(Vec::new()),
        }))
    }

    fn add_pin(&self, pin: &Arc<u64>) {
        if let Ok(mut pins) = self.pins.lock() {
            pins.push(Arc::downgrade(pin));
        }
    }

    fn max_live_pin(&self) -> u64 {
        let Ok(mut pins) = self.pins.lock() else {
            return 0;
        };
        let mut max_pin = 0u64;
        pins.retain(|w| {
            if let Some(a) = w.upgrade() {
                max_pin = max_pin.max(*a);
                true
            } else {
                false
            }
        });
        max_pin
    }
}

/// O(1)-bytes copy-on-write checkpoint of a [`VirtualDisk`].
///
/// Shares unmodified 4 MiB L2 block-table leaves and its backing-file
/// generation via [`Arc`], holding a pin on `log_len` so slots needed by this
/// checkpoint are never overwritten or truncated while it stays alive.
#[derive(Clone, Debug)]
pub struct DiskCheckpoint {
    capacity_bytes: u64,
    base: Option<Arc<BaseDisk>>,
    backing: Arc<BackingFile>,
    committed: BlockMap,
    dirty: BTreeMap<u64, DirtyBlock>,
    dirty_sector_count: u64,
    log_len: u64,
    _pin: Arc<u64>,
    stats: DiskStats,
    faults: DiskFaultConfig,
    rng_state: u64,
}

/// File-backed, sparse, deterministic virtual block device with volatile
/// write-cache power-loss semantics, optional read-only base image,
/// deterministic fault injection, and copy-on-write checkpoints.
#[derive(Debug)]
pub struct VirtualDisk {
    capacity_bytes: u64,
    spill_dir: Option<PathBuf>,
    base: Option<Arc<BaseDisk>>,
    backing: Arc<BackingFile>,
    log_len: u64,
    pinned_len: u64,
    /// Immediately reusable slots (`>= pinned_len`) unreferenced by live state or checkpoints.
    free_slots: Vec<u64>,
    /// Unreferenced slots `< pinned_len` waiting for older checkpoints to drop before reuse.
    deferred_free_slots: Vec<u64>,
    /// Durable storage (4 KiB sparse CoW blocks), survives `on_power_loss()`.
    committed: BlockMap,
    /// Volatile write cache (stored in `backing`), dropped/partially flushed on `on_power_loss()`.
    dirty: BTreeMap<u64, DirtyBlock>,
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

impl VirtualDisk {
    /// Creates an empty (all-zero) file-backed virtual disk of `size_mib` MiB.
    pub fn new(size_mib: u64) -> VirtualDisk {
        Self::open(DiskOptions {
            capacity_bytes: size_mib.max(1).saturating_mul(1024 * 1024),
            base_image: None,
            spill_dir: None,
        })
        .expect("creating virtual disk backing file")
    }

    /// Creates a file-backed virtual disk with explicit capacity, optional
    /// read-only base image, and optional spill directory.
    pub fn open(opts: DiskOptions) -> Result<VirtualDisk> {
        let base = match &opts.base_image {
            Some(path) => Some(BaseDisk::open(path)?),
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
        let backing = BackingFile::create(opts.spill_dir.as_deref())?;
        Ok(VirtualDisk {
            capacity_bytes,
            spill_dir: opts.spill_dir,
            base,
            backing,
            log_len: 0,
            pinned_len: 0,
            free_slots: Vec::new(),
            deferred_free_slots: Vec::new(),
            committed: BlockMap::default(),
            dirty: BTreeMap::new(),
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
    /// `disk_image`, `disk_dir`). Returns `Ok(None)` when neither `disk_mib`
    /// nor `disk_image` is configured.
    pub fn from_config(
        disk_mib: Option<u64>,
        disk_image: Option<&Path>,
        disk_dir: Option<&Path>,
    ) -> Result<Option<VirtualDisk>> {
        if disk_mib.is_none() && disk_image.is_none() {
            return Ok(None);
        }
        let capacity_bytes = disk_mib.map_or(0, |m| m.max(1).saturating_mul(1024 * 1024));
        Ok(Some(Self::open(DiskOptions {
            capacity_bytes,
            base_image: disk_image.map(Path::to_path_buf),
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

    #[inline]
    fn maybe_refresh_pinned_len(&mut self) {
        if self.pinned_len > 0 {
            self.refresh_pinned_len();
        }
    }

    #[inline]
    fn alloc_slot(&mut self) -> u64 {
        self.maybe_refresh_pinned_len();
        if let Some(slot) = self.free_slots.pop() {
            debug_assert!(slot >= self.pinned_len);
            return slot;
        }
        let slot = self.log_len;
        self.log_len += BLOCK_SIZE as u64;
        slot
    }

    fn release_unused_slot(&mut self, slot: u64) {
        if slot + BLOCK_SIZE as u64 == self.log_len && slot >= self.pinned_len {
            self.log_len = slot;
        } else {
            self.recycle_slot(slot);
        }
    }

    #[inline]
    fn recycle_slot(&mut self, slot: u64) {
        if slot >= self.pinned_len {
            self.free_slots.push(slot);
        } else {
            self.deferred_free_slots.push(slot);
        }
    }

    fn refresh_pinned_len(&mut self) {
        let new_pinned = self.backing.max_live_pin();
        self.pinned_len = new_pinned;
        if !self.deferred_free_slots.is_empty() {
            let mut still_deferred = Vec::new();
            for slot in self.deferred_free_slots.drain(..) {
                if slot >= new_pinned {
                    self.free_slots.push(slot);
                } else {
                    still_deferred.push(slot);
                }
            }
            self.deferred_free_slots = still_deferred;
        }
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

    fn read_committed_block(&self, blk_idx: u64, out: &mut [u8; BLOCK_SIZE]) -> Result<()> {
        match self.committed.get(blk_idx) {
            BlockEntry::Slot(slot) => self.read_backing_block(slot, out),
            BlockEntry::ExplicitZero => {
                out.fill(0);
                Ok(())
            }
            BlockEntry::Unmapped => match &self.base {
                Some(base) => base.read_block(blk_idx, out),
                None => {
                    out.fill(0);
                    Ok(())
                }
            },
        }
    }

    fn read_effective_block(&self, blk_idx: u64, out: &mut [u8; BLOCK_SIZE]) -> Result<()> {
        match self.dirty.get(&blk_idx) {
            Some(&DirtyBlock::Full { slot }) => self.read_backing_block(slot, out),
            Some(&DirtyBlock::FullZero) => {
                out.fill(0);
                Ok(())
            }
            Some(&DirtyBlock::Partial { slot, mask }) => {
                self.read_committed_block(blk_idx, out)?;
                let mut dblk = [0u8; BLOCK_SIZE];
                self.read_backing_block(slot, &mut dblk)?;
                for sub in 0..8usize {
                    if (mask & (1u8 << sub)) != 0 {
                        let off = sub * SECTOR_SIZE;
                        out[off..off + SECTOR_SIZE].copy_from_slice(&dblk[off..off + SECTOR_SIZE]);
                    }
                }
                Ok(())
            }
            None => self.read_committed_block(blk_idx, out),
        }
    }

    fn commit_block_bytes(&mut self, blk_idx: u64, data: &[u8; BLOCK_SIZE]) -> Result<()> {
        self.maybe_refresh_pinned_len();
        if is_all_zero(data) {
            let entry = if self.base.is_some() {
                BlockEntry::ExplicitZero
            } else {
                BlockEntry::Unmapped
            };
            if let BlockEntry::Slot(old) = self.committed.set(blk_idx, entry) {
                self.recycle_slot(old);
            }
            return Ok(());
        }
        // Fast path: if this block already owns an unpinned committed slot,
        // overwrite it in place to avoid freelist churn.
        if let BlockEntry::Slot(existing) = self.committed.get(blk_idx)
            && existing >= self.pinned_len
        {
            self.write_backing_block(existing, data)?;
            return Ok(());
        }
        let slot = self.alloc_slot();
        if let Err(e) = self.write_backing_block(slot, data) {
            self.release_unused_slot(slot);
            return Err(e);
        }
        if let BlockEntry::Slot(old) = self.committed.set(blk_idx, BlockEntry::Slot(slot)) {
            self.recycle_slot(old);
        }
        Ok(())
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
                    self.read_effective_block(blk, &mut tmp)?;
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
        let mut tmp = [0u8; BLOCK_SIZE];
        while done < total_sectors {
            let cur = sector + done;
            let blk = cur / SECTORS_PER_BLOCK;
            let sub = (cur % SECTORS_PER_BLOCK) as usize;
            let take = ((SECTORS_PER_BLOCK as usize) - sub).min((total_sectors - done) as usize);
            self.read_effective_block(blk, &mut tmp)?;
            let src_off = sub * SECTOR_SIZE;
            let dst_off = (done as usize) * SECTOR_SIZE;
            let byte_len = take * SECTOR_SIZE;
            out[dst_off..dst_off + byte_len].copy_from_slice(&tmp[src_off..src_off + byte_len]);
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
        if let Some(old) = self.dirty.insert(blk_idx, new_entry) {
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
        if let Some(old) = self.dirty.remove(&blk_idx) {
            self.dirty_sector_count -= old.sector_count();
            if let Some(old_slot) = old.slot() {
                self.recycle_slot(old_slot);
            }
        }
    }

    fn write_aligned_blocks(&mut self, start_blk: u64, data: &[u8], fua: bool) -> Result<()> {
        self.maybe_refresh_pinned_len();
        let num_blocks = data.len() / BLOCK_SIZE;

        // Fast contiguous append path when no recycled slots are pending and
        // we are not overwriting an existing unpinned single-block FUA slot:
        // write contiguous non-zero runs in a single `pwrite` syscall (up to 1 MiB).
        if self.free_slots.is_empty() && !(fua && num_blocks == 1) {
            let mut i = 0usize;
            while i < num_blocks {
                let slice = &data[i * BLOCK_SIZE..(i + 1) * BLOCK_SIZE];
                let blk = start_blk + i as u64;
                if is_all_zero(slice) {
                    if fua {
                        let entry = if self.base.is_some() {
                            BlockEntry::ExplicitZero
                        } else {
                            BlockEntry::Unmapped
                        };
                        if let BlockEntry::Slot(old) = self.committed.set(blk, entry) {
                            self.recycle_slot(old);
                        }
                        self.remove_dirty_entry(blk);
                    } else {
                        self.set_dirty_entry(blk, DirtyBlock::FullZero);
                    }
                    i += 1;
                    continue;
                }
                // Count contiguous non-zero blocks to write in one syscall.
                let mut run = 1usize;
                while i + run < num_blocks
                    && !is_all_zero(&data[(i + run) * BLOCK_SIZE..(i + run + 1) * BLOCK_SIZE])
                {
                    run += 1;
                }
                let run_off = self.log_len;
                let run_bytes = run * BLOCK_SIZE;
                self.backing
                    .file
                    .write_all_at(&data[i * BLOCK_SIZE..i * BLOCK_SIZE + run_bytes], run_off)
                    .with_context(|| {
                        format!("coalesced backing write of {run_bytes}B at offset {run_off}")
                    })?;
                self.log_len += run_bytes as u64;
                for k in 0..run {
                    let b = start_blk + (i + k) as u64;
                    let slot = run_off + (k as u64) * BLOCK_SIZE as u64;
                    if fua {
                        if let BlockEntry::Slot(old) =
                            self.committed.set(b, BlockEntry::Slot(slot))
                        {
                            self.recycle_slot(old);
                        }
                        self.remove_dirty_entry(b);
                    } else {
                        self.set_dirty_entry(b, DirtyBlock::Full { slot });
                    }
                }
                i += run;
            }
            return Ok(());
        }

        // Steady-state freelist / in-place reuse path: recycle unpinned slots so
        // heavy overwrites stay bounded to the live dataset size.
        for i in 0..num_blocks {
            let blk = start_blk + i as u64;
            let slice: &[u8; BLOCK_SIZE] = data[i * BLOCK_SIZE..(i + 1) * BLOCK_SIZE]
                .try_into()
                .expect("4 KiB block");
            if fua {
                // Commit durable replacement BEFORE removing buffered entry so a
                // failed backing write never discards an earlier acknowledged write.
                self.commit_block_bytes(blk, slice)?;
                self.remove_dirty_entry(blk);
            } else if is_all_zero(slice) {
                self.set_dirty_entry(blk, DirtyBlock::FullZero);
            } else if let Some(&DirtyBlock::Full { slot }) = self.dirty.get(&blk)
                && slot >= self.pinned_len
            {
                self.write_backing_block(slot, slice)?;
            } else {
                let slot = self.alloc_slot();
                if let Err(e) = self.write_backing_block(slot, slice) {
                    self.release_unused_slot(slot);
                    return Err(e);
                }
                self.set_dirty_entry(blk, DirtyBlock::Full { slot });
            }
        }
        Ok(())
    }

    fn write_unaligned_sectors(&mut self, sector: u64, data: &[u8], fua: bool) -> Result<()> {
        self.maybe_refresh_pinned_len();
        let total_sectors = (data.len() / SECTOR_SIZE) as u64;
        let mut done = 0u64;
        while done < total_sectors {
            let cur = sector + done;
            let blk = cur / SECTORS_PER_BLOCK;
            let sub = (cur % SECTORS_PER_BLOCK) as usize;
            let take = ((SECTORS_PER_BLOCK as usize) - sub).min((total_sectors - done) as usize);
            let src_off = (done as usize) * SECTOR_SIZE;
            let byte_len = take * SECTOR_SIZE;
            let chunk = &data[src_off..src_off + byte_len];

            if sub == 0 && take == SECTORS_PER_BLOCK as usize {
                self.write_aligned_blocks(blk, chunk, fua)?;
                done += take as u64;
                continue;
            }

            let mut write_mask = 0u8;
            for k in 0..take {
                write_mask |= 1u8 << (sub + k);
            }

            if fua {
                // FUA writes go straight to durable `committed` and supersede
                // any dirty sectors overlapping `write_mask`.
                let mut cblk = [0u8; BLOCK_SIZE];
                self.read_committed_block(blk, &mut cblk)?;
                cblk[sub * SECTOR_SIZE..sub * SECTOR_SIZE + byte_len].copy_from_slice(chunk);
                self.commit_block_bytes(blk, &cblk)?;

                if let Some(&existing_dirty) = self.dirty.get(&blk) {
                    let old_mask = match existing_dirty {
                        DirtyBlock::Full { .. } | DirtyBlock::FullZero => 0xFF,
                        DirtyBlock::Partial { mask, .. } => mask,
                    };
                    let remaining_mask = old_mask & !write_mask;
                    if remaining_mask == 0 {
                        self.remove_dirty_entry(blk);
                    } else {
                        match existing_dirty {
                            DirtyBlock::Full { slot } => {
                                self.set_dirty_entry(
                                    blk,
                                    DirtyBlock::Partial {
                                        slot,
                                        mask: remaining_mask,
                                    },
                                );
                            }
                            DirtyBlock::FullZero => {
                                let new_slot = self.alloc_slot();
                                self.write_backing_block(new_slot, &[0u8; BLOCK_SIZE])?;
                                self.set_dirty_entry(
                                    blk,
                                    DirtyBlock::Partial {
                                        slot: new_slot,
                                        mask: remaining_mask,
                                    },
                                );
                            }
                            DirtyBlock::Partial { slot, .. } => {
                                self.set_dirty_entry(
                                    blk,
                                    DirtyBlock::Partial {
                                        slot,
                                        mask: remaining_mask,
                                    },
                                );
                            }
                        }
                    }
                }
            } else {
                // Normal buffered write into volatile `dirty`.
                let existing = self.dirty.get(&blk).copied();
                match existing {
                    Some(DirtyBlock::Full { slot }) if slot >= self.pinned_len => {
                        self.backing
                            .file
                            .write_all_at(chunk, slot + (sub * SECTOR_SIZE) as u64)
                            .with_context(|| format!("updating dirty block at {slot}"))?;
                    }
                    Some(DirtyBlock::Partial { slot, mask }) if slot >= self.pinned_len => {
                        self.backing
                            .file
                            .write_all_at(chunk, slot + (sub * SECTOR_SIZE) as u64)
                            .with_context(|| format!("updating partial dirty block at {slot}"))?;
                        let new_mask = mask | write_mask;
                        let updated = if new_mask == 0xFF {
                            DirtyBlock::Full { slot }
                        } else {
                            DirtyBlock::Partial {
                                slot,
                                mask: new_mask,
                            }
                        };
                        self.set_dirty_entry(blk, updated);
                    }
                    Some(DirtyBlock::Full { slot: old_slot }) => {
                        // Pinned slot: CoW to a fresh slot.
                        let mut buf = [0u8; BLOCK_SIZE];
                        self.read_backing_block(old_slot, &mut buf)?;
                        buf[sub * SECTOR_SIZE..sub * SECTOR_SIZE + byte_len]
                            .copy_from_slice(chunk);
                        let new_slot = self.alloc_slot();
                        self.write_backing_block(new_slot, &buf)?;
                        self.set_dirty_entry(blk, DirtyBlock::Full { slot: new_slot });
                    }
                    Some(DirtyBlock::FullZero) => {
                        let mut buf = [0u8; BLOCK_SIZE];
                        buf[sub * SECTOR_SIZE..sub * SECTOR_SIZE + byte_len]
                            .copy_from_slice(chunk);
                        let new_slot = self.alloc_slot();
                        self.write_backing_block(new_slot, &buf)?;
                        self.set_dirty_entry(blk, DirtyBlock::Full { slot: new_slot });
                    }
                    Some(DirtyBlock::Partial {
                        slot: old_slot,
                        mask,
                    }) => {
                        // Pinned partial slot: CoW to a fresh slot.
                        let mut buf = [0u8; BLOCK_SIZE];
                        self.read_backing_block(old_slot, &mut buf)?;
                        buf[sub * SECTOR_SIZE..sub * SECTOR_SIZE + byte_len]
                            .copy_from_slice(chunk);
                        let new_slot = self.alloc_slot();
                        self.write_backing_block(new_slot, &buf)?;
                        let new_mask = mask | write_mask;
                        let updated = if new_mask == 0xFF {
                            DirtyBlock::Full { slot: new_slot }
                        } else {
                            DirtyBlock::Partial {
                                slot: new_slot,
                                mask: new_mask,
                            }
                        };
                        self.set_dirty_entry(blk, updated);
                    }
                    None => {
                        let mut buf = [0u8; BLOCK_SIZE];
                        buf[sub * SECTOR_SIZE..sub * SECTOR_SIZE + byte_len]
                            .copy_from_slice(chunk);
                        let new_slot = self.alloc_slot();
                        self.write_backing_block(new_slot, &buf)?;
                        self.set_dirty_entry(
                            blk,
                            DirtyBlock::Partial {
                                slot: new_slot,
                                mask: write_mask,
                            },
                        );
                    }
                }
            }

            done += take as u64;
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
        self.maybe_refresh_pinned_len();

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
                    return Err(e);
                }
                allocated_slots.push(new_slot);
                BlockEntry::Slot(new_slot)
            };
            prepared_partials.push((blk_idx, entry, dirty_slot));
        }

        // Phase 2: all fallible I/O succeeded — commit atomically in memory.
        let mut partial_iter = prepared_partials.into_iter().peekable();
        let dirty = std::mem::take(&mut self.dirty);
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
    /// Returns the number of volatile sectors dropped without persisting.
    pub fn on_power_loss(&mut self) -> u64 {
        self.maybe_refresh_pinned_len();
        let torn_ppm = self.faults.torn_write_on_crash_ppm.min(1_000_000);
        let partial_ppm = self.faults.partial_flush_on_crash_ppm.min(1_000_000);
        let dirty = std::mem::take(&mut self.dirty);
        let total_dirty = self.dirty_sector_count;
        self.dirty_sector_count = 0;

        if torn_ppm == 0 && partial_ppm == 0 {
            for (_, db) in dirty {
                if let Some(slot) = db.slot() {
                    self.recycle_slot(slot);
                }
            }
            self.stats.dirty_dropped_on_crash += total_dirty;
            self.stats.power_losses += 1;
            return total_dirty;
        }

        let mut dropped = 0u64;
        for (blk_idx, db) in dirty {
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
                    (splitmix64_next(&mut self.rng_state) % 1_000_000) as u32
                } else {
                    u32::MAX
                };
                if roll_torn < torn_ppm {
                    let split =
                        1 + (splitmix64_next(&mut self.rng_state) as usize % (SECTOR_SIZE - 1));
                    *action = (2, split);
                    blk_torn += 1;
                    continue;
                }
                let roll_partial = if partial_ppm > 0 {
                    (splitmix64_next(&mut self.rng_state) % 1_000_000) as u32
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
                let persisted = (|| -> Result<()> {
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
                    self.commit_block_bytes(blk_idx, &cblk)
                })();
                if persisted.is_ok() {
                    self.stats.torn_sectors_on_crash += blk_torn;
                    self.stats.partial_flushed_on_crash += blk_partial;
                    dropped += blk_dropped;
                } else {
                    dropped += blk_torn + blk_partial + blk_dropped;
                }
            } else {
                dropped += blk_dropped;
            }

            if let Some(slot) = db.slot() {
                self.recycle_slot(slot);
            }
        }
        self.stats.dirty_dropped_on_crash += dropped;
        self.stats.power_losses += 1;
        dropped
    }

    /// Injects byte-level corruption directly into durable storage at `offset`,
    /// also updating any overlapping volatile `dirty` sectors without altering
    /// I/O counters or dirty-cache membership (preserving pre-file-backed
    /// fault-injection API semantics).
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
        self.maybe_refresh_pinned_len();

        let mut done = 0usize;
        while done < bytes.len() {
            let pos = offset + done as u64;
            let blk_idx = pos / BLOCK_SIZE as u64;
            let b_off = (pos % BLOCK_SIZE as u64) as usize;
            let take = (BLOCK_SIZE - b_off).min(bytes.len() - done);
            let slice = &bytes[done..done + take];

            // 1. Update durable committed bytes.
            let mut cblk = [0u8; BLOCK_SIZE];
            if self.read_committed_block(blk_idx, &mut cblk).is_err() {
                return false;
            }
            cblk[b_off..b_off + take].copy_from_slice(slice);
            if self.commit_block_bytes(blk_idx, &cblk).is_err() {
                return false;
            }

            // 2. Update any overlapping dirty sectors without changing dirty membership.
            if let Some(&db) = self.dirty.get(&blk_idx) {
                let mask = match db {
                    DirtyBlock::Full { .. } | DirtyBlock::FullZero => 0xFF,
                    DirtyBlock::Partial { mask, .. } => mask,
                };
                let mut dblk = [0u8; BLOCK_SIZE];
                match db {
                    DirtyBlock::Full { slot } | DirtyBlock::Partial { slot, .. } => {
                        if self.read_backing_block(slot, &mut dblk).is_err() {
                            return false;
                        }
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
                    match db {
                        DirtyBlock::Full { slot } | DirtyBlock::Partial { slot, .. }
                            if slot >= self.pinned_len =>
                        {
                            if self.write_backing_block(slot, &dblk).is_err() {
                                return false;
                            }
                        }
                        DirtyBlock::Full { .. } | DirtyBlock::FullZero => {
                            let new_slot = self.alloc_slot();
                            if self.write_backing_block(new_slot, &dblk).is_err() {
                                self.release_unused_slot(new_slot);
                                return false;
                            }
                            self.set_dirty_entry(blk_idx, DirtyBlock::Full { slot: new_slot });
                        }
                        DirtyBlock::Partial { mask, .. } => {
                            let new_slot = self.alloc_slot();
                            if self.write_backing_block(new_slot, &dblk).is_err() {
                                self.release_unused_slot(new_slot);
                                return false;
                            }
                            self.set_dirty_entry(
                                blk_idx,
                                DirtyBlock::Partial {
                                    slot: new_slot,
                                    mask,
                                },
                            );
                        }
                    }
                }
            }

            done += take;
        }
        true
    }

    /// Captures a fast, zero-byte-copy in-memory checkpoint sharing all
    /// unmodified 4 MiB block-table leaves and the backing-file generation via
    /// [`Arc`], pinning the current backing-file length until dropped.
    pub fn checkpoint(&mut self) -> DiskCheckpoint {
        self.refresh_pinned_len();
        let pin = Arc::new(self.log_len);
        self.backing.add_pin(&pin);
        self.pinned_len = self.pinned_len.max(self.log_len);
        // Move any free slots below the new pinned mark into `deferred_free_slots`
        // so they stay protected while this checkpoint lives and return to
        // `free_slots` automatically once checkpoints above them drop.
        if !self.free_slots.is_empty() {
            let mut keep_free = Vec::new();
            for slot in self.free_slots.drain(..) {
                if slot >= self.pinned_len {
                    keep_free.push(slot);
                } else {
                    self.deferred_free_slots.push(slot);
                }
            }
            self.free_slots = keep_free;
        }
        DiskCheckpoint {
            capacity_bytes: self.capacity_bytes,
            base: self.base.clone(),
            backing: Arc::clone(&self.backing),
            committed: self.committed.clone(),
            dirty: self.dirty.clone(),
            dirty_sector_count: self.dirty_sector_count,
            log_len: self.log_len,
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
    pub fn rewind(&mut self, cp: &DiskCheckpoint) {
        let same_gen = Arc::ptr_eq(&self.backing, &cp.backing);
        if !same_gen {
            self.backing = Arc::clone(&cp.backing);
            self.log_len = self
                .backing
                .file
                .metadata()
                .map(|m| m.len())
                .unwrap_or(cp.log_len);
        }
        self.capacity_bytes = cp.capacity_bytes;
        self.base = cp.base.clone();
        self.committed = cp.committed.clone();
        self.dirty = cp.dirty.clone();
        self.dirty_sector_count = cp.dirty_sector_count;
        self.stats = cp.stats;
        self.faults = cp.faults;
        self.rng_state = cp.rng_state;

        self.free_slots.clear();
        self.deferred_free_slots.clear();
        self.pinned_len = self.backing.max_live_pin();
        let target_len = cp.log_len.max(self.pinned_len);
        if self.log_len > target_len {
            let _ = self.backing.file.set_len(target_len);
            self.log_len = target_len;
        }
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
            for (&(blk, mask), hash) in keys.iter().zip(hashes) {
                out.push((blk, mask, hash));
            }
            keys.clear();
            buf.clear();
            Ok(())
        };

        for (&blk_idx, &db) in &self.dirty {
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

    /// Restores committed and volatile disk state from a content-addressed
    /// [`DiskSnapshot`] atomically: stages all reads and writes into a fresh
    /// unlinked backing generation and swaps it in only after every page
    /// succeeds, leaving the live disk untouched on error and keeping prior
    /// [`DiskCheckpoint`]s valid on their own backing generation.
    pub fn restore_from_pages(&mut self, snap: &DiskSnapshot, pages: &dyn Pages) -> Result<()> {
        let base = match &snap.base_image {
            Some(path) => {
                let opened = match &self.base {
                    Some(existing)
                        if existing.path == *path
                            && snap
                                .base_image_hash
                                .is_none_or(|expected| existing.hash == expected) =>
                    {
                        Arc::clone(existing)
                    }
                    _ => BaseDisk::open(path)?,
                };
                if let Some(expected) = snap.base_image_hash
                    && opened.hash != expected
                {
                    bail!(
                        "base disk image {} changed on disk (content hash mismatch; expected {}, got {})",
                        opened.path.display(),
                        blake3::Hash::from(expected).to_hex(),
                        blake3::Hash::from(opened.hash).to_hex()
                    );
                }
                Some(opened)
            }
            None => None,
        };

        let new_backing = BackingFile::create(self.spill_dir.as_deref())?;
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

        // All I/O succeeded — install the new backing generation atomically.
        self.capacity_bytes = snap.capacity_bytes.max(1024 * 1024);
        self.base = base;
        self.backing = new_backing;
        self.log_len = new_log_len;
        self.pinned_len = 0;
        self.free_slots.clear();
        self.deferred_free_slots.clear();
        self.committed = new_committed;
        self.dirty = new_dirty;
        self.dirty_sector_count = new_dirty_sector_count;
        self.stats = snap.stats;
        self.faults = snap.faults;
        self.rng_state = snap.rng_state;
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
        assert_eq!(disk.on_power_loss(), 1);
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
        assert_eq!(restored.on_power_loss(), 1);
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

        let drop1 = d1.on_power_loss();
        let drop2 = d2.on_power_loss();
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

        let mut disk = VirtualDisk::open(DiskOptions {
            capacity_bytes: BLOCK_SIZE as u64 * 4,
            base_image: Some(tmp.clone()),
            spill_dir: None,
        })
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

        let disk = VirtualDisk::open(DiskOptions {
            capacity_bytes: BLOCK_SIZE as u64 * 4,
            base_image: Some(tmp.clone()),
            spill_dir: None,
        })
        .unwrap();
        let mut pages = MemPages::default();
        let snap = disk.snapshot_to_pages(&mut pages).unwrap();
        assert!(snap.base_image_hash.is_some());

        // Mutate the base image on disk.
        fs::write(&tmp, vec![0xBBu8; BLOCK_SIZE * 2]).unwrap();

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
        assert_eq!(disk.on_power_loss(), 1);
        assert!(disk.read_sectors(0, &mut out));
        assert_eq!(&out[510..514], &[0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(out[0], 0x11);
        assert_eq!(out[514], 0x11);
    }
}
