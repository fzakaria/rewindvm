//! VirtIO-MMIO v2 `virtio-fs` device with DAX for the coverage region.
//!
//! Exposes a single read-write file (`cov`, inode `2`) in the root directory
//! (`/`, inode `1`) backed by the node's [`CoverageInfo`] RAM region. Mounting
//! the `rewind` tag with `mount -t virtiofs -o dax` maps the DAX shared-memory
//! window directly into guest userspace so probes, BUGGIFY sites, and sanitizer
//! coverage counters write straight to guest RAM with zero VM exits.

use std::collections::HashSet;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::memory::Mapping;

/// VirtIO-MMIO magic value (`"virt"` in little-endian).
const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976;
/// Modern VirtIO-MMIO version (v2).
const VIRTIO_MMIO_VERSION: u32 = 2;
/// VirtIO device ID for `virtio-fs`.
const VIRTIO_ID_FS: u32 = 26;
/// Vendor ID (`"RWND"`).
const VIRTIO_VENDOR_ID: u32 = 0x5257_4e44;

/// `VIRTIO_F_VERSION_1` (feature bit 32, word 1 bit 0).
const VIRTIO_F_VERSION_1_HIGH: u32 = 1 << 0;

/// Maximum queue depth advertised per virtqueue.
const QUEUE_NUM_MAX: u32 = 64;

/// `VIRTIO_FS_SHMCAP_ID_CACHE` (DAX window region ID).
const SHM_ID_CACHE: u32 = 0;

/// `VIRTIO_MMIO_INT_VRING` interrupt status bit.
const INT_VRING: u32 = 1 << 0;

/// Virtqueue descriptor flag: buffer continues via `next`.
const VRING_DESC_F_NEXT: u16 = 1 << 0;
/// Virtqueue descriptor flag: buffer is device-writable.
const VRING_DESC_F_WRITE: u16 = 1 << 1;

// VirtIO-MMIO v2 register offsets.
const REG_MAGIC: u16 = 0x000;
const REG_VERSION: u16 = 0x004;
const REG_DEVICE_ID: u16 = 0x008;
const REG_VENDOR_ID: u16 = 0x00c;
const REG_DEVICE_FEATURES: u16 = 0x010;
const REG_DEVICE_FEATURES_SEL: u16 = 0x014;
const REG_DRIVER_FEATURES: u16 = 0x020;
const REG_DRIVER_FEATURES_SEL: u16 = 0x024;
const REG_QUEUE_SEL: u16 = 0x030;
const REG_QUEUE_NUM_MAX: u16 = 0x034;
const REG_QUEUE_NUM: u16 = 0x038;
const REG_QUEUE_READY: u16 = 0x044;
const REG_QUEUE_NOTIFY: u16 = 0x050;
const REG_INTERRUPT_STATUS: u16 = 0x060;
const REG_INTERRUPT_ACK: u16 = 0x064;
const REG_STATUS: u16 = 0x070;
const REG_QUEUE_DESC_LOW: u16 = 0x080;
const REG_QUEUE_DESC_HIGH: u16 = 0x084;
const REG_QUEUE_DRIVER_LOW: u16 = 0x090;
const REG_QUEUE_DRIVER_HIGH: u16 = 0x094;
const REG_QUEUE_DEVICE_LOW: u16 = 0x0a0;
const REG_QUEUE_DEVICE_HIGH: u16 = 0x0a4;
const REG_SHM_SEL: u16 = 0x0ac;
const REG_SHM_LEN_LOW: u16 = 0x0b0;
const REG_SHM_LEN_HIGH: u16 = 0x0b4;
const REG_SHM_BASE_LOW: u16 = 0x0b8;
const REG_SHM_BASE_HIGH: u16 = 0x0bc;
const REG_CONFIG_GENERATION: u16 = 0x0fc;
const REG_CONFIG_BASE: u16 = 0x100;
const REG_CONFIG_LEN: u16 = 44; // tag[36] + num_request_queues(u32) + notify_buf_size(u32)

// FUSE protocol constants (`include/uapi/linux/fuse.h`).
const FUSE_KERNEL_VERSION: u32 = 7;
const FUSE_KERNEL_MINOR_VERSION: u32 = 41;
const FUSE_ROOT_ID: u64 = 1;
const FUSE_COV_ID: u64 = 2;

