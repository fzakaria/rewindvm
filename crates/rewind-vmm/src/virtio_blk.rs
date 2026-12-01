//! VirtIO-MMIO v2 `virtio-blk` device.
//!
//! Replaces the custom paravirtual `rewind-blk` (`/dev/rwd0`) driver with a
//! standard VirtIO-MMIO v2 block device (`DEVICE_ID = 2`). Linux's mainline
//! `virtio_blk` driver binds directly (`/dev/vda`) across x86_64 KVM, ARM64
//! KVM, and macOS HVF, while every sector read, volatile write, and flush
//! executes against the crash-consistent [`crate::disk::VirtualDisk`].

use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::disk::{SECTOR_SIZE, VirtualDisk};
use crate::memory::Mapping;
use crate::virtio_mmio::{
    INT_CONFIG, INT_VRING, REG_CONFIG_BASE, REG_CONFIG_GENERATION, REG_DEVICE_FEATURES,
    REG_DEVICE_FEATURES_SEL, REG_DEVICE_ID, REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL,
    REG_INTERRUPT_ACK, REG_INTERRUPT_STATUS, REG_MAGIC, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW,
    REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW,
    REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_NUM_MAX, REG_QUEUE_READY, REG_QUEUE_SEL,
    REG_SHM_LEN_HIGH, REG_SHM_LEN_LOW, REG_STATUS, REG_VENDOR_ID, REG_VERSION, STATUS_DRIVER_OK,
    VIRTIO_F_VERSION_1, VIRTIO_F_VERSION_1_HIGH, VIRTIO_MMIO_MAGIC, VIRTIO_MMIO_VERSION,
    VIRTIO_VENDOR_ID, VringState, check_avail_pending, negotiate_status, preflight_push_used_at,
    push_used, read_avail_head, read_chain_readable, readable_capacity, restore_queues, set_high,
    set_low, validate_sync_vring, walk_chain, writable_capacity, write_chain_exact,
};

const VIRTIO_ID_BLOCK: u32 = 2;

/// Feature bits (VirtIO 1.2 section 5.2.3).
const VIRTIO_BLK_F_SIZE_MAX: u32 = 1 << 1;
const VIRTIO_BLK_F_SEG_MAX: u32 = 1 << 2;
const VIRTIO_BLK_F_BLK_SIZE: u32 = 1 << 6;
const VIRTIO_BLK_F_FLUSH: u32 = 1 << 9;

const OFFERED_FEATURES_LOW: u32 =
    VIRTIO_BLK_F_SIZE_MAX | VIRTIO_BLK_F_SEG_MAX | VIRTIO_BLK_F_BLK_SIZE | VIRTIO_BLK_F_FLUSH;
const OFFERED_FEATURES: u64 = VIRTIO_F_VERSION_1 | (OFFERED_FEATURES_LOW as u64);

/// Request types (VirtIO 1.2 section 5.2.6).
const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
const VIRTIO_BLK_T_GET_ID: u32 = 8;

/// Request status codes.
const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

const VIRTIO_BLK_HDR_LEN: usize = 16;
const VIRTIO_BLK_ID_BYTES: usize = 20;
const QUEUE_NUM_MAX: u32 = 128;

/// Maximum segment size advertised in config space (64 KiB).
/// Together with `BLK_SEG_MAX = 64`, every spec-compliant request fits within
/// `MAX_BLK_IO_BYTES` (4 MiB) and `QUEUE_NUM_MAX` (128).
const BLK_SIZE_MAX: u32 = 64 << 10;
/// Maximum data segments per request advertised in config space.
const BLK_SEG_MAX: u32 = 64;
/// Maximum total payload length accepted for a single block request (4 MiB).
const MAX_BLK_IO_BYTES: usize = (BLK_SIZE_MAX as usize) * (BLK_SEG_MAX as usize);

const DEVICE_SERIAL: &[u8; VIRTIO_BLK_ID_BYTES] = b"rewind-vda\0\0\0\0\0\0\0\0\0\0";

/// Outcome of a `VirtioBlk` MMIO write.
#[derive(Debug, Default)]
pub struct BlkWriteOutcome {
    pub irq_level: bool,
    pub dirty_pages: Vec<usize>,
    /// Virtual-time I/O latency delay sampled from [`VirtualDisk`] faults.
    pub delay_ns: u64,
}

/// Serializable snapshot of [`VirtioBlk`] transport state (disk bytes and
/// volatile write-cache sectors are captured separately in [`crate::disk::DiskSnapshot`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtioBlkSnapshot {
    pub capacity_sectors: u64,
    pub status: u32,
    pub device_features_sel: u32,
    pub driver_features_sel: u32,
    pub driver_features: u64,
    pub queue_sel: u32,
    pub interrupt_status: u32,
    pub queues: Vec<VringState>,
}

