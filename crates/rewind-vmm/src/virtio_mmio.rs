//! Shared VirtIO-MMIO v2 split-virtqueue transport helpers.
//!
//! Every VirtIO-MMIO device (`virtio-fs`, `virtio-vsock`, `virtio-net`,
//! `virtio-gpu`, `virtio-input`) validates descriptor indices, chain
//! termination, guest physical address bounds (including the x86_64 32-bit
//! MMIO hole), cumulative byte budgets, and writable capacity before mutating
//! guest RAM through this single seam.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::memory::Mapping;

/// x86_64 32-bit MMIO hole `[X86_RAM_MAX, X86_HIGH_RAM_START)` excluded when `ram_base == 0`.
const X86_RAM_MAX: u64 = 0xc000_0000;
const X86_HIGH_RAM_START: u64 = 0x1_0000_0000;

#[cfg(target_arch = "x86_64")]
const _: () = {
    assert!(X86_RAM_MAX == crate::layout::RAM_MAX);
    assert!(X86_HIGH_RAM_START == crate::layout::HIGH_RAM_START);
};

pub const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976;
pub const VIRTIO_MMIO_VERSION: u32 = 2;
pub const VIRTIO_VENDOR_ID: u32 = 0x5257_4e44; // "RWND"

pub const VIRTIO_F_VERSION_1_HIGH: u32 = 1 << 0;
pub const VIRTIO_F_VERSION_1: u64 = 1u64 << 32;

pub const INT_VRING: u32 = 1 << 0;
pub const INT_CONFIG: u32 = 1 << 1;

pub const STATUS_DRIVER_OK: u32 = 1 << 2;
pub const STATUS_FEATURES_OK: u32 = 1 << 3;

/// Computes the next `REG_STATUS` value for a non-zero status write, enforcing
/// VirtIO 1.2 feature negotiation (`FEATURES_OK` is cleared if the driver did
/// not accept `VIRTIO_F_VERSION_1` or requested unoffered feature bits).
pub fn negotiate_status(value: u32, driver_features: u64, offered_features: u64) -> u32 {
    if (value & STATUS_FEATURES_OK) != 0
        && ((driver_features & VIRTIO_F_VERSION_1) == 0
            || (driver_features & !offered_features) != 0)
    {
        value & !STATUS_FEATURES_OK
    } else {
        value
    }
}

/// Validates a synchronous device's snapshotted vring invariants shared by
/// restore and `rewind gc`.
pub fn validate_sync_vring(
    dev_name: &str,
    idx: usize,
    q: &VringState,
    max_num: u32,
) -> Result<()> {
    if q.ready && !q.is_valid(max_num) {
        bail!("{dev_name} snapshot queue {idx} has invalid ready size {}", q.num);
    }
    if q.next_avail != q.next_used {
        bail!(
            "{dev_name} snapshot queue {idx} cursor mismatch (next_avail={} != next_used={})",
            q.next_avail,
            q.next_used
        );
    }
    Ok(())
}

pub const VRING_DESC_F_NEXT: u16 = 1 << 0;
pub const VRING_DESC_F_WRITE: u16 = 1 << 1;

pub const REG_MAGIC: u16 = 0x000;
pub const REG_VERSION: u16 = 0x004;
pub const REG_DEVICE_ID: u16 = 0x008;
pub const REG_VENDOR_ID: u16 = 0x00c;
pub const REG_DEVICE_FEATURES: u16 = 0x010;
pub const REG_DEVICE_FEATURES_SEL: u16 = 0x014;
pub const REG_DRIVER_FEATURES: u16 = 0x020;
pub const REG_DRIVER_FEATURES_SEL: u16 = 0x024;
pub const REG_QUEUE_SEL: u16 = 0x030;
pub const REG_QUEUE_NUM_MAX: u16 = 0x034;
pub const REG_QUEUE_NUM: u16 = 0x038;
pub const REG_QUEUE_READY: u16 = 0x044;
pub const REG_QUEUE_NOTIFY: u16 = 0x050;
pub const REG_INTERRUPT_STATUS: u16 = 0x060;
pub const REG_INTERRUPT_ACK: u16 = 0x064;
pub const REG_STATUS: u16 = 0x070;
pub const REG_QUEUE_DESC_LOW: u16 = 0x080;
pub const REG_QUEUE_DESC_HIGH: u16 = 0x084;
pub const REG_QUEUE_DRIVER_LOW: u16 = 0x090;
pub const REG_QUEUE_DRIVER_HIGH: u16 = 0x094;
pub const REG_QUEUE_DEVICE_LOW: u16 = 0x0a0;
pub const REG_QUEUE_DEVICE_HIGH: u16 = 0x0a4;
pub const REG_SHM_SEL: u16 = 0x0ac;
pub const REG_SHM_LEN_LOW: u16 = 0x0b0;
pub const REG_SHM_LEN_HIGH: u16 = 0x0b4;
pub const REG_SHM_BASE_LOW: u16 = 0x0b8;
pub const REG_SHM_BASE_HIGH: u16 = 0x0bc;
pub const REG_CONFIG_GENERATION: u16 = 0x0fc;
pub const REG_CONFIG_BASE: u16 = 0x100;