const FUSE_LOOKUP: u32 = 1;
const FUSE_FORGET: u32 = 2;
const FUSE_GETATTR: u32 = 3;
const FUSE_OPEN: u32 = 14;
const FUSE_STATFS: u32 = 17;
const FUSE_RELEASE: u32 = 18;
const FUSE_FLUSH: u32 = 25;
const FUSE_INIT: u32 = 26;
const FUSE_SETUPMAPPING: u32 = 48;
const FUSE_REMOVEMAPPING: u32 = 49;

const FUSE_IN_HEADER_LEN: usize = 40;
const FUSE_OUT_HEADER_LEN: usize = 16;

const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;

const ENOENT: i32 = 2;
const EINVAL: i32 = 22;
const ENOSYS: i32 = 38;

/// Filesystem tag advertised in `virtio_fs_config.tag`.
pub const VIRTIO_FS_TAG: &[u8] = b"rewind";

/// Action requested from the hypervisor backend when `FUSE_SETUPMAPPING` maps a
/// file range to a non-identity offset inside the DAX window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DaxRemap {
    pub foffset: u64,
    pub len: u64,
    pub moffset: u64,
}

/// Outcome of handling a `VirtIO-MMIO` register write.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MmioWriteOutcome {
    /// Desired IRQ line level after this write, if it changed.
    pub irq_level: Option<bool>,
    /// Any non-identity DAX remapping requested by `FUSE_SETUPMAPPING`.
    pub dax_remaps: Vec<DaxRemap>,
    /// Guest RAM 4 KiB page indices written by the host during this kick.
    pub dirty_pages: Vec<usize>,
}

/// Split virtqueue state.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct VirtQueue {
    num: u32,
    ready: bool,
    desc_addr: u64,
    avail_addr: u64,
    used_addr: u64,
    last_avail_idx: u16,
}

impl VirtQueue {
    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// VirtIO-MMIO v2 `virtio-fs` device exposing `/cov` via DAX.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VirtioFs {
    cov_addr: u64,
    cov_size: u64,
    device_features_sel: u32,
    driver_features: u64,
    driver_features_sel: u32,
    queue_sel: u32,
    queues: [VirtQueue; 2],
    interrupt_status: u32,
    status: u32,
    shm_sel: u32,
    irq_asserted: bool,
    next_fh: u64,
    open_fhs: HashSet<u64>,
}

impl VirtioFs {
    /// Creates a new `virtio-fs` device backed by the coverage region at
    /// `[cov_addr, cov_addr + cov_size)`.
    pub fn new(cov_addr: u64, cov_size: u64) -> Self {
        Self {
            cov_addr,
            cov_size,
            device_features_sel: 0,
            driver_features: 0,
            driver_features_sel: 0,
            queue_sel: 0,
            queues: [VirtQueue::default(), VirtQueue::default()],
            interrupt_status: 0,
            status: 0,
            shm_sel: 0,
            irq_asserted: false,
            next_fh: 1,
            open_fhs: HashSet::new(),
        }
    }

    fn reset(&mut self) {
        self.device_features_sel = 0;
        self.driver_features = 0;
        self.driver_features_sel = 0;
        self.queue_sel = 0;
        self.queues[0].reset();
        self.queues[1].reset();
        self.interrupt_status = 0;
        self.status = 0;
        self.shm_sel = 0;
        self.irq_asserted = false;
        self.next_fh = 1;
        self.open_fhs.clear();
    }

    /// Reads `size` bytes (1, 2, 4, or 8) from MMIO register `offset`.
    pub fn read(&self, offset: u16, size: usize) -> u64 {
        if (REG_CONFIG_BASE..REG_CONFIG_BASE + REG_CONFIG_LEN).contains(&offset) {
            return self.read_config(offset - REG_CONFIG_BASE, size);
        }
        let val = match offset {
            REG_MAGIC => VIRTIO_MMIO_MAGIC,
            REG_VERSION => VIRTIO_MMIO_VERSION,
            REG_DEVICE_ID => VIRTIO_ID_FS,
            REG_VENDOR_ID => VIRTIO_VENDOR_ID,
            REG_DEVICE_FEATURES => match self.device_features_sel {
                1 => VIRTIO_F_VERSION_1_HIGH,
                _ => 0,
            },
            REG_QUEUE_NUM_MAX => {
                if (self.queue_sel as usize) < self.queues.len() {
                    QUEUE_NUM_MAX
                } else {
                    0
                }
            }
            REG_QUEUE_READY => self
                .queues
                .get(self.queue_sel as usize)
                .map_or(0, |q| u32::from(q.ready)),
            REG_INTERRUPT_STATUS => self.interrupt_status,
            REG_STATUS => self.status,
            REG_SHM_LEN_LOW => {
                if self.shm_sel == SHM_ID_CACHE {
                    self.cov_size as u32
                } else {
                    u32::MAX
                }
            }
            REG_SHM_LEN_HIGH => {
                if self.shm_sel == SHM_ID_CACHE {
                    (self.cov_size >> 32) as u32
                } else {
                    u32::MAX
                }
            }
            REG_SHM_BASE_LOW => {
                if self.shm_sel == SHM_ID_CACHE {
                    self.cov_addr as u32
                } else {
                    u32::MAX
                }
            }
            REG_SHM_BASE_HIGH => {
                if self.shm_sel == SHM_ID_CACHE {
                    (self.cov_addr >> 32) as u32
                } else {
                    u32::MAX
                }
            }
            REG_CONFIG_GENERATION => 0,
            _ => 0,
        };
        u64::from(val)
    }

