//! Deterministic, crash-consistent paravirtual block device (`rewind-blk` / `/dev/rwd0`).
//!
//! Models a real disk controller with a volatile write cache:
//! - Normal writes (`BLK_OP_WRITE`) land in `dirty` (512-byte sectors) and are
//!   immediately visible to subsequent reads on the same boot.
//! - Flush (`BLK_OP_FLUSH`, triggered by Linux `REQ_OP_FLUSH` / `fsync`) commits
//!   all `dirty` sectors into `committed` (sparse 4 KiB blocks) and clears `dirty`.
//! - FUA writes (`BLK_OP_WRITE_FUA`, triggered by `REQ_FUA`) write directly to
//!   `committed` and remove any stale copy in `dirty`.
//! - Power loss (`VirtualDisk::on_power_loss`, called on `Cluster::crash`) drops
//!   every uncommitted sector in `dirty` while preserving `committed` intact across
//!   the node's reboot.
//!
//! Because `committed` and `dirty` are deterministic `BTreeMap`s stored entirely
//! in memory, disk state snapshots, restores, and cluster forks are bit-for-bit
//! deterministic with zero host filesystem side effects.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

pub const SECTOR_SIZE: usize = 512;
pub const BLOCK_SIZE: usize = 4096;
const SECTORS_PER_BLOCK: u64 = (BLOCK_SIZE / SECTOR_SIZE) as u64;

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
}

/// Serializable point-in-time snapshot of a [`VirtualDisk`], stored inside
/// [`crate::cluster::ClusterNodeKeyframe`] so snapshot/restore/fork preserve
/// exact committed and volatile write-cache state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskSnapshot {
    pub capacity_bytes: u64,
    /// `(block_idx, 4 KiB block bytes)` for all non-zero committed blocks.
    pub committed: Vec<(u64, Vec<u8>)>,
    /// `(sector_idx, 512 B sector bytes)` for all uncommitted volatile sectors.
    pub dirty: Vec<(u64, Vec<u8>)>,
    pub stats: DiskStats,
    #[serde(default)]
    pub faults: DiskFaultConfig,
    #[serde(default)]
    pub rng_state: u64,
}

/// O(1) copy-on-write in-memory checkpoint of a [`VirtualDisk`].
///
/// Shares unmodified 4 KiB committed blocks via [`Arc`] so checkpointing and
/// rewinding a large disk copies zero block data; subsequent writes copy only
/// the modified blocks via [`Arc::make_mut`].
#[derive(Clone, Debug)]
pub struct DiskCheckpoint {
    capacity_bytes: u64,
    committed: BTreeMap<u64, Arc<[u8; BLOCK_SIZE]>>,
    dirty: BTreeMap<u64, [u8; SECTOR_SIZE]>,
    stats: DiskStats,
    faults: DiskFaultConfig,
    rng_state: u64,
}

/// Sparse, deterministic virtual block device with volatile write-cache
/// power-loss semantics, optional deterministic fault injection, and
/// copy-on-write checkpoints.
#[derive(Clone, Debug)]
pub struct VirtualDisk {
    capacity_bytes: u64,
    /// Durable storage (4 KiB sparse CoW blocks), survives `on_power_loss()`.
    committed: BTreeMap<u64, Arc<[u8; BLOCK_SIZE]>>,
    /// Volatile write cache (512-byte sectors), dropped/partially flushed on `on_power_loss()`.
    dirty: BTreeMap<u64, [u8; SECTOR_SIZE]>,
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

impl VirtualDisk {
    /// Creates an empty (all-zero) virtual disk of `size_mib` MiB.
    pub fn new(size_mib: u64) -> VirtualDisk {
        let capacity_bytes = size_mib.max(1).saturating_mul(1024 * 1024);
        VirtualDisk {
            capacity_bytes,
            committed: BTreeMap::new(),
            dirty: BTreeMap::new(),
            stats: DiskStats {
                capacity_bytes,
                ..DiskStats::default()
            },
            faults: DiskFaultConfig::default(),
            rng_state: 0,
        }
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
        let delay_ns = base_us.saturating_add(jitter).saturating_mul(1_000);
        self.stats.total_delay_ns = self.stats.total_delay_ns.saturating_add(delay_ns);
        delay_ns
    }