/// Maximum split-virtqueue size supported by the cycle-detection bitmap.
pub const MAX_SUPPORTED_QUEUE_NUM: u32 = 256;

/// Serializable split-virtqueue state shared by all VirtIO-MMIO devices.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VringState {
    pub num: u32,
    pub ready: bool,
    pub desc_addr: u64,
    pub driver_addr: u64,
    pub device_addr: u64,
    pub next_avail: u16,
    pub next_used: u16,
}

impl VringState {
    /// Resets queue state back to power-on defaults.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Returns true if the queue is ready and configured with a valid
    /// power-of-two size within `1..=max_num`.
    pub fn is_valid(&self, max_num: u32) -> bool {
        let cap = max_num.min(MAX_SUPPORTED_QUEUE_NUM);
        self.ready && self.num > 0 && self.num <= cap && self.num.is_power_of_two()
    }
}

/// Decoded split-virtqueue descriptor entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Desc {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

/// Updates the low 32 bits of a selected queue's 64-bit register.
pub fn set_low<const N: usize>(
    queues: &mut [VringState; N],
    sel: u32,
    field: impl FnOnce(&mut VringState) -> &mut u64,
    v: u32,
) {
    if let Some(q) = queues.get_mut(sel as usize) {
        let f = field(q);
        *f = (*f & !0xffff_ffff) | u64::from(v);
    }
}

/// Updates the high 32 bits of a selected queue's 64-bit register.
pub fn set_high<const N: usize>(
    queues: &mut [VringState; N],
    sel: u32,
    field: impl FnOnce(&mut VringState) -> &mut u64,
    v: u32,
) {
    if let Some(q) = queues.get_mut(sel as usize) {
        let f = field(q);
        *f = (*f & 0xffff_ffff) | (u64::from(v) << 32);
    }
}

/// Validates that `[gpa, gpa + len)` lies inside mapped guest RAM and, on
/// x86_64 (`ram_base == 0`), does not touch the 32-bit MMIO hole
/// `[RAM_MAX, HIGH_RAM_START)`.
pub fn validate_gpa_range(
    ram_len: usize,
    ram_base: u64,
    gpa: u64,
    len: usize,
) -> Result<(usize, usize)> {
    let off_u64 = gpa
        .checked_sub(ram_base)
        .ok_or_else(|| anyhow::anyhow!("virtio GPA {gpa:#x} below ram_base {ram_base:#x}"))?;
    let len_u64 = u64::try_from(len)
        .map_err(|_| anyhow::anyhow!("virtio length {len} exceeds u64"))?;
    let end_gpa = gpa
        .checked_add(len_u64)
        .ok_or_else(|| anyhow::anyhow!("virtio GPA range overflow at {gpa:#x} + {len:#x}"))?;
    if ram_base == 0 && len > 0 && gpa < X86_HIGH_RAM_START && end_gpa > X86_RAM_MAX {
        bail!("virtio GPA range [{gpa:#x}, {end_gpa:#x}) intersects x86_64 MMIO hole");
    }
    let off = usize::try_from(off_u64)
        .map_err(|_| anyhow::anyhow!("virtio GPA offset {off_u64:#x} exceeds usize"))?;
    let end = off
        .checked_add(len)
        .ok_or_else(|| anyhow::anyhow!("virtio RAM offset overflow"))?;
    if end > ram_len {
        bail!("virtio GPA {gpa:#x}+{len:#x} exceeds guest RAM ({ram_len:#x})");
    }
    Ok((off, end))
}