    fn read_config(&self, off: u16, size: usize) -> u64 {
        let mut cfg = [0u8; REG_CONFIG_LEN as usize];
        cfg[..VIRTIO_FS_TAG.len()].copy_from_slice(VIRTIO_FS_TAG);
        // `num_request_queues` = 1 (queue 0 is hiprio, queue 1 is request).
        cfg[36..40].copy_from_slice(&1u32.to_le_bytes());
        let start = off as usize;
        let len = size.min(cfg.len().saturating_sub(start)).min(8);
        let mut buf = [0u8; 8];
        buf[..len].copy_from_slice(&cfg[start..start + len]);
        u64::from_le_bytes(buf)
    }

    /// Writes `val` to MMIO register `offset` and processes any notified queue.
    pub fn write(
        &mut self,
        offset: u16,
        val: u64,
        ram_base: u64,
        ram: &mut Mapping,
    ) -> Result<MmioWriteOutcome> {
        let v = val as u32;
        let mut outcome = MmioWriteOutcome::default();

        match offset {
            REG_DEVICE_FEATURES_SEL => self.device_features_sel = v,
            REG_DRIVER_FEATURES => {
                if self.driver_features_sel == 0 {
                    self.driver_features =
                        (self.driver_features & !0xffff_ffff) | u64::from(v);
                } else if self.driver_features_sel == 1 {
                    self.driver_features =
                        (self.driver_features & 0xffff_ffff) | (u64::from(v) << 32);
                }
            }
            REG_DRIVER_FEATURES_SEL => self.driver_features_sel = v,
            REG_QUEUE_SEL => self.queue_sel = v,
            REG_QUEUE_NUM => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.num = v.min(QUEUE_NUM_MAX);
                }
            }
            REG_QUEUE_READY => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.ready = v != 0;
                }
            }
            REG_QUEUE_DESC_LOW => set_low(&mut self.queues, self.queue_sel, |q| &mut q.desc_addr, v),
            REG_QUEUE_DESC_HIGH => {
                set_high(&mut self.queues, self.queue_sel, |q| &mut q.desc_addr, v)
            }
            REG_QUEUE_DRIVER_LOW => {
                set_low(&mut self.queues, self.queue_sel, |q| &mut q.avail_addr, v)
            }
            REG_QUEUE_DRIVER_HIGH => {
                set_high(&mut self.queues, self.queue_sel, |q| &mut q.avail_addr, v)
            }
            REG_QUEUE_DEVICE_LOW => {
                set_low(&mut self.queues, self.queue_sel, |q| &mut q.used_addr, v)
            }
            REG_QUEUE_DEVICE_HIGH => {
                set_high(&mut self.queues, self.queue_sel, |q| &mut q.used_addr, v)
            }
            REG_SHM_SEL => self.shm_sel = v,
            REG_INTERRUPT_ACK => {
                self.interrupt_status &= !v;
            }
            REG_STATUS => {
                if v == 0 {
                    self.reset();
                } else {
                    self.status = v;
                }
            }
            REG_QUEUE_NOTIFY => {
                let qidx = v as usize;
                if qidx < self.queues.len() {
                    self.process_queue(qidx, ram_base, ram, &mut outcome)?;
                }
            }
            _ => {}
        }

        let want_irq = self.interrupt_status != 0;
        if want_irq != self.irq_asserted {
            self.irq_asserted = want_irq;
            outcome.irq_level = Some(want_irq);
        }
        Ok(outcome)
    }

    fn process_queue(
        &mut self,
        qidx: usize,
        ram_base: u64,
        ram: &mut Mapping,
        outcome: &mut MmioWriteOutcome,
    ) -> Result<()> {
        let q = &self.queues[qidx];
        if !q.ready || q.num == 0 || !q.num.is_power_of_two() {
            return Ok(());
        }
        let qnum = q.num;
        let desc_addr = q.desc_addr;
        let avail_addr = q.avail_addr;
        let used_addr = q.used_addr;
        let mut last_avail = q.last_avail_idx;

        let avail_idx = read_u16(ram_base, ram, avail_addr + 2)?;
        let mut produced = false;

        while last_avail != avail_idx {
            let ring_slot = u64::from(last_avail % (qnum as u16));
            let head = read_u16(ram_base, ram, avail_addr + 4 + ring_slot * 2)?;
            last_avail = last_avail.wrapping_add(1);

            let (req_bytes, out_descs) =
                read_descriptor_chain(ram_base, ram, desc_addr, qnum, head)?;
            let reply = self.handle_fuse(&req_bytes, outcome);
            let written = write_reply(ram_base, ram, &out_descs, &reply, &mut outcome.dirty_pages)?;

            let used_idx = read_u16(ram_base, ram, used_addr + 2)?;
            let used_slot = u64::from(used_idx % (qnum as u16));
            let elem_addr = used_addr + 4 + used_slot * 8;
            write_u32(ram_base, ram, elem_addr, u32::from(head), &mut outcome.dirty_pages)?;
            write_u32(ram_base, ram, elem_addr + 4, written as u32, &mut outcome.dirty_pages)?;
            // Store `used.idx` after the used element is visible in guest RAM.
            write_u16(ram_base, ram, used_addr + 2, used_idx.wrapping_add(1), &mut outcome.dirty_pages)?;
            produced = true;
        }

        self.queues[qidx].last_avail_idx = last_avail;
        if produced {
            self.interrupt_status |= INT_VRING;
        }
        Ok(())
    }

    fn handle_fuse(&mut self, req: &[u8], outcome: &mut MmioWriteOutcome) -> Vec<u8> {
        if req.len() < FUSE_IN_HEADER_LEN {
            return fuse_error(0, -EINVAL);
        }
        let opcode = le_u32(&req[4..8]);
        let unique = le_u64(&req[8..16]);
        let nodeid = le_u64(&req[16..24]);
        let body = &req[FUSE_IN_HEADER_LEN..];

        match opcode {
            FUSE_FORGET => Vec::new(),
            FUSE_INIT => {
                if body.len() < 16 {
                    return fuse_error(unique, -EINVAL);
                }
                let major = le_u32(&body[0..4]);
                let minor = le_u32(&body[4..8]);
                if major != FUSE_KERNEL_VERSION {
                    return fuse_error(unique, -EINVAL);
                }
                let mut out = [0u8; 64];
                out[0..4].copy_from_slice(&FUSE_KERNEL_VERSION.to_le_bytes());
                out[4..8].copy_from_slice(&minor.min(FUSE_KERNEL_MINOR_VERSION).to_le_bytes());
                // `max_readahead` = 0, `flags` = 0 (keep POSIX locks local in VFS).
                out[20..24].copy_from_slice(&65536u32.to_le_bytes()); // `max_write`
                out[24..28].copy_from_slice(&1u32.to_le_bytes()); // `time_gran`
                fuse_ok(unique, &out)
            }
            FUSE_GETATTR => {
                let Some(attr) = self.attr_for(nodeid) else {
                    return fuse_error(unique, -ENOENT);
                };
                // `fuse_attr_out`: attr_valid(8), attr_valid_nsec(4), dummy(4), attr(88).
                let mut out = [0u8; 16 + 88];
                out[0..8].copy_from_slice(&u64::MAX.to_le_bytes());
                out[16..16 + 88].copy_from_slice(&attr);
                fuse_ok(unique, &out)
            }
            FUSE_LOOKUP => {
                if nodeid != FUSE_ROOT_ID {
                    return fuse_error(unique, -ENOENT);
                }
                let name = body.split(|&b| b == 0).next().unwrap_or(&[]);
                if name != b"cov" {
                    return fuse_error(unique, -ENOENT);
                }
                let Some(attr) = self.attr_for(FUSE_COV_ID) else {
                    return fuse_error(unique, -ENOENT);
                };
                // `fuse_entry_out`: nodeid(8), generation(8), entry_valid(8), attr_valid(8),
                // entry_valid_nsec(4), attr_valid_nsec(4), attr(88).
                let mut out = [0u8; 40 + 88];
                out[0..8].copy_from_slice(&FUSE_COV_ID.to_le_bytes());
                out[8..16].copy_from_slice(&1u64.to_le_bytes());
                out[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
                out[24..32].copy_from_slice(&u64::MAX.to_le_bytes());
                out[40..40 + 88].copy_from_slice(&attr);
                fuse_ok(unique, &out)
            }
            FUSE_OPEN => {
                if nodeid != FUSE_COV_ID {
                    return fuse_error(unique, -ENOENT);
                }
                let fh = self.next_fh;
                self.next_fh += 1;
                self.open_fhs.insert(fh);
                let mut out = [0u8; 16];
                out[0..8].copy_from_slice(&fh.to_le_bytes());
                fuse_ok(unique, &out)
            }
            FUSE_FLUSH => fuse_ok(unique, &[]),
            FUSE_RELEASE => {
                if body.len() >= 8 {
                    let fh = le_u64(&body[0..8]);
                    self.open_fhs.remove(&fh);
                }
                fuse_ok(unique, &[])
            }
            FUSE_STATFS => {
                let mut out = [0u8; 80];
                let blocks = self.cov_size / 4096;
                out[0..8].copy_from_slice(&blocks.to_le_bytes()); // blocks
                out[24..32].copy_from_slice(&2u64.to_le_bytes()); // files
                out[40..44].copy_from_slice(&4096u32.to_le_bytes()); // bsize
                out[44..48].copy_from_slice(&255u32.to_le_bytes()); // namelen
                out[48..52].copy_from_slice(&4096u32.to_le_bytes()); // frsize
                fuse_ok(unique, &out)
            }
            FUSE_SETUPMAPPING => {
                if nodeid != FUSE_COV_ID || body.len() < 40 {
                    return fuse_error(unique, -EINVAL);
                }
                let foffset = le_u64(&body[8..16]);
                let len = le_u64(&body[16..24]);
                let moffset = le_u64(&body[32..40]);
                if foffset.checked_add(len).is_none_or(|end| end > self.cov_size)
                    || moffset.checked_add(len).is_none_or(|end| end > self.cov_size)
                {
                    return fuse_error(unique, -EINVAL);
                }
                if foffset != moffset {
                    outcome.dax_remaps.push(DaxRemap {
                        foffset,
                        len,
                        moffset,
                    });
                }
                fuse_ok(unique, &[])
            }
            FUSE_REMOVEMAPPING => fuse_ok(unique, &[]),
            _ => fuse_error(unique, -ENOSYS),
        }
    }

    fn attr_for(&self, nodeid: u64) -> Option<[u8; 88]> {
        let mut attr = [0u8; 88];
        attr[0..8].copy_from_slice(&nodeid.to_le_bytes()); // ino
        match nodeid {
            FUSE_ROOT_ID => {
                attr[60..64].copy_from_slice(&(S_IFDIR | 0o755).to_le_bytes()); // mode
                attr[64..68].copy_from_slice(&2u32.to_le_bytes()); // nlink
                attr[80..84].copy_from_slice(&4096u32.to_le_bytes()); // blksize
                Some(attr)
            }
            FUSE_COV_ID => {
                attr[8..16].copy_from_slice(&self.cov_size.to_le_bytes()); // size
                attr[16..24].copy_from_slice(&(self.cov_size / 512).to_le_bytes()); // blocks
                attr[60..64].copy_from_slice(&(S_IFREG | 0o666).to_le_bytes()); // mode
                attr[64..68].copy_from_slice(&1u32.to_le_bytes()); // nlink
                attr[80..84].copy_from_slice(&4096u32.to_le_bytes()); // blksize
                Some(attr)
            }
            _ => None,
        }
    }
}