impl VirtioBlkSnapshot {
    /// Validates structural invariants shared by restore and `rewind gc`.
    pub fn validate(&self) -> Result<()> {
        if self.queues.len() != 1 {
            bail!(
                "virtio-blk snapshot contains {} queues (expected 1)",
                self.queues.len()
            );
        }
        if (self.interrupt_status & !(INT_VRING | INT_CONFIG)) != 0 {
            bail!(
                "virtio-blk snapshot has invalid interrupt_status {:#x}",
                self.interrupt_status
            );
        }
        validate_sync_vring("virtio-blk", 0, &self.queues[0], QUEUE_NUM_MAX)?;
        Ok(())
    }
}

/// VirtIO-MMIO v2 `virtio-blk` device (queue 0 = requestq).
#[derive(Clone, Debug)]
pub struct VirtioBlk {
    capacity_sectors: u64,
    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    interrupt_status: u32,
    queues: [VringState; 1],
}

impl VirtioBlk {
    pub fn new(capacity_bytes: u64) -> Self {
        Self {
            capacity_sectors: capacity_bytes / SECTOR_SIZE as u64,
            status: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            interrupt_status: 0,
            queues: [VringState::default()],
        }
    }

    /// Updates the advertised capacity in 512-byte sectors when an externally
    /// opened [`VirtualDisk`] is attached after boot setup.
    pub fn set_capacity_bytes(&mut self, capacity_bytes: u64) {
        self.capacity_sectors = capacity_bytes / SECTOR_SIZE as u64;
    }

    pub fn snapshot(&self) -> VirtioBlkSnapshot {
        VirtioBlkSnapshot {
            capacity_sectors: self.capacity_sectors,
            status: self.status,
            device_features_sel: self.device_features_sel,
            driver_features_sel: self.driver_features_sel,
            driver_features: self.driver_features,
            queue_sel: self.queue_sel,
            interrupt_status: self.interrupt_status,
            queues: self.queues.to_vec(),
        }
    }

    pub fn restore(&mut self, snap: &VirtioBlkSnapshot) {
        self.capacity_sectors = snap.capacity_sectors;
        self.status = snap.status;
        self.device_features_sel = snap.device_features_sel;
        self.driver_features_sel = snap.driver_features_sel;
        self.driver_features = snap.driver_features;
        self.queue_sel = snap.queue_sel;
        self.interrupt_status = snap.interrupt_status;
        restore_queues(&mut self.queues, &snap.queues);
    }

    pub fn irq_pending(&self) -> bool {
        self.interrupt_status != 0
    }

    /// Resets volatile device state while preserving configured capacity.
    pub fn reset(&mut self) {
        self.status = 0;
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.queue_sel = 0;
        self.interrupt_status = 0;
        self.queues[0].reset();
    }

    /// Reads 1, 2, 4, or 8 bytes from the VirtIO-MMIO register page.
    pub fn read_mmio(&self, offset: u16, size: usize) -> u64 {
        if offset >= REG_CONFIG_BASE {
            return self.read_config(usize::from(offset - REG_CONFIG_BASE), size);
        }
        let val = match offset {
            REG_MAGIC => VIRTIO_MMIO_MAGIC,
            REG_VERSION => VIRTIO_MMIO_VERSION,
            REG_DEVICE_ID => VIRTIO_ID_BLOCK,
            REG_VENDOR_ID => VIRTIO_VENDOR_ID,
            REG_DEVICE_FEATURES => match self.device_features_sel {
                0 => OFFERED_FEATURES_LOW,
                1 => VIRTIO_F_VERSION_1_HIGH,
                _ => 0,
            },
            REG_QUEUE_NUM_MAX => {
                if self.queue_sel == 0 {
                    QUEUE_NUM_MAX
                } else {
                    0
                }
            }
            REG_QUEUE_READY => self.current_queue().map_or(0, |q| u32::from(q.ready)),
            REG_INTERRUPT_STATUS => self.interrupt_status,
            REG_STATUS => self.status,
            REG_SHM_LEN_LOW | REG_SHM_LEN_HIGH => u32::MAX,
            REG_CONFIG_GENERATION => 0,
            _ => 0,
        };
        u64::from(val)
    }