/// Returns a validated read-only slice into guest RAM at `[gpa, gpa + len)`.
pub fn gpa_slice(ram: &Mapping, ram_base: u64, gpa: u64, len: usize) -> Result<&[u8]> {
    let slice = ram.as_slice();
    let (off, end) = validate_gpa_range(slice.len(), ram_base, gpa, len)?;
    Ok(&slice[off..end])
}

/// Returns a validated mutable slice into guest RAM at `[gpa, gpa + len)` and
/// marks the touched 4 KiB pages written so full keyframes capture them.
pub fn gpa_slice_mut(
    ram: &mut Mapping,
    ram_base: u64,
    gpa: u64,
    len: usize,
) -> Result<&mut [u8]> {
    let (off, end) = validate_gpa_range(ram.len(), ram_base, gpa, len)?;
    if len > 0 {
        let first = off / 4096;
        let last = (end - 1) / 4096;
        for p in first..=last {
            ram.mark_page(p);
        }
    }
    Ok(&mut ram.as_mut_slice()[off..end])
}

/// Records all 4 KiB RAM page indices touched by `[gpa, gpa + len)`.
pub fn record_dirty(dirty: &mut Vec<usize>, ram_base: u64, gpa: u64, len: usize) {
    if len == 0 {
        return;
    }
    let Some(off_u64) = gpa.checked_sub(ram_base) else {
        return;
    };
    let Ok(off) = usize::try_from(off_u64) else {
        return;
    };
    let Some(last_byte) = off.checked_add(len - 1) else {
        return;
    };
    let first = off / 4096;
    let last = last_byte / 4096;
    dirty.extend(first..=last);
}

/// Reads the driver's `avail.idx` for a validated queue.
pub fn read_avail_idx(
    q: &VringState,
    max_num: u32,
    ram_base: u64,
    ram: &Mapping,
) -> Result<u16> {
    if !q.is_valid(max_num) {
        bail!("virtqueue is not ready or has invalid size {}", q.num);
    }
    let addr = q
        .driver_addr
        .checked_add(2)
        .ok_or_else(|| anyhow::anyhow!("virtqueue avail.idx GPA overflow"))?;
    let b = gpa_slice(ram, ram_base, addr, 2)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

/// Reads the descriptor head index from `avail.ring[avail_idx % q.num]` and
/// verifies `head < q.num`.
pub fn read_avail_head(
    q: &VringState,
    max_num: u32,
    avail_idx: u16,
    ram_base: u64,
    ram: &Mapping,
) -> Result<u16> {
    if !q.is_valid(max_num) {
        bail!("virtqueue is not ready or has invalid size {}", q.num);
    }
    let slot = u64::from(avail_idx) % u64::from(q.num);
    let addr = q
        .driver_addr
        .checked_add(4)
        .and_then(|a| a.checked_add(slot * 2))
        .ok_or_else(|| anyhow::anyhow!("virtqueue avail.ring GPA overflow"))?;
    let b = gpa_slice(ram, ram_base, addr, 2)?;
    let head = u16::from_le_bytes([b[0], b[1]]);
    if u32::from(head) >= q.num {
        bail!("virtqueue avail head {head} out of range (q.num={})", q.num);
    }
    Ok(head)
}

/// Reads a single descriptor entry at `idx` after verifying `idx < q.num`.
pub fn read_desc(
    q: &VringState,
    max_num: u32,
    idx: u16,
    ram_base: u64,
    ram: &Mapping,
) -> Result<Desc> {
    if !q.is_valid(max_num) {
        bail!("virtqueue is not ready or has invalid size {}", q.num);
    }
    if u32::from(idx) >= q.num {
        bail!("virtqueue descriptor index {idx} out of range (q.num={})", q.num);
    }
    let addr = q
        .desc_addr
        .checked_add(u64::from(idx) * 16)
        .ok_or_else(|| anyhow::anyhow!("virtqueue descriptor table GPA overflow"))?;
    let d = gpa_slice(ram, ram_base, addr, 16)?;
    Ok(Desc {
        addr: u64::from_le_bytes([d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]]),
        len: u32::from_le_bytes([d[8], d[9], d[10], d[11]]),
        flags: u16::from_le_bytes([d[12], d[13]]),
        next: u16::from_le_bytes([d[14], d[15]]),
    })
}