fn fuse_ok(unique: u64, payload: &[u8]) -> Vec<u8> {
    let total = FUSE_OUT_HEADER_LEN + payload.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&unique.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn fuse_error(unique: u64, err: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(FUSE_OUT_HEADER_LEN);
    out.extend_from_slice(&(FUSE_OUT_HEADER_LEN as u32).to_le_bytes());
    out.extend_from_slice(&err.to_le_bytes());
    out.extend_from_slice(&unique.to_le_bytes());
    out
}

fn set_low(
    queues: &mut [VirtQueue; 2],
    sel: u32,
    field: impl FnOnce(&mut VirtQueue) -> &mut u64,
    v: u32,
) {
    if let Some(q) = queues.get_mut(sel as usize) {
        let f = field(q);
        *f = (*f & !0xffff_ffff) | u64::from(v);
    }
}

fn set_high(
    queues: &mut [VirtQueue; 2],
    sel: u32,
    field: impl FnOnce(&mut VirtQueue) -> &mut u64,
    v: u32,
) {
    if let Some(q) = queues.get_mut(sel as usize) {
        let f = field(q);
        *f = (*f & 0xffff_ffff) | (u64::from(v) << 32);
    }
}

fn gpa_to_off(ram_base: u64, ram: &Mapping, gpa: u64, len: usize) -> Result<usize> {
    let off = gpa
        .checked_sub(ram_base)
        .ok_or_else(|| anyhow::anyhow!("virtio-fs GPA {gpa:#x} below RAM_BASE {ram_base:#x}"))?;
    let off_usize = usize::try_from(off)?;
    if off_usize.checked_add(len).is_none_or(|end| end > ram.len()) {
        bail!("virtio-fs GPA {gpa:#x}+{len:#x} exceeds RAM length {:#x}", ram.len());
    }
    Ok(off_usize)
}

fn le_u16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[0], bytes[1]])
}