    /// Handles a write to the VirtIO-MMIO register page, executing any queued
    /// block requests synchronously against `disk`.
    pub fn write_mmio(
        &mut self,
        offset: u16,
        value: u32,
        disk: Option<&Arc<Mutex<VirtualDisk>>>,
        ram_base: u64,
        ram: &mut Mapping,
    ) -> Result<BlkWriteOutcome> {
        let mut outcome = BlkWriteOutcome {
            irq_level: self.irq_pending(),
            dirty_pages: Vec::new(),
            delay_ns: 0,
        };
        match offset {
            REG_DEVICE_FEATURES_SEL => self.device_features_sel = value,
            REG_DRIVER_FEATURES_SEL => self.driver_features_sel = value,
            REG_DRIVER_FEATURES => match self.driver_features_sel {
                0 => {
                    self.driver_features =
                        (self.driver_features & !0xffff_ffff) | u64::from(value);
                }
                1 => {
                    self.driver_features =
                        (self.driver_features & 0xffff_ffff) | (u64::from(value) << 32);
                }
                _ => {}
            },
            REG_QUEUE_SEL => self.queue_sel = value,
            REG_QUEUE_NUM => {
                if let Some(q) = self.current_queue_mut() {
                    q.num = value.min(QUEUE_NUM_MAX);
                }
            }
            REG_QUEUE_READY => {
                if let Some(q) = self.current_queue_mut() {
                    q.ready = value != 0;
                }
            }
            REG_QUEUE_NOTIFY => {
                if value == 0 {
                    self.process_requests(
                        disk,
                        ram_base,
                        ram,
                        &mut outcome.dirty_pages,
                        &mut outcome.delay_ns,
                    )?;
                }
            }
            REG_INTERRUPT_ACK => {
                self.interrupt_status &= !value;
            }
            REG_STATUS => {
                if value == 0 {
                    self.reset();
                } else {
                    self.status = negotiate_status(value, self.driver_features, OFFERED_FEATURES);
                }
            }
            REG_QUEUE_DESC_LOW => set_low(&mut self.queues, self.queue_sel, |q| &mut q.desc_addr, value),
            REG_QUEUE_DESC_HIGH => set_high(&mut self.queues, self.queue_sel, |q| &mut q.desc_addr, value),
            REG_QUEUE_DRIVER_LOW => set_low(&mut self.queues, self.queue_sel, |q| &mut q.driver_addr, value),
            REG_QUEUE_DRIVER_HIGH => set_high(&mut self.queues, self.queue_sel, |q| &mut q.driver_addr, value),
            REG_QUEUE_DEVICE_LOW => set_low(&mut self.queues, self.queue_sel, |q| &mut q.device_addr, value),
            REG_QUEUE_DEVICE_HIGH => set_high(&mut self.queues, self.queue_sel, |q| &mut q.device_addr, value),
            _ => {}
        }
        outcome.irq_level = self.irq_pending();
        Ok(outcome)
    }

    fn current_queue(&self) -> Option<&VringState> {
        self.queues.get(self.queue_sel as usize)
    }

    fn current_queue_mut(&mut self) -> Option<&mut VringState> {
        self.queues.get_mut(self.queue_sel as usize)
    }

    fn read_config(&self, off: usize, size: usize) -> u64 {
        let mut cfg = [0u8; 24];
        cfg[0..8].copy_from_slice(&self.capacity_sectors.to_le_bytes());
        cfg[8..12].copy_from_slice(&BLK_SIZE_MAX.to_le_bytes());
        cfg[12..16].copy_from_slice(&BLK_SEG_MAX.to_le_bytes());
        // bytes 16..20: geometry (zero)
        cfg[20..24].copy_from_slice(&(SECTOR_SIZE as u32).to_le_bytes());

        let mut out = 0u64;
        for i in 0..size.min(8) {
            let b = cfg.get(off + i).copied().unwrap_or(0);
            out |= u64::from(b) << (i * 8);
        }
        out
    }

    /// Writes `status` at the final writable byte while zero-initializing any
    /// preceding writable data bytes so `used.len = w_cap` never exposes
    /// uninitialized bytes (VirtIO 1.2 section 2.7.8.2-3).
    fn write_status_only(
        chain: &[crate::virtio_mmio::Desc],
        w_cap: usize,
        status: u8,
        ram_base: u64,
        ram: &mut Mapping,
        dirty_pages: &mut Vec<usize>,
    ) -> Result<u32> {
        if w_cap == 0 {
            return Ok(0);
        }
        let mut buf = vec![0u8; w_cap];
        buf[w_cap - 1] = status;
        let wrote = write_chain_exact(chain, &buf, ram_base, ram, dirty_pages)?;
        debug_assert!(wrote);
        Ok(w_cap as u32)
    }