/// Walks a descriptor chain starting at `head`, rejecting out-of-bounds
/// indices and cycles explicitly.
pub fn walk_chain(
    q: &VringState,
    max_num: u32,
    head: u16,
    ram_base: u64,
    ram: &Mapping,
) -> Result<Vec<Desc>> {
    if !q.is_valid(max_num) {
        bail!("virtqueue is not ready or has invalid size {}", q.num);
    }
    let mut visited = [0u64; 4]; // covers up to 256 descriptors
    let mut out = Vec::new();
    let mut idx = head;
    loop {
        if u32::from(idx) >= q.num {
            bail!("virtqueue descriptor index {idx} out of range (q.num={})", q.num);
        }
        let word = usize::from(idx) / 64;
        let bit = 1u64 << (usize::from(idx) % 64);
        if (visited[word] & bit) != 0 {
            bail!("virtqueue descriptor chain contains a cycle at index {idx}");
        }
        visited[word] |= bit;

        let d = read_desc(q, max_num, idx, ram_base, ram)?;
        out.push(d);
        if (d.flags & VRING_DESC_F_NEXT) == 0 {
            break;
        }
        idx = d.next;
    }
    Ok(out)
}

/// Reads all device-readable descriptors in `chain`, enforcing `max_bytes`
/// before allocating host memory.
pub fn read_chain_readable(
    chain: &[Desc],
    max_bytes: usize,
    ram_base: u64,
    ram: &Mapping,
) -> Result<Vec<u8>> {
    let mut total = 0usize;
    for d in chain {
        if (d.flags & VRING_DESC_F_WRITE) == 0 {
            let len = usize::try_from(d.len)
                .map_err(|_| anyhow::anyhow!("virtio descriptor length exceeds usize"))?;
            total = total
                .checked_add(len)
                .ok_or_else(|| anyhow::anyhow!("virtio readable chain length overflow"))?;
            if total > max_bytes {
                bail!("virtio readable chain {total} bytes exceeds budget {max_bytes}");
            }
            let _ = validate_gpa_range(ram.as_slice().len(), ram_base, d.addr, len)?;
        }
    }
    let mut out = Vec::with_capacity(total);
    for d in chain {
        if (d.flags & VRING_DESC_F_WRITE) == 0 {
            let slice = gpa_slice(ram, ram_base, d.addr, d.len as usize)?;
            out.extend_from_slice(slice);
        }
    }
    Ok(out)
}

/// Validates all device-readable descriptor GPAs in `chain` and returns the
/// total readable capacity in bytes without allocating host memory.
pub fn readable_capacity(chain: &[Desc], ram_base: u64, ram: &Mapping) -> Result<usize> {
    let ram_len = ram.as_slice().len();
    let mut total = 0usize;
    for d in chain {
        if (d.flags & VRING_DESC_F_WRITE) == 0 {
            let len = usize::try_from(d.len)
                .map_err(|_| anyhow::anyhow!("virtio descriptor length exceeds usize"))?;
            let _ = validate_gpa_range(ram_len, ram_base, d.addr, len)?;
            total = total
                .checked_add(len)
                .ok_or_else(|| anyhow::anyhow!("virtio readable chain length overflow"))?;
        }
    }
    Ok(total)
}

/// Validates all device-writable descriptor GPAs in `chain` and returns the
/// total writable capacity in bytes without mutating guest RAM.
pub fn writable_capacity(chain: &[Desc], ram_base: u64, ram: &Mapping) -> Result<usize> {
    let ram_len = ram.as_slice().len();
    let mut total = 0usize;
    for d in chain {
        if (d.flags & VRING_DESC_F_WRITE) != 0 {
            let len = usize::try_from(d.len)
                .map_err(|_| anyhow::anyhow!("virtio descriptor length exceeds usize"))?;
            let _ = validate_gpa_range(ram_len, ram_base, d.addr, len)?;
            total = total
                .checked_add(len)
                .ok_or_else(|| anyhow::anyhow!("virtio writable chain length overflow"))?;
        }
    }
    Ok(total)
}