fn le_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn le_u64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

fn read_u16(ram_base: u64, ram: &Mapping, gpa: u64) -> Result<u16> {
    let off = gpa_to_off(ram_base, ram, gpa, 2)?;
    Ok(le_u16(&ram.as_slice()[off..off + 2]))
}

fn record_dirty(dirty: &mut Vec<usize>, off: usize, len: usize) {
    if len == 0 {
        return;
    }
    let first = off / 4096;
    let last = (off + len - 1) / 4096;
    dirty.extend(first..=last);
}

fn write_u16(
    ram_base: u64,
    ram: &mut Mapping,
    gpa: u64,
    val: u16,
    dirty: &mut Vec<usize>,
) -> Result<()> {
    let off = gpa_to_off(ram_base, ram, gpa, 2)?;
    ram.as_mut_slice()[off..off + 2].copy_from_slice(&val.to_le_bytes());
    record_dirty(dirty, off, 2);
    Ok(())
}

fn write_u32(
    ram_base: u64,
    ram: &mut Mapping,
    gpa: u64,
    val: u32,
    dirty: &mut Vec<usize>,
) -> Result<()> {
    let off = gpa_to_off(ram_base, ram, gpa, 4)?;
    ram.as_mut_slice()[off..off + 4].copy_from_slice(&val.to_le_bytes());
    record_dirty(dirty, off, 4);
    Ok(())
}