    fn process_requests(
        &mut self,
        disk: Option<&Arc<Mutex<VirtualDisk>>>,
        ram_base: u64,
        ram: &mut Mapping,
        dirty_pages: &mut Vec<usize>,
        delay_ns: &mut u64,
    ) -> Result<()> {
        if (self.status & STATUS_DRIVER_OK) == 0 || !self.queues[0].is_valid(QUEUE_NUM_MAX) {
            return Ok(());
        }
        let pending = check_avail_pending(&self.queues[0], QUEUE_NUM_MAX, ram_base, ram)?;
        if pending == 0 {
            return Ok(());
        }

        // Stage phase: validate every descriptor chain, GPA range, and used-ring
        // target before mutating VirtualDisk, guest RAM, or queue cursors.
        struct StagedReq {
            head: u16,
            chain: Vec<crate::virtio_mmio::Desc>,
            readable: Option<Vec<u8>>,
            w_cap: usize,
        }
        let mut staged = Vec::with_capacity(usize::from(pending));
        for i in 0..pending {
            let avail_idx = self.queues[0].next_avail.wrapping_add(i);
            let head = read_avail_head(&self.queues[0], QUEUE_NUM_MAX, avail_idx, ram_base, ram)?;
            let chain = walk_chain(&self.queues[0], QUEUE_NUM_MAX, head, ram_base, ram)?;
            let r_cap = readable_capacity(&chain, ram_base, ram)?;
            let w_cap = writable_capacity(&chain, ram_base, ram)?;
            preflight_push_used_at(&self.queues[0], QUEUE_NUM_MAX, i, ram_base, ram)?;
            let readable = if r_cap <= VIRTIO_BLK_HDR_LEN + MAX_BLK_IO_BYTES {
                Some(read_chain_readable(
                    &chain,
                    VIRTIO_BLK_HDR_LEN + MAX_BLK_IO_BYTES,
                    ram_base,
                    ram,
                )?)
            } else {
                None
            };
            staged.push(StagedReq {
                head,
                chain,
                readable,
                w_cap,
            });
        }

        // Commit phase: all rings and GPAs are validated; execute and complete.
        for req in staged {
            let used_len = match req.readable {
                Some(ref readable) if readable.len() >= VIRTIO_BLK_HDR_LEN && req.w_cap > 0 => {
                    let req_type =
                        u32::from_le_bytes([readable[0], readable[1], readable[2], readable[3]]);
                    let sector = u64::from_le_bytes([
                        readable[8],
                        readable[9],
                        readable[10],
                        readable[11],
                        readable[12],
                        readable[13],
                        readable[14],
                        readable[15],
                    ]);
                    self.execute_request(
                        req_type,
                        sector,
                        &readable[VIRTIO_BLK_HDR_LEN..],
                        &req.chain,
                        req.w_cap,
                        disk,
                        ram_base,
                        ram,
                        dirty_pages,
                        delay_ns,
                    )?
                }
                _ => Self::write_status_only(
                    &req.chain,
                    req.w_cap,
                    VIRTIO_BLK_S_IOERR,
                    ram_base,
                    ram,
                    dirty_pages,
                )?,
            };

            self.queues[0].next_avail = self.queues[0].next_avail.wrapping_add(1);
            push_used(
                &mut self.queues[0],
                QUEUE_NUM_MAX,
                req.head,
                used_len,
                ram_base,
                ram,
                dirty_pages,
            )?;
            self.interrupt_status |= INT_VRING;
        }
        Ok(())
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "block request dispatch takes parsed request fields alongside device and RAM references"
    )]
    fn execute_request(
        &self,
        req_type: u32,
        sector: u64,
        write_payload: &[u8],
        chain: &[crate::virtio_mmio::Desc],
        w_cap: usize,
        disk_opt: Option<&Arc<Mutex<VirtualDisk>>>,
        ram_base: u64,
        ram: &mut Mapping,
        dirty_pages: &mut Vec<usize>,
        delay_ns: &mut u64,
    ) -> Result<u32> {
        let status_off = w_cap - 1;
        if req_type == VIRTIO_BLK_T_GET_ID {
            let mut buf = vec![0u8; w_cap];
            let id_len = status_off.min(VIRTIO_BLK_ID_BYTES);
            buf[..id_len].copy_from_slice(&DEVICE_SERIAL[..id_len]);
            buf[status_off] = VIRTIO_BLK_S_OK;
            let wrote = write_chain_exact(chain, &buf, ram_base, ram, dirty_pages)?;
            debug_assert!(wrote);
            return Ok(w_cap as u32);
        }

        if !matches!(req_type, VIRTIO_BLK_T_IN | VIRTIO_BLK_T_OUT | VIRTIO_BLK_T_FLUSH) {
            return Self::write_status_only(
                chain,
                w_cap,
                VIRTIO_BLK_S_UNSUPP,
                ram_base,
                ram,
                dirty_pages,
            );
        }

        let Some(disk_arc) = disk_opt else {
            return Self::write_status_only(
                chain,
                w_cap,
                VIRTIO_BLK_S_IOERR,
                ram_base,
                ram,
                dirty_pages,
            );
        };

        let mut disk = disk_arc
            .lock()
            .map_err(|_| anyhow::anyhow!("virtual disk lock poisoned"))?;
        let base_us = match req_type {
            VIRTIO_BLK_T_IN => disk.faults().read_latency_us,
            VIRTIO_BLK_T_OUT => disk.faults().write_latency_us,
            VIRTIO_BLK_T_FLUSH => disk.faults().flush_latency_us,
            _ => 0,
        };
        let req_delay = disk.sample_io_delay_ns(base_us);
        *delay_ns = delay_ns.saturating_add(req_delay);

        if disk.should_fail_io() {
            drop(disk);
            return Self::write_status_only(
                chain,
                w_cap,
                VIRTIO_BLK_S_IOERR,
                ram_base,
                ram,
                dirty_pages,
            );
        }

        match req_type {
            VIRTIO_BLK_T_IN => {
                let data_len = status_off;
                if data_len == 0
                    || data_len > MAX_BLK_IO_BYTES
                    || !data_len.is_multiple_of(SECTOR_SIZE)
                {
                    drop(disk);
                    return Self::write_status_only(
                        chain,
                        w_cap,
                        VIRTIO_BLK_S_IOERR,
                        ram_base,
                        ram,
                        dirty_pages,
                    );
                }
                let mut buf = vec![0u8; data_len + 1];
                let ok = disk.read_sectors(sector, &mut buf[..data_len]);
                drop(disk);
                if ok {
                    buf[data_len] = VIRTIO_BLK_S_OK;
                    let wrote = write_chain_exact(chain, &buf, ram_base, ram, dirty_pages)?;
                    debug_assert!(wrote);
                    Ok(w_cap as u32)
                } else {
                    Self::write_status_only(
                        chain,
                        w_cap,
                        VIRTIO_BLK_S_IOERR,
                        ram_base,
                        ram,
                        dirty_pages,
                    )
                }
            }
            VIRTIO_BLK_T_OUT => {
                if write_payload.is_empty()
                    || write_payload.len() > MAX_BLK_IO_BYTES
                    || !write_payload.len().is_multiple_of(SECTOR_SIZE)
                {
                    drop(disk);
                    return Self::write_status_only(
                        chain,
                        w_cap,
                        VIRTIO_BLK_S_IOERR,
                        ram_base,
                        ram,
                        dirty_pages,
                    );
                }
                // Per VirtIO 1.2 section 5.2.6.2, when FLUSH is offered without
                // CONFIG_WCE and the driver does not negotiate FLUSH, writes
                // must be committed durably before reporting completion.
                let write_through = (self.driver_features & u64::from(VIRTIO_BLK_F_FLUSH)) == 0;
                let ok = disk.write_sectors(sector, write_payload, write_through);
                drop(disk);
                let status = if ok {
                    VIRTIO_BLK_S_OK
                } else {
                    VIRTIO_BLK_S_IOERR
                };
                Self::write_status_only(chain, w_cap, status, ram_base, ram, dirty_pages)
            }
            VIRTIO_BLK_T_FLUSH => {
                let ok = disk.flush().is_ok();
                drop(disk);
                let status = if ok {
                    VIRTIO_BLK_S_OK
                } else {
                    VIRTIO_BLK_S_IOERR
                };
                Self::write_status_only(chain, w_cap, status, ram_base, ram, dirty_pages)
            }
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{DiskFaultConfig, DiskOptions};
    use crate::virtio_mmio::{VRING_DESC_F_NEXT, VRING_DESC_F_WRITE};

    fn write_desc(
        ram: &mut Mapping,
        desc_base: u64,
        idx: u16,
        addr: u64,
        len: u32,
        flags: u16,
        next: u16,
    ) {
        let off = desc_base as usize + idx as usize * 16;
        let s = ram.as_mut_slice();
        s[off..off + 8].copy_from_slice(&addr.to_le_bytes());
        s[off + 8..off + 12].copy_from_slice(&len.to_le_bytes());
        s[off + 12..off + 14].copy_from_slice(&flags.to_le_bytes());
        s[off + 14..off + 16].copy_from_slice(&next.to_le_bytes());
    }

    fn push_avail(ram: &mut Mapping, driver_addr: u64, avail_idx: u16, head: u16) {
        let slot = avail_idx % 8;
        let s = ram.as_mut_slice();
        let ring_off = driver_addr as usize + 4 + slot as usize * 2;
        s[ring_off..ring_off + 2].copy_from_slice(&head.to_le_bytes());
        let next_idx = avail_idx.wrapping_add(1);
        s[driver_addr as usize + 2..driver_addr as usize + 4]
            .copy_from_slice(&next_idx.to_le_bytes());
    }

    fn setup_blk(capacity_bytes: u64) -> (VirtioBlk, Mapping) {
        setup_blk_with_features(capacity_bytes, OFFERED_FEATURES_LOW)
    }

    fn setup_blk_with_features(capacity_bytes: u64, features_low: u32) -> (VirtioBlk, Mapping) {
        let mut blk = VirtioBlk::new(capacity_bytes);
        let mut ram = Mapping::anonymous(128 * 1024).unwrap();
        blk.write_mmio(REG_DRIVER_FEATURES_SEL, 0, None, 0, &mut ram)
            .unwrap();
        blk.write_mmio(REG_DRIVER_FEATURES, features_low, None, 0, &mut ram)
            .unwrap();
        blk.write_mmio(REG_DRIVER_FEATURES_SEL, 1, None, 0, &mut ram)
            .unwrap();
        blk.write_mmio(
            REG_DRIVER_FEATURES,
            VIRTIO_F_VERSION_1_HIGH,
            None,
            0,
            &mut ram,
        )
        .unwrap();
        blk.write_mmio(
            REG_STATUS,
            crate::virtio_mmio::STATUS_FEATURES_OK,
            None,
            0,
            &mut ram,
        )
        .unwrap();
        assert_ne!(
            blk.read_mmio(REG_STATUS, 4) as u32 & crate::virtio_mmio::STATUS_FEATURES_OK,
            0
        );
        blk.write_mmio(REG_QUEUE_SEL, 0, None, 0, &mut ram).unwrap();
        blk.write_mmio(REG_QUEUE_NUM, 8, None, 0, &mut ram).unwrap();
        blk.write_mmio(REG_QUEUE_DESC_LOW, 0x1000, None, 0, &mut ram)
            .unwrap();
        blk.write_mmio(REG_QUEUE_DRIVER_LOW, 0x2000, None, 0, &mut ram)
            .unwrap();
        blk.write_mmio(REG_QUEUE_DEVICE_LOW, 0x3000, None, 0, &mut ram)
            .unwrap();
        blk.write_mmio(REG_QUEUE_READY, 1, None, 0, &mut ram)
            .unwrap();
        blk.write_mmio(
            REG_STATUS,
            crate::virtio_mmio::STATUS_FEATURES_OK | STATUS_DRIVER_OK,
            None,
            0,
            &mut ram,
        )
        .unwrap();
        (blk, ram)
    }

    fn make_disk(capacity_bytes: u64) -> Arc<Mutex<VirtualDisk>> {
        let opts = DiskOptions {
            capacity_bytes,
            spill_dir: Some(std::env::temp_dir()),
            ..Default::default()
        };
        Arc::new(Mutex::new(VirtualDisk::open(opts).unwrap()))
    }

    #[test]
    fn write_flush_read_and_power_loss_semantics() {
        let disk = make_disk(2 * 1024 * 1024);
        let (mut blk, mut ram) = setup_blk(2 * 1024 * 1024);

        // Verify config space capacity (both 4-byte and 8-byte reads) and feature bits.
        let cap_lo = blk.read_mmio(REG_CONFIG_BASE, 4);
        let cap_hi = blk.read_mmio(REG_CONFIG_BASE + 4, 4);
        assert_eq!(cap_lo | (cap_hi << 32), (2 * 1024 * 1024) / 512);
        assert_eq!(blk.read_mmio(REG_CONFIG_BASE, 8), (2 * 1024 * 1024) / 512);
        assert_ne!(
            blk.read_mmio(REG_DEVICE_FEATURES, 4) & u64::from(VIRTIO_BLK_F_FLUSH),
            0
        );

        // Write 2 sectors (1024 bytes) split across two scatter-gather descriptors at sector 4.
        let mut hdr = [0u8; 16];
        hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_OUT.to_le_bytes());
        hdr[8..16].copy_from_slice(&4u64.to_le_bytes());
        ram.as_mut_slice()[0x4000..0x4010].copy_from_slice(&hdr);
        ram.as_mut_slice()[0x5000..0x5200].fill(0xAA);
        ram.as_mut_slice()[0x5200..0x5400].fill(0x55);
        ram.as_mut_slice()[0x6000] = 0xFF;

        write_desc(&mut ram, 0x1000, 0, 0x4000, 16, VRING_DESC_F_NEXT, 1);
        write_desc(&mut ram, 0x1000, 1, 0x5000, 512, VRING_DESC_F_NEXT, 2);
        write_desc(&mut ram, 0x1000, 2, 0x5200, 512, VRING_DESC_F_NEXT, 3);
        write_desc(&mut ram, 0x1000, 3, 0x6000, 1, VRING_DESC_F_WRITE, 0);
        push_avail(&mut ram, 0x2000, 0, 0);

        let out = blk
            .write_mmio(REG_QUEUE_NOTIFY, 0, Some(&disk), 0, &mut ram)
            .unwrap();
        assert!(out.irq_level);
        assert_eq!(ram.as_slice()[0x6000], VIRTIO_BLK_S_OK);
        assert_eq!(disk.lock().unwrap().stats().dirty_sectors, 2);

        // Flush to commit sectors 4..6 durably.
        hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_FLUSH.to_le_bytes());
        hdr[8..16].copy_from_slice(&0u64.to_le_bytes());
        ram.as_mut_slice()[0x4000..0x4010].copy_from_slice(&hdr);
        ram.as_mut_slice()[0x6000] = 0xFF;
        write_desc(&mut ram, 0x1000, 0, 0x4000, 16, VRING_DESC_F_NEXT, 1);
        write_desc(&mut ram, 0x1000, 1, 0x6000, 1, VRING_DESC_F_WRITE, 0);
        push_avail(&mut ram, 0x2000, 1, 0);
        blk.write_mmio(REG_QUEUE_NOTIFY, 0, Some(&disk), 0, &mut ram)
            .unwrap();
        assert_eq!(ram.as_slice()[0x6000], VIRTIO_BLK_S_OK);
        assert_eq!(disk.lock().unwrap().stats().dirty_sectors, 0);

        // Write an unflushed sector at sector 10, then simulate power loss.
        hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_OUT.to_le_bytes());
        hdr[8..16].copy_from_slice(&10u64.to_le_bytes());
        ram.as_mut_slice()[0x4000..0x4010].copy_from_slice(&hdr);
        ram.as_mut_slice()[0x5000..0x5200].fill(0xCC);
        write_desc(&mut ram, 0x1000, 0, 0x4000, 16, VRING_DESC_F_NEXT, 1);
        write_desc(&mut ram, 0x1000, 1, 0x5000, 512, VRING_DESC_F_NEXT, 2);
        write_desc(&mut ram, 0x1000, 2, 0x6000, 1, VRING_DESC_F_WRITE, 0);
        push_avail(&mut ram, 0x2000, 2, 0);
        blk.write_mmio(REG_QUEUE_NOTIFY, 0, Some(&disk), 0, &mut ram)
            .unwrap();
        disk.lock().unwrap().on_power_loss().unwrap();

        // Read back sectors 4..6 across two writable descriptors: must match flushed bytes.
        hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
        hdr[8..16].copy_from_slice(&4u64.to_le_bytes());
        ram.as_mut_slice()[0x4000..0x4010].copy_from_slice(&hdr);
        ram.as_mut_slice()[0x7000..0x7400].fill(0);
        ram.as_mut_slice()[0x6000] = 0xFF;
        write_desc(&mut ram, 0x1000, 0, 0x4000, 16, VRING_DESC_F_NEXT, 1);
        write_desc(
            &mut ram,
            0x1000,
            1,
            0x7000,
            512,
            VRING_DESC_F_WRITE | VRING_DESC_F_NEXT,
            2,
        );
        write_desc(
            &mut ram,
            0x1000,
            2,
            0x7200,
            512,
            VRING_DESC_F_WRITE | VRING_DESC_F_NEXT,
            3,
        );
        write_desc(&mut ram, 0x1000, 3, 0x6000, 1, VRING_DESC_F_WRITE, 0);
        push_avail(&mut ram, 0x2000, 3, 0);
        blk.write_mmio(REG_QUEUE_NOTIFY, 0, Some(&disk), 0, &mut ram)
            .unwrap();
        assert_eq!(ram.as_slice()[0x6000], VIRTIO_BLK_S_OK);
        assert!(ram.as_slice()[0x7000..0x7200].iter().all(|&b| b == 0xAA));
        assert!(ram.as_slice()[0x7200..0x7400].iter().all(|&b| b == 0x55));

        // Sector 10 was dropped on power loss -> reads as zeros.
        hdr[8..16].copy_from_slice(&10u64.to_le_bytes());
        ram.as_mut_slice()[0x4000..0x4010].copy_from_slice(&hdr);
        ram.as_mut_slice()[0x7000..0x7200].fill(0xEE);
        write_desc(&mut ram, 0x1000, 0, 0x4000, 16, VRING_DESC_F_NEXT, 1);
        write_desc(
            &mut ram,
            0x1000,
            1,
            0x7000,
            512,
            VRING_DESC_F_WRITE | VRING_DESC_F_NEXT,
            2,
        );
        write_desc(&mut ram, 0x1000, 2, 0x6000, 1, VRING_DESC_F_WRITE, 0);
        push_avail(&mut ram, 0x2000, 4, 0);
        blk.write_mmio(REG_QUEUE_NOTIFY, 0, Some(&disk), 0, &mut ram)
            .unwrap();
        assert_eq!(ram.as_slice()[0x6000], VIRTIO_BLK_S_OK);
        assert!(ram.as_slice()[0x7000..0x7200].iter().all(|&b| b == 0));
    }

    #[test]
    fn fault_injection_get_id_unsupp_and_validation() {
        let disk = make_disk(1024 * 1024);
        disk.lock().unwrap().set_faults(DiskFaultConfig {
            seed: 42,
            read_latency_us: 250,
            io_error_ppm: 1_000_000,
            ..Default::default()
        });
        let (mut blk, mut ram) = setup_blk(1024 * 1024);

        // GET_ID ignores io_error_ppm so device probe always succeeds.
        let mut hdr = [0u8; 16];
        hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_GET_ID.to_le_bytes());
        ram.as_mut_slice()[0x4000..0x4010].copy_from_slice(&hdr);
        write_desc(&mut ram, 0x1000, 0, 0x4000, 16, VRING_DESC_F_NEXT, 1);
        write_desc(
            &mut ram,
            0x1000,
            1,
            0x7000,
            20,
            VRING_DESC_F_WRITE | VRING_DESC_F_NEXT,
            2,
        );
        write_desc(&mut ram, 0x1000, 2, 0x6000, 1, VRING_DESC_F_WRITE, 0);
        push_avail(&mut ram, 0x2000, 0, 0);
        blk.write_mmio(REG_QUEUE_NOTIFY, 0, Some(&disk), 0, &mut ram)
            .unwrap();
        assert_eq!(ram.as_slice()[0x6000], VIRTIO_BLK_S_OK);
        assert_eq!(&ram.as_slice()[0x7000..0x700a], b"rewind-vda");

        // Read fails with IOERR and returns sampled latency.
        hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
        ram.as_mut_slice()[0x4000..0x4010].copy_from_slice(&hdr);
        ram.as_mut_slice()[0x7000..0x7200].fill(0x77);
        write_desc(&mut ram, 0x1000, 0, 0x4000, 16, VRING_DESC_F_NEXT, 1);
        write_desc(
            &mut ram,
            0x1000,
            1,
            0x7000,
            512,
            VRING_DESC_F_WRITE | VRING_DESC_F_NEXT,
            2,
        );
        write_desc(&mut ram, 0x1000, 2, 0x6000, 1, VRING_DESC_F_WRITE, 0);
        push_avail(&mut ram, 0x2000, 1, 0);
        let out = blk
            .write_mmio(REG_QUEUE_NOTIFY, 0, Some(&disk), 0, &mut ram)
            .unwrap();
        assert_eq!(out.delay_ns, 250_000);
        assert_eq!(ram.as_slice()[0x6000], VIRTIO_BLK_S_IOERR);
        // Failed read must zero-fill the claimed writable data prefix and report used_len = 513.
        assert!(ram.as_slice()[0x7000..0x7200].iter().all(|&b| b == 0));
        let used_len = u32::from_le_bytes(ram.as_slice()[0x3004 + 8 + 4..0x3004 + 8 + 8].try_into().unwrap());
        assert_eq!(used_len, 513);

        // Unknown request type returns UNSUPP.
        hdr[0..4].copy_from_slice(&99u32.to_le_bytes());
        ram.as_mut_slice()[0x4000..0x4010].copy_from_slice(&hdr);
        write_desc(&mut ram, 0x1000, 0, 0x4000, 16, VRING_DESC_F_NEXT, 1);
        write_desc(&mut ram, 0x1000, 1, 0x6000, 1, VRING_DESC_F_WRITE, 0);
        push_avail(&mut ram, 0x2000, 2, 0);
        blk.write_mmio(REG_QUEUE_NOTIFY, 0, Some(&disk), 0, &mut ram)
            .unwrap();
        assert_eq!(ram.as_slice()[0x6000], VIRTIO_BLK_S_UNSUPP);

        // Snapshot validation rejects invalid queue counts, cursor mismatch, or bad ready sizes.
        let mut snap = blk.snapshot();
        snap.validate().unwrap();
        snap.queues.push(VringState::default());
        assert!(snap.validate().is_err());
        snap.queues.truncate(1);
        snap.queues[0].next_used = snap.queues[0].next_avail.wrapping_add(1);
        assert!(snap.validate().is_err());
        snap.queues[0].next_used = snap.queues[0].next_avail;
        snap.queues[0].num = 6;
        snap.queues[0].ready = true;
        assert!(snap.validate().is_err());
    }

    #[test]
    fn write_through_when_flush_not_negotiated_and_transactional_preflight() {
        let disk = make_disk(1024 * 1024);
        // Negotiate VERSION_1 without VIRTIO_BLK_F_FLUSH: writes must commit durably.
        let (mut blk, mut ram) = setup_blk_with_features(1024 * 1024, 0);
        let mut hdr = [0u8; 16];
        hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_OUT.to_le_bytes());
        hdr[8..16].copy_from_slice(&2u64.to_le_bytes());
        ram.as_mut_slice()[0x4000..0x4010].copy_from_slice(&hdr);
        ram.as_mut_slice()[0x5000..0x5200].fill(0x42);
        write_desc(&mut ram, 0x1000, 0, 0x4000, 16, VRING_DESC_F_NEXT, 1);
        write_desc(&mut ram, 0x1000, 1, 0x5000, 512, VRING_DESC_F_NEXT, 2);
        write_desc(&mut ram, 0x1000, 2, 0x6000, 1, VRING_DESC_F_WRITE, 0);
        push_avail(&mut ram, 0x2000, 0, 0);
        blk.write_mmio(REG_QUEUE_NOTIFY, 0, Some(&disk), 0, &mut ram)
            .unwrap();
        assert_eq!(ram.as_slice()[0x6000], VIRTIO_BLK_S_OK);
        assert_eq!(disk.lock().unwrap().stats().dirty_sectors, 0);
        disk.lock().unwrap().on_power_loss().unwrap();
        let mut readback = [0u8; 512];
        assert!(disk.lock().unwrap().read_sectors(2, &mut readback));
        assert!(readback.iter().all(|&b| b == 0x42));

        // Corrupt used ring GPA: write must fail BEFORE mutating disk or next_avail.
        blk.write_mmio(REG_QUEUE_DEVICE_LOW, 0xffff_f000, None, 0, &mut ram)
            .unwrap();
        ram.as_mut_slice()[0x5000..0x5200].fill(0x99);
        push_avail(&mut ram, 0x2000, 1, 0);
        assert!(
            blk.write_mmio(REG_QUEUE_NOTIFY, 0, Some(&disk), 0, &mut ram)
                .is_err()
        );
        assert_eq!(blk.snapshot().queues[0].next_avail, 1);
        assert!(disk.lock().unwrap().read_sectors(2, &mut readback));
        assert!(readback.iter().all(|&b| b == 0x42));

        // Avail ring overrun (> queue size) must fail closed without replaying stale entries.
        blk.write_mmio(REG_QUEUE_DEVICE_LOW, 0x3000, None, 0, &mut ram)
            .unwrap();
        ram.as_mut_slice()[0x2002..0x2004].copy_from_slice(&20u16.to_le_bytes());
        assert!(
            blk.write_mmio(REG_QUEUE_NOTIFY, 0, Some(&disk), 0, &mut ram)
                .is_err()
        );
    }
}