/// Preflights `chain` for `data.len()` writable bytes and valid GPAs; if the
/// chain is too small, returns `Ok(false)` without mutating guest RAM.
/// Otherwise writes all of `data`, records `dirty`, and returns `Ok(true)`.
pub fn write_chain_exact(
    chain: &[Desc],
    data: &[u8],
    ram_base: u64,
    ram: &mut Mapping,
    dirty: &mut Vec<usize>,
) -> Result<bool> {
    let cap = writable_capacity(chain, ram_base, ram)?;
    if cap < data.len() {
        return Ok(false);
    }
    let mut off = 0usize;
    for d in chain {
        if off >= data.len() {
            break;
        }
        if (d.flags & VRING_DESC_F_WRITE) != 0 {
            let take = (d.len as usize).min(data.len() - off);
            if take > 0 {
                let dst = gpa_slice_mut(ram, ram_base, d.addr, take)?;
                dst.copy_from_slice(&data[off..off + take]);
                record_dirty(dirty, ram_base, d.addr, take);
                off += take;
            }
        }
    }
    Ok(true)
}

/// Validates all writable descriptor GPAs up front and writes up to
/// `min(data.len(), writable_capacity)` bytes into `chain`, returning the
/// number of bytes written.
pub fn write_chain_prefix(
    chain: &[Desc],
    data: &[u8],
    ram_base: u64,
    ram: &mut Mapping,
    dirty: &mut Vec<usize>,
) -> Result<usize> {
    let _ = writable_capacity(chain, ram_base, ram)?;
    let mut off = 0usize;
    for d in chain {
        if off >= data.len() {
            break;
        }
        if (d.flags & VRING_DESC_F_WRITE) != 0 {
            let take = (d.len as usize).min(data.len() - off);
            if take > 0 {
                let dst = gpa_slice_mut(ram, ram_base, d.addr, take)?;
                dst.copy_from_slice(&data[off..off + take]);
                record_dirty(dirty, ram_base, d.addr, take);
                off += take;
            }
        }
    }
    Ok(off)
}

/// Validates all writable descriptor GPAs up front and writes a single byte at
/// `byte_offset` within the concatenated writable portion of `chain`.
pub fn write_chain_byte_at(
    chain: &[Desc],
    byte_offset: usize,
    value: u8,
    ram_base: u64,
    ram: &mut Mapping,
    dirty: &mut Vec<usize>,
) -> Result<()> {
    let cap = writable_capacity(chain, ram_base, ram)?;
    if byte_offset >= cap {
        bail!(
            "virtio writable offset {byte_offset} out of bounds for capacity {cap}"
        );
    }
    let mut cursor = 0usize;
    for d in chain {
        if (d.flags & VRING_DESC_F_WRITE) == 0 {
            continue;
        }
        let len = d.len as usize;
        if byte_offset < cursor + len {
            let gpa = d
                .addr
                .checked_add((byte_offset - cursor) as u64)
                .ok_or_else(|| anyhow::anyhow!("virtio writable byte GPA overflow"))?;
            let dst = gpa_slice_mut(ram, ram_base, gpa, 1)?;
            dst[0] = value;
            record_dirty(dirty, ram_base, gpa, 1);
            return Ok(());
        }
        cursor += len;
    }
    bail!("virtio writable offset {byte_offset} not found in chain")
}

/// Reads `avail.idx` and returns the number of pending entries, rejecting an
/// overrun (`avail_idx - next_avail > q.num`) that would replay stale entries.
pub fn check_avail_pending(
    q: &VringState,
    max_num: u32,
    ram_base: u64,
    ram: &Mapping,
) -> Result<u16> {
    let avail_idx = read_avail_idx(q, max_num, ram_base, ram)?;
    let pending = avail_idx.wrapping_sub(q.next_avail);
    if u32::from(pending) > q.num {
        bail!(
            "virtqueue avail overrun: pending={pending} exceeds queue size {}",
            q.num
        );
    }
    Ok(pending)
}

/// Validates that `push_used` at `q.next_used.wrapping_add(offset)` will land
/// inside guest RAM without mutating any state.
pub fn preflight_push_used_at(
    q: &VringState,
    max_num: u32,
    offset: u16,
    ram_base: u64,
    ram: &Mapping,
) -> Result<()> {
    if !q.is_valid(max_num) {
        bail!("virtqueue is not ready or has invalid size {}", q.num);
    }
    let slot = u64::from(q.next_used.wrapping_add(offset)) % u64::from(q.num);
    let elem_addr = q
        .device_addr
        .checked_add(4)
        .and_then(|a| a.checked_add(slot * 8))
        .ok_or_else(|| anyhow::anyhow!("virtqueue used.ring GPA overflow"))?;
    let idx_addr = q
        .device_addr
        .checked_add(2)
        .ok_or_else(|| anyhow::anyhow!("virtqueue used.idx GPA overflow"))?;
    let ram_len = ram.as_slice().len();
    let _ = validate_gpa_range(ram_len, ram_base, elem_addr, 8)?;
    let _ = validate_gpa_range(ram_len, ram_base, idx_addr, 2)?;
    Ok(())
}