type DescChain = (Vec<u8>, Vec<(u64, usize)>);

fn read_descriptor_chain(
    ram_base: u64,
    ram: &Mapping,
    desc_addr: u64,
    qnum: u32,
    head: u16,
) -> Result<DescChain> {
    let mut req = Vec::new();
    let mut out_descs = Vec::new();
    let mut idx = head;
    let mut steps = 0u32;

    loop {
        if u32::from(idx) >= qnum || steps >= qnum {
            bail!("virtio-fs invalid descriptor index {idx} (qnum={qnum})");
        }
        steps += 1;
        let d_off = gpa_to_off(ram_base, ram, desc_addr + u64::from(idx) * 16, 16)?;
        let d = &ram.as_slice()[d_off..d_off + 16];
        let addr = le_u64(&d[0..8]);
        let len = le_u32(&d[8..12]) as usize;
        let flags = le_u16(&d[12..14]);
        let next = le_u16(&d[14..16]);

        if (flags & VRING_DESC_F_WRITE) != 0 {
            out_descs.push((addr, len));
        } else {
            let buf_off = gpa_to_off(ram_base, ram, addr, len)?;
            req.extend_from_slice(&ram.as_slice()[buf_off..buf_off + len]);
        }

        if (flags & VRING_DESC_F_NEXT) == 0 {
            break;
        }
        idx = next;
    }

    Ok((req, out_descs))
}