    /// Rolls the deterministic transient I/O error probability (`io_error_ppm`).
    pub fn should_fail_io(&mut self) -> bool {
        let ppm = self.faults.io_error_ppm.min(1_000_000);
        if ppm == 0 {
            return false;
        }
        let roll = (splitmix64_next(&mut self.rng_state) % 1_000_000) as u32;
        if roll < ppm {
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

    /// Current I/O and durability statistics.
    pub fn stats(&self) -> DiskStats {
        let mut s = self.stats;
        s.committed_blocks = self.committed.len() as u64;
        s.dirty_sectors = self.dirty.len() as u64;
        s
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
        for i in 0..count {
            let s = sector + i;
            let dst = &mut out[(i as usize) * SECTOR_SIZE..((i as usize) + 1) * SECTOR_SIZE];
            if let Some(cached) = self.dirty.get(&s) {
                dst.copy_from_slice(cached);
            } else {
                let blk_idx = s / SECTORS_PER_BLOCK;
                let off = ((s % SECTORS_PER_BLOCK) as usize) * SECTOR_SIZE;
                if let Some(blk) = self.committed.get(&blk_idx) {
                    dst.copy_from_slice(&blk[off..off + SECTOR_SIZE]);
                } else {
                    dst.fill(0);
                }
            }
        }
        self.stats.reads += 1;
        self.stats.bytes_read += out.len() as u64;
        true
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
        for i in 0..count {
            let s = sector + i;
            let src = &data[(i as usize) * SECTOR_SIZE..((i as usize) + 1) * SECTOR_SIZE];
            if fua {
                self.dirty.remove(&s);
                self.commit_sector(s, src);
            } else {
                let mut buf = [0u8; SECTOR_SIZE];
                buf.copy_from_slice(src);
                self.dirty.insert(s, buf);
            }
        }
        self.stats.writes += 1;
        if fua {
            self.stats.fua_writes += 1;
        }
        self.stats.bytes_written += data.len() as u64;
        true
    }

    /// Commits every sector in the volatile write cache (`dirty`) into durable
    /// storage (`committed`), modeling `REQ_OP_FLUSH` / `SYNCHRONIZE CACHE`.
    pub fn flush(&mut self) {
        let dirty = std::mem::take(&mut self.dirty);
        for (sector, bytes) in dirty {
            self.commit_sector(sector, &bytes);
        }
        self.stats.flushes += 1;
    }

    /// Simulates sudden power loss on the volatile write cache (`dirty`):
    /// - With default faults (`partial_flush_on_crash_ppm == 0` and
    ///   `torn_write_on_crash_ppm == 0`), discards every uncommitted sector
    ///   while keeping `committed` durable blocks intact.
    /// - With `torn_write_on_crash_ppm > 0` or `partial_flush_on_crash_ppm > 0`,
    ///   deterministically tears or out-of-order commits a subset of volatile
    ///   sectors before discarding the rest.
    ///
    /// Returns the number of volatile sectors dropped without persisting.
    pub fn on_power_loss(&mut self) -> u64 {
        let torn_ppm = self.faults.torn_write_on_crash_ppm.min(1_000_000);
        let partial_ppm = self.faults.partial_flush_on_crash_ppm.min(1_000_000);
        if torn_ppm == 0 && partial_ppm == 0 {
            let dropped = self.dirty.len() as u64;
            self.dirty.clear();
            self.stats.dirty_dropped_on_crash += dropped;
            self.stats.power_losses += 1;
            return dropped;
        }
        let dirty = std::mem::take(&mut self.dirty);
        let mut dropped = 0u64;
        for (sector, new_bytes) in dirty {
            let roll_torn = if torn_ppm > 0 {
                (splitmix64_next(&mut self.rng_state) % 1_000_000) as u32
            } else {
                u32::MAX
            };
            if roll_torn < torn_ppm {
                let split = 1 + (splitmix64_next(&mut self.rng_state) as usize % (SECTOR_SIZE - 1));
                let mut merged = self.read_committed_sector(sector);
                merged[..split].copy_from_slice(&new_bytes[..split]);
                self.commit_sector(sector, &merged);
                self.stats.torn_sectors_on_crash += 1;
                continue;
            }
            let roll_partial = if partial_ppm > 0 {
                (splitmix64_next(&mut self.rng_state) % 1_000_000) as u32
            } else {
                u32::MAX
            };
            if roll_partial < partial_ppm {
                self.commit_sector(sector, &new_bytes);
                self.stats.partial_flushed_on_crash += 1;
            } else {
                dropped += 1;
            }
        }
        self.stats.dirty_dropped_on_crash += dropped;
        self.stats.power_losses += 1;
        dropped
    }

    fn read_committed_sector(&self, sector: u64) -> [u8; SECTOR_SIZE] {
        let blk_idx = sector / SECTORS_PER_BLOCK;
        let off = ((sector % SECTORS_PER_BLOCK) as usize) * SECTOR_SIZE;
        let mut out = [0u8; SECTOR_SIZE];
        if let Some(blk) = self.committed.get(&blk_idx) {
            out.copy_from_slice(&blk[off..off + SECTOR_SIZE]);
        }
        out
    }

    /// Overwrites arbitrary bytes directly in committed storage (e.g. for
    /// deterministic bitflip / torn-sector / corruption injection tests).
    pub fn corrupt_bytes(&mut self, offset: u64, bytes: &[u8]) -> bool {
        let Some(end) = offset.checked_add(bytes.len() as u64) else {
            return false;
        };
        if end > self.capacity_bytes {
            return false;
        }
        for (i, &b) in bytes.iter().enumerate() {
            let pos = offset + i as u64;
            let sector = pos / SECTOR_SIZE as u64;
            let s_off = (pos % SECTOR_SIZE as u64) as usize;
            if let Some(cached) = self.dirty.get_mut(&sector) {
                cached[s_off] = b;
            }
            let blk_idx = pos / BLOCK_SIZE as u64;
            let b_off = (pos % BLOCK_SIZE as u64) as usize;
            let blk = self
                .committed
                .entry(blk_idx)
                .or_insert_with(|| Arc::new([0u8; BLOCK_SIZE]));
            Arc::make_mut(blk)[b_off] = b;
        }
        true
    }

    /// Captures an O(1) copy-on-write in-memory checkpoint sharing all
    /// unmodified 4 KiB committed blocks via [`Arc`].
    pub fn checkpoint(&self) -> DiskCheckpoint {
        DiskCheckpoint {
            capacity_bytes: self.capacity_bytes,
            committed: self.committed.clone(),
            dirty: self.dirty.clone(),
            stats: self.stats(),
            faults: self.faults,
            rng_state: self.rng_state,
        }
    }

    /// Rewinds the disk back to an in-memory [`DiskCheckpoint`] without copying
    /// committed 4 KiB block payloads.
    pub fn rewind(&mut self, cp: &DiskCheckpoint) {
        self.capacity_bytes = cp.capacity_bytes;
        self.committed = cp.committed.clone();
        self.dirty = cp.dirty.clone();
        self.stats = cp.stats;
        self.faults = cp.faults;
        self.rng_state = cp.rng_state;
    }

    /// Captures a serializable deterministic snapshot of both committed and
    /// volatile disk state.
    pub fn snapshot(&self) -> DiskSnapshot {
        DiskSnapshot {
            capacity_bytes: self.capacity_bytes,
            committed: self
                .committed
                .iter()
                .map(|(&k, v)| (k, v.to_vec()))
                .collect(),
            dirty: self.dirty.iter().map(|(&k, v)| (k, v.to_vec())).collect(),
            stats: self.stats(),
            faults: self.faults,
            rng_state: self.rng_state,
        }
    }

    /// Restores committed and volatile disk state from a [`DiskSnapshot`].
    pub fn restore(&mut self, snap: &DiskSnapshot) {
        self.capacity_bytes = snap.capacity_bytes;
        self.committed.clear();
        for (k, v) in &snap.committed {
            if v.len() == BLOCK_SIZE {
                let mut arr = [0u8; BLOCK_SIZE];
                arr.copy_from_slice(v);
                self.committed.insert(*k, Arc::new(arr));
            }
        }
        self.dirty.clear();
        for (k, v) in &snap.dirty {
            if v.len() == SECTOR_SIZE {
                let mut arr = [0u8; SECTOR_SIZE];
                arr.copy_from_slice(v);
                self.dirty.insert(*k, arr);
            }
        }
        self.stats = snap.stats;
        self.faults = snap.faults;
        self.rng_state = snap.rng_state;
    }

    fn commit_sector(&mut self, sector: u64, data: &[u8]) {
        let blk_idx = sector / SECTORS_PER_BLOCK;
        let off = ((sector % SECTORS_PER_BLOCK) as usize) * SECTOR_SIZE;
        let blk = self
            .committed
            .entry(blk_idx)
            .or_insert_with(|| Arc::new([0u8; BLOCK_SIZE]));
        Arc::make_mut(blk)[off..off + SECTOR_SIZE].copy_from_slice(data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_loss_drops_unflushed_writes_and_preserves_flushed_writes() {
        let mut disk = VirtualDisk::new(4);
        let a = [0xAAu8; SECTOR_SIZE];
        let b = [0xBBu8; SECTOR_SIZE];
        let c = [0xCCu8; SECTOR_SIZE];

        // Sector 0: written + flushed (durable).
        assert!(disk.write_sectors(0, &a, false));
        disk.flush();

        // Sector 1: written WITHOUT flush (volatile).
        assert!(disk.write_sectors(1, &b, false));

        // Sector 2: written with FUA (immediately durable).
        assert!(disk.write_sectors(2, &c, true));

        // Before power loss, all three sectors read back as written.
        let mut buf = [0u8; SECTOR_SIZE * 3];
        assert!(disk.read_sectors(0, &mut buf));
        assert_eq!(&buf[0..512], &a);
        assert_eq!(&buf[512..1024], &b);
        assert_eq!(&buf[1024..1536], &c);

        // Simulate power loss: only volatile sector 1 is lost.
        assert_eq!(disk.on_power_loss(), 1);

        let mut after = [0u8; SECTOR_SIZE * 3];
        assert!(disk.read_sectors(0, &mut after));
        assert_eq!(&after[0..512], &a);
        assert_eq!(&after[512..1024], &[0u8; SECTOR_SIZE]);
        assert_eq!(&after[1024..1536], &c);

        let stats = disk.stats();
        assert_eq!(stats.flushes, 1);
        assert_eq!(stats.fua_writes, 1);
        assert_eq!(stats.dirty_dropped_on_crash, 1);
        assert_eq!(stats.power_losses, 1);
    }

    #[test]
    fn snapshot_restore_round_trips_committed_and_dirty() {
        let mut disk = VirtualDisk::new(2);
        let a = [0x11u8; SECTOR_SIZE];
        let b = [0x22u8; SECTOR_SIZE];
        assert!(disk.write_sectors(4, &a, true));
        assert!(disk.write_sectors(5, &b, false));
        let snap = disk.snapshot();

        disk.on_power_loss();
        let mut out = [0u8; SECTOR_SIZE];
        assert!(disk.read_sectors(5, &mut out));
        assert_eq!(out, [0u8; SECTOR_SIZE]);

        disk.restore(&snap);
        assert!(disk.read_sectors(4, &mut out));
        assert_eq!(out, a);
        assert!(disk.read_sectors(5, &mut out));
        assert_eq!(out, b);
    }

    #[test]
    fn checkpoint_shares_unmodified_blocks_and_rewinds_cow() {
        let mut disk = VirtualDisk::new(4);
        let blk0 = [0xAAu8; SECTOR_SIZE];
        let blk1 = [0xBBu8; SECTOR_SIZE];
        assert!(disk.write_sectors(0, &blk0, true));
        assert!(disk.write_sectors(8, &blk1, true));
        let cp = disk.checkpoint();

        // Block 0 and block 1 are shared via Arc right after checkpoint.
        assert!(Arc::ptr_eq(&disk.committed[&0], &cp.committed[&0]));
        assert!(Arc::ptr_eq(&disk.committed[&1], &cp.committed[&1]));

        // Mutate block 1 only; block 0 remains shared, block 1 copies on write.
        let mut_blk1 = [0xCCu8; SECTOR_SIZE];
        assert!(disk.write_sectors(8, &mut_blk1, true));
        assert!(Arc::ptr_eq(&disk.committed[&0], &cp.committed[&0]));
        assert!(!Arc::ptr_eq(&disk.committed[&1], &cp.committed[&1]));

        // Rewind restores original block 1 and shares Arc again.
        disk.rewind(&cp);
        assert!(Arc::ptr_eq(&disk.committed[&1], &cp.committed[&1]));
        let mut out = [0u8; SECTOR_SIZE];
        assert!(disk.read_sectors(8, &mut out));
        assert_eq!(out, blk1);
    }

    #[test]
    fn disk_fault_injection_partial_flush_torn_write_latency_and_eio_are_deterministic() {
        let mut d1 = VirtualDisk::new(2);
        let old = [0x11u8; SECTOR_SIZE];
        let new = [0xEEu8; SECTOR_SIZE];
        for s in 0..8u64 {
            assert!(d1.write_sectors(s, &old, true));
        }
        let cp = d1.checkpoint();

        let faults = DiskFaultConfig {
            seed: 42,
            read_latency_us: 100,
            write_latency_us: 200,
            flush_latency_us: 500,
            jitter_us: 50,
            partial_flush_on_crash_ppm: 500_000,
            torn_write_on_crash_ppm: 250_000,
            io_error_ppm: 0,
        };
        d1.set_faults(faults);
        let delay1 = d1.sample_io_delay_ns(faults.write_latency_us);
        assert!((200_000..=250_000).contains(&delay1));
        for s in 0..8u64 {
            assert!(d1.write_sectors(s, &new, false));
        }
        d1.on_power_loss();
        let snap1 = d1.snapshot();
        assert!(
            snap1.stats.torn_sectors_on_crash > 0 || snap1.stats.partial_flushed_on_crash > 0,
            "expected at least one torn or partially-flushed sector"
        );
        // Verify any torn sector has a prefix of 0xEE and suffix of 0x11.
        for s in 0..8u64 {
            let mut buf = [0u8; SECTOR_SIZE];
            assert!(d1.read_sectors(s, &mut buf));
            if buf != old && buf != new {
                let first_old = buf.iter().position(|&b| b == 0x11).expect("old suffix");
                assert!(first_old > 0 && first_old < SECTOR_SIZE);
                assert!(buf[..first_old].iter().all(|&b| b == 0xEE));
                assert!(buf[first_old..].iter().all(|&b| b == 0x11));
            }
        }

        // Rewind to checkpoint, apply identical faults, and verify bit-identical result.
        d1.rewind(&cp);
        d1.set_faults(faults);
        let delay2 = d1.sample_io_delay_ns(faults.write_latency_us);
        assert_eq!(delay1, delay2);
        for s in 0..8u64 {
            assert!(d1.write_sectors(s, &new, false));
        }
        d1.on_power_loss();
        assert_eq!(d1.snapshot().committed, snap1.committed);

        // Verify deterministic EIO injection.
        d1.set_faults(DiskFaultConfig {
            seed: 7,
            io_error_ppm: 1_000_000,
            ..DiskFaultConfig::default()
        });
        assert!(d1.should_fail_io());
        assert_eq!(d1.stats().io_errors_injected, 1);
    }
}