/// Appends `(head, used_len)` to `used.ring` and advances `used.idx` using the
/// device-owned `q.next_used` counter (never trusting guest-writable `used.idx`).
pub fn push_used(
    q: &mut VringState,
    max_num: u32,
    head: u16,
    used_len: u32,
    ram_base: u64,
    ram: &mut Mapping,
    dirty: &mut Vec<usize>,
) -> Result<()> {
    if !q.is_valid(max_num) {
        bail!("virtqueue is not ready or has invalid size {}", q.num);
    }
    let slot = u64::from(q.next_used) % u64::from(q.num);
    let elem_addr = q
        .device_addr
        .checked_add(4)
        .and_then(|a| a.checked_add(slot * 8))
        .ok_or_else(|| anyhow::anyhow!("virtqueue used.ring GPA overflow"))?;
    let idx_addr = q
        .device_addr
        .checked_add(2)
        .ok_or_else(|| anyhow::anyhow!("virtqueue used.idx GPA overflow"))?;
    // Validate both targets before writing either.
    let ram_len = ram.as_slice().len();
    let _ = validate_gpa_range(ram_len, ram_base, elem_addr, 8)?;
    let _ = validate_gpa_range(ram_len, ram_base, idx_addr, 2)?;

    let mut elem = [0u8; 8];
    elem[0..4].copy_from_slice(&u32::from(head).to_le_bytes());
    elem[4..8].copy_from_slice(&used_len.to_le_bytes());
    gpa_slice_mut(ram, ram_base, elem_addr, 8)?.copy_from_slice(&elem);
    record_dirty(dirty, ram_base, elem_addr, 8);

    q.next_used = q.next_used.wrapping_add(1);
    gpa_slice_mut(ram, ram_base, idx_addr, 2)?.copy_from_slice(&q.next_used.to_le_bytes());
    record_dirty(dirty, ram_base, idx_addr, 2);
    Ok(())
}

/// Restores `queues` from a snapshot slice, resetting any trailing queues if
/// the snapshot contained fewer queues than the device owns.
pub fn restore_queues<const N: usize>(dst: &mut [VringState; N], src: &[VringState]) {
    for q in dst.iter_mut() {
        q.reset();
    }
    for (q, saved) in dst.iter_mut().zip(src.iter()) {
        *q = saved.clone();
    }
}

/// Historical 6-device VirtIO-MMIO snapshot layout serialized in `.kf` v2,
/// `.ckf` v9, and saved cluster snapshots v9.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VirtioDevicesSnapshotV1 {
    pub fs: Option<crate::virtio_fs::VirtioFs>,
    pub vsock: Option<crate::virtio_vsock::VirtioVsockSnapshot>,
    pub net: Option<crate::virtio_net::VirtioNetSnapshot>,
    pub gpu: Option<crate::virtio_gpu::VirtioGpuSnapshot>,
    pub input_ptr: Option<crate::virtio_input::VirtioInputSnapshot>,
    pub input_kbd: Option<crate::virtio_input::VirtioInputSnapshot>,
}

impl From<VirtioDevicesSnapshotV1> for VirtioDevicesSnapshot {
    fn from(v1: VirtioDevicesSnapshotV1) -> Self {
        Self {
            fs: v1.fs,
            vsock: v1.vsock,
            net: v1.net,
            gpu: v1.gpu,
            input_ptr: v1.input_ptr,
            input_kbd: v1.input_kbd,
            blk: None,
            console: None,
            rng: None,
        }
    }
}