fn write_reply(
    ram_base: u64,
    ram: &mut Mapping,
    out_descs: &[(u64, usize)],
    reply: &[u8],
    dirty: &mut Vec<usize>,
) -> Result<usize> {
    let mut written = 0usize;
    for &(addr, len) in out_descs {
        if written >= reply.len() {
            break;
        }
        let chunk = (reply.len() - written).min(len);
        let off = gpa_to_off(ram_base, ram, addr, chunk)?;
        ram.as_mut_slice()[off..off + chunk].copy_from_slice(&reply[written..written + chunk]);
        record_dirty(dirty, off, chunk);
        written += chunk;
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAM_BASE: u64 = 0x4000_0000;
    const COV_ADDR: u64 = 0x4fc0_0000;
    const COV_SIZE: u64 = 4 << 20;

    fn write_bytes(ram: &mut Mapping, gpa: u64, data: &[u8]) {
        let off = (gpa - RAM_BASE) as usize;
        ram.as_mut_slice()[off..off + data.len()].copy_from_slice(data);
    }

    fn read_bytes(ram: &Mapping, gpa: u64, len: usize) -> Vec<u8> {
        let off = (gpa - RAM_BASE) as usize;
        ram.as_slice()[off..off + len].to_vec()
    }

    #[derive(Clone, Copy)]
    struct TestQueue {
        desc: u64,
        avail: u64,
        used: u64,
    }

    fn setup_queue(vfs: &mut VirtioFs, ram: &mut Mapping, qsel: u32, q: TestQueue) {
        vfs.write(REG_QUEUE_SEL, u64::from(qsel), RAM_BASE, ram).unwrap();
        vfs.write(REG_QUEUE_NUM, 16, RAM_BASE, ram).unwrap();
        vfs.write(REG_QUEUE_DESC_LOW, q.desc & 0xffff_ffff, RAM_BASE, ram).unwrap();
        vfs.write(REG_QUEUE_DESC_HIGH, q.desc >> 32, RAM_BASE, ram).unwrap();
        vfs.write(REG_QUEUE_DRIVER_LOW, q.avail & 0xffff_ffff, RAM_BASE, ram).unwrap();
        vfs.write(REG_QUEUE_DRIVER_HIGH, q.avail >> 32, RAM_BASE, ram).unwrap();
        vfs.write(REG_QUEUE_DEVICE_LOW, q.used & 0xffff_ffff, RAM_BASE, ram).unwrap();
        vfs.write(REG_QUEUE_DEVICE_HIGH, q.used >> 32, RAM_BASE, ram).unwrap();
        vfs.write(REG_QUEUE_READY, 1, RAM_BASE, ram).unwrap();
    }

    fn submit_fuse(
        vfs: &mut VirtioFs,
        ram: &mut Mapping,
        q: TestQueue,
        slot: u16,
        opcode: u32,
        nodeid: u64,
        body: &[u8],
    ) -> (i32, Vec<u8>, MmioWriteOutcome) {
        let req_gpa = RAM_BASE + 0x10_0000;
        let resp_gpa = RAM_BASE + 0x11_0000;
        let req_len = FUSE_IN_HEADER_LEN + body.len();
        let mut req = vec![0u8; req_len];
        req[0..4].copy_from_slice(&(req_len as u32).to_le_bytes());
        req[4..8].copy_from_slice(&opcode.to_le_bytes());
        req[8..16].copy_from_slice(&u64::from(slot + 1).to_le_bytes());
        req[16..24].copy_from_slice(&nodeid.to_le_bytes());
        req[FUSE_IN_HEADER_LEN..].copy_from_slice(body);
        write_bytes(ram, req_gpa, &req);
        write_bytes(ram, resp_gpa, &[0u8; 256]);

        let mut d0 = [0u8; 16];
        d0[0..8].copy_from_slice(&req_gpa.to_le_bytes());
        d0[8..12].copy_from_slice(&(req.len() as u32).to_le_bytes());
        d0[12..14].copy_from_slice(&VRING_DESC_F_NEXT.to_le_bytes());
        d0[14..16].copy_from_slice(&1u16.to_le_bytes());
        write_bytes(ram, q.desc, &d0);

        let mut d1 = [0u8; 16];
        d1[0..8].copy_from_slice(&resp_gpa.to_le_bytes());
        d1[8..12].copy_from_slice(&256u32.to_le_bytes());
        d1[12..14].copy_from_slice(&VRING_DESC_F_WRITE.to_le_bytes());
        write_bytes(ram, q.desc + 16, &d1);

        write_bytes(ram, q.avail + 4 + u64::from(slot % 16) * 2, &0u16.to_le_bytes());
        write_bytes(ram, q.avail + 2, &(slot + 1).to_le_bytes());

        let outcome = vfs.write(REG_QUEUE_NOTIFY, 1, RAM_BASE, ram).unwrap();
        let used_idx = u16::from_le_bytes(read_bytes(ram, q.used + 2, 2).try_into().unwrap());
        assert_eq!(used_idx, slot + 1);

        let hdr = read_bytes(ram, resp_gpa, FUSE_OUT_HEADER_LEN);
        let total = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
        let err = i32::from_le_bytes(hdr[4..8].try_into().unwrap());
        let payload = read_bytes(ram, resp_gpa + FUSE_OUT_HEADER_LEN as u64, total - FUSE_OUT_HEADER_LEN);
        (err, payload, outcome)
    }

    #[test]
    fn virtio_fs_shm_and_fuse_dax_lifecycle() {
        let mut ram = Mapping::anonymous(16 << 20).unwrap();
        let mut vfs = VirtioFs::new(COV_ADDR, COV_SIZE);

        assert_eq!(vfs.read(REG_MAGIC, 4), u64::from(VIRTIO_MMIO_MAGIC));
        assert_eq!(vfs.read(REG_VERSION, 4), 2);
        assert_eq!(vfs.read(REG_DEVICE_ID, 4), u64::from(VIRTIO_ID_FS));
        assert_eq!(vfs.read(REG_CONFIG_BASE, 4), u64::from(u32::from_le_bytes(*b"rewi")));

        vfs.write(REG_SHM_SEL, 0, RAM_BASE, &mut ram).unwrap();
        let shm_len = vfs.read(REG_SHM_LEN_LOW, 4) | (vfs.read(REG_SHM_LEN_HIGH, 4) << 32);
        let shm_base = vfs.read(REG_SHM_BASE_LOW, 4) | (vfs.read(REG_SHM_BASE_HIGH, 4) << 32);
        assert_eq!(shm_len, COV_SIZE);
        assert_eq!(shm_base, COV_ADDR);

        vfs.write(REG_SHM_SEL, 1, RAM_BASE, &mut ram).unwrap();
        assert_eq!(vfs.read(REG_SHM_LEN_LOW, 4), u64::from(u32::MAX));

        let q = TestQueue {
            desc: RAM_BASE + 0x1_0000,
            avail: RAM_BASE + 0x2_0000,
            used: RAM_BASE + 0x3_0000,
        };
        setup_queue(&mut vfs, &mut ram, 1, q);

        let mut init_body = [0u8; 16];
        init_body[0..4].copy_from_slice(&FUSE_KERNEL_VERSION.to_le_bytes());
        init_body[4..8].copy_from_slice(&41u32.to_le_bytes());
        let (err, _, out) = submit_fuse(&mut vfs, &mut ram, q, 0, FUSE_INIT, 0, &init_body);
        assert_eq!(err, 0);
        assert_eq!(out.irq_level, Some(true));
        vfs.write(REG_INTERRUPT_ACK, INT_VRING as u64, RAM_BASE, &mut ram).unwrap();

        let (err, _, _) = submit_fuse(&mut vfs, &mut ram, q, 1, FUSE_LOOKUP, FUSE_ROOT_ID, b"nope\0");
        assert_eq!(err, -ENOENT);

        let (err, entry, _) = submit_fuse(&mut vfs, &mut ram, q, 2, FUSE_LOOKUP, FUSE_ROOT_ID, b"cov\0");
        assert_eq!(err, 0);
        let nodeid = u64::from_le_bytes(entry[0..8].try_into().unwrap());
        assert_eq!(nodeid, FUSE_COV_ID);

        let (err, open_out, _) = submit_fuse(&mut vfs, &mut ram, q, 3, FUSE_OPEN, FUSE_COV_ID, &[0u8; 8]);
        assert_eq!(err, 0);
        let fh = u64::from_le_bytes(open_out[0..8].try_into().unwrap());

        let mut map_in = [0u8; 40];
        map_in[0..8].copy_from_slice(&fh.to_le_bytes());
        map_in[8..16].copy_from_slice(&0u64.to_le_bytes());
        map_in[16..24].copy_from_slice(&(2u64 << 20).to_le_bytes());
        map_in[32..40].copy_from_slice(&0u64.to_le_bytes());
        let (err, _, out) = submit_fuse(&mut vfs, &mut ram, q, 4, FUSE_SETUPMAPPING, FUSE_COV_ID, &map_in);
        assert_eq!(err, 0);
        assert!(out.dax_remaps.is_empty());

        // Non-identity DAX mapping emits a remap request; out-of-bounds fails with -EINVAL.
        map_in[8..16].copy_from_slice(&(2u64 << 20).to_le_bytes());
        map_in[32..40].copy_from_slice(&0u64.to_le_bytes());
        let (err, _, out) = submit_fuse(&mut vfs, &mut ram, q, 5, FUSE_SETUPMAPPING, FUSE_COV_ID, &map_in);
        assert_eq!(err, 0);
        assert_eq!(out.dax_remaps.len(), 1);

        map_in[16..24].copy_from_slice(&(8u64 << 20).to_le_bytes());
        let (err, _, _) = submit_fuse(&mut vfs, &mut ram, q, 6, FUSE_SETUPMAPPING, FUSE_COV_ID, &map_in);
        assert_eq!(err, -EINVAL);
    }
}