/// Platform-neutral snapshot of all optional VirtIO-MMIO devices attached to a
/// VM. Stored out-of-band in versioned keyframe/snapshot envelopes (`KEYFRAME_VERSION >= 2`,
/// `CKF_VERSION >= 9`, `SAVED_SNAP_VERSION >= 9`) so pre-VirtIO bincode streams
/// remain byte-for-byte decodable.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VirtioDevicesSnapshot {
    pub fs: Option<crate::virtio_fs::VirtioFs>,
    pub vsock: Option<crate::virtio_vsock::VirtioVsockSnapshot>,
    pub net: Option<crate::virtio_net::VirtioNetSnapshot>,
    pub gpu: Option<crate::virtio_gpu::VirtioGpuSnapshot>,
    pub input_ptr: Option<crate::virtio_input::VirtioInputSnapshot>,
    pub input_kbd: Option<crate::virtio_input::VirtioInputSnapshot>,
    pub blk: Option<crate::virtio_blk::VirtioBlkSnapshot>,
    pub console: Option<crate::virtio_console::VirtioConsoleSnapshot>,
    pub rng: Option<crate::virtio_rng::VirtioRngSnapshot>,
}

impl VirtioDevicesSnapshot {
    /// Returns true if no VirtIO devices are present in this snapshot.
    pub fn is_empty(&self) -> bool {
        self.fs.is_none()
            && self.vsock.is_none()
            && self.net.is_none()
            && self.gpu.is_none()
            && self.input_ptr.is_none()
            && self.input_kbd.is_none()
            && self.blk.is_none()
            && self.console.is_none()
            && self.rng.is_none()
    }

    /// Returns true if any v2 VirtIO devices (`blk`, `console`, `rng`) are present.
    pub fn has_v2_devices(&self) -> bool {
        self.blk.is_some() || self.console.is_some() || self.rng.is_some()
    }

    /// Projects this snapshot down to the 6-device v1 wire layout.
    pub fn to_v1(&self) -> VirtioDevicesSnapshotV1 {
        VirtioDevicesSnapshotV1 {
            fs: self.fs.clone(),
            vsock: self.vsock.clone(),
            net: self.net.clone(),
            gpu: self.gpu.clone(),
            input_ptr: self.input_ptr.clone(),
            input_kbd: self.input_kbd.clone(),
        }
    }

    /// Validates structural invariants of all serialized VirtIO device states
    /// (shared across restore paths and `rewind gc`).
    pub fn validate(&self) -> Result<()> {
        if let Some(fs) = self.fs.as_ref() {
            fs.validate(4096)?;
        }
        if let Some(vsock) = self.vsock.as_ref() {
            vsock.validate()?;
        }
        if let Some(blk) = self.blk.as_ref() {
            blk.validate()?;
        }
        if let Some(console) = self.console.as_ref() {
            console.validate()?;
        }
        if let Some(rng) = self.rng.as_ref() {
            rng.validate()?;
        }
        Ok(())
    }

    /// Deterministic named byte fields for whole-machine keyframe comparison
    /// (`Keyframe::state_differences` across x86_64 KVM, ARM64 KVM, and HVF).
    pub fn state_fields(&self) -> Vec<(String, Vec<u8>)> {
        let mut fields = Vec::new();
        fn push<T: Serialize>(out: &mut Vec<(String, Vec<u8>)>, name: &str, v: &Option<T>) {
            if let Some(item) = v
                && let Ok(bytes) = bincode::serialize(item)
            {
                out.push((name.to_string(), bytes));
            }
        }
        push(&mut fields, "virtio-fs", &self.fs);
        push(&mut fields, "virtio-vsock", &self.vsock);
        push(&mut fields, "virtio-net", &self.net);
        push(&mut fields, "virtio-gpu", &self.gpu);
        push(&mut fields, "virtio-input-ptr", &self.input_ptr);
        push(&mut fields, "virtio-input-kbd", &self.input_kbd);
        push(&mut fields, "virtio-blk", &self.blk);
        push(&mut fields, "virtio-console", &self.console);
        push(&mut fields, "virtio-rng", &self.rng);
        fields
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_x86_mmio_hole_and_non_power_of_two_queues() {
        // Low RAM below RAM_MAX is accepted; crossing into [RAM_MAX, HIGH_RAM_START) is rejected.
        let fake_span = (X86_HIGH_RAM_START + 0x20_0000) as usize;
        assert!(validate_gpa_range(fake_span, 0, X86_RAM_MAX - 4096, 4096).is_ok());
        assert!(validate_gpa_range(fake_span, 0, X86_RAM_MAX - 16, 32).is_err());
        assert!(validate_gpa_range(fake_span, 0, X86_RAM_MAX, 4096).is_err());
        assert!(validate_gpa_range(fake_span, 0, X86_HIGH_RAM_START - 4096, 4096).is_err());
        assert!(validate_gpa_range(fake_span, 0, X86_HIGH_RAM_START, 4096).is_ok());
        // ARM64 (ram_base != 0) is unaffected by x86_64 32-bit MMIO hole addresses.
        assert!(validate_gpa_range(0x1_0000_0000, 0x4000_0000, X86_RAM_MAX, 4096).is_ok());

        let mut q = VringState {
            num: 6,
            ready: true,
            ..Default::default()
        };
        assert!(!q.is_valid(64), "non-power-of-two queue size must be rejected");
        q.num = 8;
        assert!(q.is_valid(64));
    }

    #[test]
    fn rejects_descriptor_cycles_oob_heads_and_oversized_chains() {
        let mut ram = Mapping::anonymous(65536).unwrap();
        let q = VringState {
            num: 8,
            ready: true,
            desc_addr: 0x1000,
            driver_addr: 0x2000,
            device_addr: 0x3000,
            next_avail: 0,
            next_used: 0,
        };

        // OOB avail head (>= q.num)
        ram.as_mut_slice()[0x2004..0x2006].copy_from_slice(&9u16.to_le_bytes());
        assert!(read_avail_head(&q, 8, 0, 0, &ram).is_err());

        // 2-node cycle: 0 -> 1 -> 0
        let s = ram.as_mut_slice();
        s[0x1000..0x1008].copy_from_slice(&0x4000u64.to_le_bytes());
        s[0x1008..0x100c].copy_from_slice(&16u32.to_le_bytes());
        s[0x100c..0x100e].copy_from_slice(&VRING_DESC_F_NEXT.to_le_bytes());
        s[0x100e..0x1010].copy_from_slice(&1u16.to_le_bytes());
        s[0x1010..0x1018].copy_from_slice(&0x4010u64.to_le_bytes());
        s[0x1018..0x101c].copy_from_slice(&16u32.to_le_bytes());
        s[0x101c..0x101e].copy_from_slice(&VRING_DESC_F_NEXT.to_le_bytes());
        s[0x101e..0x1020].copy_from_slice(&0u16.to_le_bytes());
        assert!(walk_chain(&q, 8, 0, 0, &ram).is_err());

        // Break cycle and verify byte budget rejection before allocation.
        ram.as_mut_slice()[0x101c..0x101e].copy_from_slice(&0u16.to_le_bytes());
        let chain = walk_chain(&q, 8, 0, 0, &ram).unwrap();
        assert_eq!(chain.len(), 2);
        assert!(read_chain_readable(&chain, 16, 0, &ram).is_err());
        assert_eq!(read_chain_readable(&chain, 32, 0, &ram).unwrap().len(), 32);
    }

    #[test]
    fn keyframe_state_differences_detects_virtio_changes() {
        #[cfg(target_arch = "x86_64")]
        let blank = || crate::snapshot::tests::with_cpu(&kvm_bindings::kvm_regs::default(), &[]);
        #[cfg(not(target_arch = "x86_64"))]
        let blank = crate::snapshot::Keyframe::default;

        let mut a = blank();
        let mut b = blank();
        a.set_virtio_state(VirtioDevicesSnapshot {
            vsock: Some(crate::virtio_vsock::VirtioVsock::default().snapshot()),
            console: Some(crate::virtio_console::VirtioConsole::new().snapshot()),
            rng: Some(crate::virtio_rng::VirtioRng::new([1u8; 32]).snapshot()),
            ..Default::default()
        });
        b.set_virtio_state(VirtioDevicesSnapshot {
            vsock: Some(crate::virtio_vsock::VirtioVsock::default().snapshot()),
            console: Some(crate::virtio_console::VirtioConsole::new().snapshot()),
            rng: Some(crate::virtio_rng::VirtioRng::new([2u8; 32]).snapshot()),
            ..Default::default()
        });
        assert!(a.state_differences(&a).unwrap().is_empty());
        let diffs = a.state_differences(&b).unwrap();
        assert!(
            diffs.iter().any(|d| d.name == "virtio-rng"),
            "expected virtio-rng diff, got {diffs:?}"
        );
    }
}
