//! VirtIO-MMIO v2 `virtio-input` device for deterministic HID input.
//!
//! Replaces the custom `rewind_shared.hid_ring` / `PENDING_HID` driver with
//! standard VirtIO-MMIO v2 input devices (`DEVICE_ID = 18`):
//! - Pointer (`VirtioInputKind::Pointer`): `EV_KEY` (`BTN_LEFT`..`BTN_MIDDLE`)
//!   and `EV_ABS` (`ABS_X`, `ABS_Y` in `0..=32767`).
//! - Keyboard (`VirtioInputKind::Keyboard`): `EV_KEY` (keycodes `1..=255`).

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::memory::Mapping;
use crate::net::HidEvent;

const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976;
const VIRTIO_MMIO_VERSION: u32 = 2;
const VIRTIO_ID_INPUT: u32 = 18;
const VIRTIO_VENDOR_ID: u32 = 0x5257_4e44;

const VIRTIO_F_VERSION_1_HIGH: u32 = 1 << 0;

const QUEUE_NUM_MAX: u32 = 64;
const INT_VRING: u32 = 1 << 0;

const VRING_DESC_F_NEXT: u16 = 1 << 0;
const VRING_DESC_F_WRITE: u16 = 1 << 1;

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
const REG_CONFIG_GENERATION: u16 = 0x0fc;
const REG_CONFIG_BASE: u16 = 0x100;

const CFG_ID_NAME: u8 = 0x01;
const CFG_ID_DEVIDS: u8 = 0x03;
const CFG_PROP_BITS: u8 = 0x10;
const CFG_EV_BITS: u8 = 0x11;
const CFG_ABS_INFO: u8 = 0x12;

const EV_SYN: u8 = 0x00;
const EV_KEY: u8 = 0x01;
const EV_REL: u8 = 0x02;
const EV_ABS: u8 = 0x03;

const REL_HWHEEL: usize = 0x06;
const REL_WHEEL: usize = 0x08;
const ABS_X: u8 = 0x00;
const ABS_Y: u8 = 0x01;
const BTN_LEFT: usize = 0x110;
const BTN_RIGHT: usize = 0x111;
const BTN_MIDDLE: usize = 0x112;

/// Role of a `virtio-input` device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VirtioInputKind {
    Pointer,
    Keyboard,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct VringState {
    num: u32,
    ready: bool,
    desc_addr: u64,
    driver_addr: u64,
    device_addr: u64,
    next_avail: u16,
    next_used: u16,
}

/// Outcome of a `virtio-input` MMIO write or event injection.
#[derive(Clone, Debug, Default)]
pub struct InputWriteOutcome {
    pub irq_level: bool,
    pub dirty_pages: Vec<usize>,
}

/// Complete serializable state of [`VirtioInput`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtioInputSnapshot {
    kind: VirtioInputKind,
    select: u8,
    subsel: u8,
    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    interrupt_status: u32,
    queues: Vec<VringState>,
}

/// VirtIO-MMIO v2 `virtio-input` device.
#[derive(Clone, Debug)]
pub struct VirtioInput {
    kind: VirtioInputKind,
    select: u8,
    subsel: u8,
    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    interrupt_status: u32,
    /// Queue 0 = eventq, Queue 1 = statusq.
    queues: [VringState; 2],
}

impl VirtioInput {
    /// Creates a new `virtio-input` device (`Pointer` or `Keyboard`).
    pub fn new(kind: VirtioInputKind) -> Self {
        Self {
            kind,
            select: 0,
            subsel: 0,
            status: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            interrupt_status: 0,
            queues: [VringState::default(), VringState::default()],
        }
    }

    /// Captures a deterministic snapshot of the device state.
    pub fn snapshot(&self) -> VirtioInputSnapshot {
        VirtioInputSnapshot {
            kind: self.kind,
            select: self.select,
            subsel: self.subsel,
            status: self.status,
            device_features_sel: self.device_features_sel,
            driver_features_sel: self.driver_features_sel,
            driver_features: self.driver_features,
            queue_sel: self.queue_sel,
            interrupt_status: self.interrupt_status,
            queues: self.queues.to_vec(),
        }
    }

    /// Restores device state from a snapshot.
    pub fn restore(&mut self, snap: &VirtioInputSnapshot) {
        self.kind = snap.kind;
        self.select = snap.select;
        self.subsel = snap.subsel;
        self.status = snap.status;
        self.device_features_sel = snap.device_features_sel;
        self.driver_features_sel = snap.driver_features_sel;
        self.driver_features = snap.driver_features;
        self.queue_sel = snap.queue_sel;
        self.interrupt_status = snap.interrupt_status;
        for (dst, src) in self.queues.iter_mut().zip(snap.queues.iter()) {
            *dst = src.clone();
        }
    }

    /// Returns whether `ev` belongs to this input device (`Pointer` vs `Keyboard`).
    pub fn matches_event(&self, ev: &HidEvent) -> bool {
        let is_ptr = u32::from(ev.kind) == u32::from(EV_ABS)
            || u32::from(ev.kind) == u32::from(EV_REL)
            || (u32::from(ev.kind) == u32::from(EV_KEY)
                && matches!(usize::from(ev.code), BTN_LEFT..=BTN_MIDDLE));
        match self.kind {
            VirtioInputKind::Pointer => is_ptr || ev.kind == u16::from(EV_SYN),
            VirtioInputKind::Keyboard => !is_ptr || ev.kind == u16::from(EV_SYN),
        }
    }

    /// Pushes `events` into the guest `eventq` ring.
    pub fn push_events(
        &mut self,
        events: &[HidEvent],
        ram_base: u64,
        ram: &mut Mapping,
    ) -> Result<InputWriteOutcome> {
        let q = &self.queues[0];
        if !q.ready || q.num == 0 || events.is_empty() {
            return Ok(InputWriteOutcome::default());
        }
        let q_num = q.num as u16;
        let desc_addr = q.desc_addr;
        let driver_addr = q.driver_addr;
        let device_addr = q.device_addr;

        let mut dirty_pages = Vec::new();
        let mut pushed = false;
        for ev in events {
            let avail_idx = read_u16(ram, ram_base, driver_addr + 2)?;
            if self.queues[0].next_avail == avail_idx {
                break;
            }
            let ring_slot = self.queues[0].next_avail % q_num;
            let head = read_u16(ram, ram_base, driver_addr + 4 + u64::from(ring_slot) * 2)?;

            let mut pkt = [0u8; 8];
            pkt[0..2].copy_from_slice(&ev.kind.to_le_bytes());
            pkt[2..4].copy_from_slice(&ev.code.to_le_bytes());
            pkt[4..8].copy_from_slice(&ev.value.to_le_bytes());

            let written = write_desc_chain(ram, ram_base, desc_addr, q_num, head, &pkt, &mut dirty_pages)?;
            if written < 8 {
                break;
            }
            self.queues[0].next_avail = self.queues[0].next_avail.wrapping_add(1);

            let used_idx = self.queues[0].next_used;
            let used_slot = used_idx % q_num;
            let elem_addr = device_addr + 4 + u64::from(used_slot) * 8;
            write_u32(ram, ram_base, elem_addr, u32::from(head), &mut dirty_pages)?;
            write_u32(ram, ram_base, elem_addr + 4, 8, &mut dirty_pages)?;
            let next_used = used_idx.wrapping_add(1);
            self.queues[0].next_used = next_used;
            write_u16(ram, ram_base, device_addr + 2, next_used, &mut dirty_pages)?;
            pushed = true;
        }
        if pushed {
            self.interrupt_status |= INT_VRING;
        }
        Ok(InputWriteOutcome {
            irq_level: self.interrupt_status != 0,
            dirty_pages,
        })
    }

    fn build_config(&self) -> [u8; 136] {
        let mut cfg = [0u8; 136];
        cfg[0] = self.select;
        cfg[1] = self.subsel;
        let payload = &mut cfg[8..];
        let size: u8 = match self.select {
            CFG_ID_NAME => {
                let name: &[u8] = match self.kind {
                    VirtioInputKind::Pointer => b"Rewind VirtIO Pointer",
                    VirtioInputKind::Keyboard => b"Rewind VirtIO Keyboard",
                };
                payload[..name.len()].copy_from_slice(name);
                name.len() as u8
            }
            CFG_ID_DEVIDS => {
                payload[0..2].copy_from_slice(&0x0006u16.to_le_bytes()); // BUS_VIRTUAL
                payload[2..4].copy_from_slice(&0x5257u16.to_le_bytes());
                let prod: u16 = match self.kind {
                    VirtioInputKind::Pointer => 1,
                    VirtioInputKind::Keyboard => 2,
                };
                payload[4..6].copy_from_slice(&prod.to_le_bytes());
                payload[6..8].copy_from_slice(&1u16.to_le_bytes());
                8
            }
            CFG_PROP_BITS => 0,
            CFG_EV_BITS => match (self.kind, self.subsel) {
                (VirtioInputKind::Pointer, 0) => {
                    set_bit(payload, usize::from(EV_SYN));
                    set_bit(payload, usize::from(EV_KEY));
                    set_bit(payload, usize::from(EV_REL));
                    set_bit(payload, usize::from(EV_ABS));
                    1
                }
                (VirtioInputKind::Pointer, EV_REL) => {
                    set_bit(payload, REL_HWHEEL);
                    set_bit(payload, REL_WHEEL);
                    2
                }
                (VirtioInputKind::Pointer, EV_KEY) => {
                    set_bit(payload, BTN_LEFT);
                    set_bit(payload, BTN_RIGHT);
                    set_bit(payload, BTN_MIDDLE);
                    ((BTN_MIDDLE / 8) + 1) as u8
                }
                (VirtioInputKind::Pointer, EV_ABS) => {
                    set_bit(payload, usize::from(ABS_X));
                    set_bit(payload, usize::from(ABS_Y));
                    1
                }
                (VirtioInputKind::Keyboard, 0) => {
                    set_bit(payload, usize::from(EV_SYN));
                    set_bit(payload, usize::from(EV_KEY));
                    1
                }
                (VirtioInputKind::Keyboard, EV_KEY) => {
                    for k in 1usize..=255 {
                        set_bit(payload, k);
                    }
                    32
                }
                _ => 0,
            },
            CFG_ABS_INFO
                if self.kind == VirtioInputKind::Pointer
                    && (self.subsel == ABS_X || self.subsel == ABS_Y) =>
            {
                payload[0..4].copy_from_slice(&0i32.to_le_bytes());
                payload[4..8].copy_from_slice(&32767i32.to_le_bytes());
                20
            }
            _ => 0,
        };
        cfg[2] = size;
        cfg
    }

    /// Reads a VirtIO-MMIO register at `offset`.
    pub fn read(&self, offset: u16, size: usize) -> u64 {
        if offset >= REG_CONFIG_BASE {
            let cfg = self.build_config();
            let cfg_off = usize::from(offset - REG_CONFIG_BASE);
            let mut val = 0u64;
            for i in 0..size.min(8) {
                if let Some(&b) = cfg.get(cfg_off + i) {
                    val |= u64::from(b) << (i * 8);
                }
            }
            return val;
        }

        let val = match offset {
            REG_MAGIC => VIRTIO_MMIO_MAGIC,
            REG_VERSION => VIRTIO_MMIO_VERSION,
            REG_DEVICE_ID => VIRTIO_ID_INPUT,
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
            REG_CONFIG_GENERATION => 0,
            _ => 0,
        };
        u64::from(val)
    }

    /// Writes `val` to MMIO register `offset`.
    pub fn write(
        &mut self,
        offset: u16,
        val: u64,
        ram_base: u64,
        ram: &mut Mapping,
    ) -> Result<InputWriteOutcome> {
        if offset == REG_CONFIG_BASE {
            self.select = val as u8;
            return Ok(InputWriteOutcome {
                irq_level: self.interrupt_status != 0,
                dirty_pages: Vec::new(),
            });
        }
        if offset == REG_CONFIG_BASE + 1 {
            self.subsel = val as u8;
            return Ok(InputWriteOutcome {
                irq_level: self.interrupt_status != 0,
                dirty_pages: Vec::new(),
            });
        }

        let mut dirty_pages = Vec::new();
        let v = val as u32;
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
                set_high(&mut self.queues, self.queue_sel, |q| &mut q.desc_addr, v);
            }
            REG_QUEUE_DRIVER_LOW => {
                set_low(&mut self.queues, self.queue_sel, |q| &mut q.driver_addr, v);
            }
            REG_QUEUE_DRIVER_HIGH => {
                set_high(&mut self.queues, self.queue_sel, |q| &mut q.driver_addr, v);
            }
            REG_QUEUE_DEVICE_LOW => {
                set_low(&mut self.queues, self.queue_sel, |q| &mut q.device_addr, v);
            }
            REG_QUEUE_DEVICE_HIGH => {
                set_high(&mut self.queues, self.queue_sel, |q| &mut q.device_addr, v);
            }
            REG_QUEUE_NOTIFY => {
                if v == 1 {
                    self.drain_statusq(ram_base, ram, &mut dirty_pages)?;
                }
            }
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
            _ => {}
        }
        Ok(InputWriteOutcome {
            irq_level: self.interrupt_status != 0,
            dirty_pages,
        })
    }

    fn drain_statusq(
        &mut self,
        ram_base: u64,
        ram: &mut Mapping,
        dirty: &mut Vec<usize>,
    ) -> Result<()> {
        let q = &self.queues[1];
        if !q.ready || q.num == 0 {
            return Ok(());
        }
        let q_num = q.num as u16;
        let driver_addr = q.driver_addr;
        let device_addr = q.device_addr;
        let mut raised = false;
        loop {
            let avail_idx = read_u16(ram, ram_base, driver_addr + 2)?;
            if self.queues[1].next_avail == avail_idx {
                break;
            }
            let ring_slot = self.queues[1].next_avail % q_num;
            let head = read_u16(ram, ram_base, driver_addr + 4 + u64::from(ring_slot) * 2)?;
            self.queues[1].next_avail = self.queues[1].next_avail.wrapping_add(1);

            let used_idx = self.queues[1].next_used;
            let used_slot = used_idx % q_num;
            let elem_addr = device_addr + 4 + u64::from(used_slot) * 8;
            write_u32(ram, ram_base, elem_addr, u32::from(head), dirty)?;
            write_u32(ram, ram_base, elem_addr + 4, 0, dirty)?;
            let next_used = used_idx.wrapping_add(1);
            self.queues[1].next_used = next_used;
            write_u16(ram, ram_base, device_addr + 2, next_used, dirty)?;
            raised = true;
        }
        if raised {
            self.interrupt_status |= INT_VRING;
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.select = 0;
        self.subsel = 0;
        self.status = 0;
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.queue_sel = 0;
        self.interrupt_status = 0;
        for q in &mut self.queues {
            *q = VringState::default();
        }
    }
}

fn set_bit(buf: &mut [u8], bit: usize) {
    if let Some(b) = buf.get_mut(bit / 8) {
        *b |= 1 << (bit % 8);
    }
}

fn set_low(
    queues: &mut [VringState; 2],
    sel: u32,
    field: impl FnOnce(&mut VringState) -> &mut u64,
    v: u32,
) {
    if let Some(q) = queues.get_mut(sel as usize) {
        let f = field(q);
        *f = (*f & !0xffff_ffff) | u64::from(v);
    }
}

fn set_high(
    queues: &mut [VringState; 2],
    sel: u32,
    field: impl FnOnce(&mut VringState) -> &mut u64,
    v: u32,
) {
    if let Some(q) = queues.get_mut(sel as usize) {
        let f = field(q);
        *f = (*f & 0xffff_ffff) | (u64::from(v) << 32);
    }
}

fn record_dirty(dirty: &mut Vec<usize>, ram_base: u64, gpa: u64, len: usize) {
    if len == 0 {
        return;
    }
    let off = (gpa - ram_base) as usize;
    let first = off / 4096;
    let last = (off + len - 1) / 4096;
    dirty.extend(first..=last);
}

fn gpa_slice_mut(ram: &mut Mapping, ram_base: u64, gpa: u64, len: usize) -> Result<&mut [u8]> {
    let off = gpa
        .checked_sub(ram_base)
        .ok_or_else(|| anyhow::anyhow!("virtio-input GPA {gpa:#x} below ram_base {ram_base:#x}"))?;
    let off = usize::try_from(off)?;
    let end = off
        .checked_add(len)
        .ok_or_else(|| anyhow::anyhow!("virtio-input GPA range overflow"))?;
    let slice = ram.as_mut_slice();
    if end > slice.len() {
        bail!("virtio-input GPA {gpa:#x}+{len} out of RAM bounds");
    }
    Ok(&mut slice[off..end])
}

fn gpa_slice(ram: &Mapping, ram_base: u64, gpa: u64, len: usize) -> Result<&[u8]> {
    let off = gpa
        .checked_sub(ram_base)
        .ok_or_else(|| anyhow::anyhow!("virtio-input GPA {gpa:#x} below ram_base {ram_base:#x}"))?;
    let off = usize::try_from(off)?;
    let end = off
        .checked_add(len)
        .ok_or_else(|| anyhow::anyhow!("virtio-input GPA range overflow"))?;
    let slice = ram.as_slice();
    if end > slice.len() {
        bail!("virtio-input GPA {gpa:#x}+{len} out of RAM bounds");
    }
    Ok(&slice[off..end])
}

fn read_u16(ram: &Mapping, ram_base: u64, gpa: u64) -> Result<u16> {
    let b = gpa_slice(ram, ram_base, gpa, 2)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn write_u16(
    ram: &mut Mapping,
    ram_base: u64,
    gpa: u64,
    v: u16,
    dirty: &mut Vec<usize>,
) -> Result<()> {
    gpa_slice_mut(ram, ram_base, gpa, 2)?.copy_from_slice(&v.to_le_bytes());
    record_dirty(dirty, ram_base, gpa, 2);
    Ok(())
}

fn write_u32(
    ram: &mut Mapping,
    ram_base: u64,
    gpa: u64,
    v: u32,
    dirty: &mut Vec<usize>,
) -> Result<()> {
    gpa_slice_mut(ram, ram_base, gpa, 4)?.copy_from_slice(&v.to_le_bytes());
    record_dirty(dirty, ram_base, gpa, 4);
    Ok(())
}

struct Desc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

fn read_desc(ram: &Mapping, ram_base: u64, desc_addr: u64, idx: u16) -> Result<Desc> {
    let b = gpa_slice(ram, ram_base, desc_addr + u64::from(idx) * 16, 16)?;
    Ok(Desc {
        addr: u64::from_le_bytes(b[0..8].try_into()?),
        len: u32::from_le_bytes(b[8..12].try_into()?),
        flags: u16::from_le_bytes(b[12..14].try_into()?),
        next: u16::from_le_bytes(b[14..16].try_into()?),
    })
}

fn write_desc_chain(
    ram: &mut Mapping,
    ram_base: u64,
    desc_addr: u64,
    q_num: u16,
    head: u16,
    data: &[u8],
    dirty: &mut Vec<usize>,
) -> Result<usize> {
    let mut off = 0usize;
    let mut idx = head;
    for _ in 0..q_num {
        let d = read_desc(ram, ram_base, desc_addr, idx)?;
        if (d.flags & VRING_DESC_F_WRITE) != 0 && d.len > 0 && off < data.len() {
            let take = (d.len as usize).min(data.len() - off);
            gpa_slice_mut(ram, ram_base, d.addr, take)?
                .copy_from_slice(&data[off..off + take]);
            record_dirty(dirty, ram_base, d.addr, take);
            off += take;
        }
        if (d.flags & VRING_DESC_F_NEXT) == 0 {
            break;
        }
        idx = d.next;
    }
    Ok(off)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtio_input_config_and_event_push() {
        let mut ptr = VirtioInput::new(VirtioInputKind::Pointer);
        assert_eq!(ptr.read(REG_DEVICE_ID, 4), u64::from(VIRTIO_ID_INPUT));

        let mut ram = Mapping::anonymous(65536).unwrap();
        ptr.write(REG_CONFIG_BASE, u64::from(CFG_ID_NAME), 0, &mut ram)
            .unwrap();
        assert_eq!(ptr.read(REG_CONFIG_BASE + 2, 1), 21);

        ptr.write(REG_QUEUE_SEL, 0, 0, &mut ram).unwrap();
        ptr.write(REG_QUEUE_NUM, 8, 0, &mut ram).unwrap();
        ptr.write(REG_QUEUE_DESC_LOW, 0x1000, 0, &mut ram).unwrap();
        ptr.write(REG_QUEUE_DRIVER_LOW, 0x2000, 0, &mut ram).unwrap();
        ptr.write(REG_QUEUE_DEVICE_LOW, 0x3000, 0, &mut ram).unwrap();
        ptr.write(REG_QUEUE_READY, 1, 0, &mut ram).unwrap();

        let s = ram.as_mut_slice();
        s[0x1000..0x1008].copy_from_slice(&0x4000u64.to_le_bytes());
        s[0x1008..0x100c].copy_from_slice(&8u32.to_le_bytes());
        s[0x100c..0x100e].copy_from_slice(&VRING_DESC_F_WRITE.to_le_bytes());
        s[0x2002..0x2004].copy_from_slice(&1u16.to_le_bytes());

        let out = ptr
            .push_events(
                &[HidEvent {
                    kind: 3,
                    code: 0,
                    value: 16384,
                }],
                0,
                &mut ram,
            )
            .unwrap();
        assert!(out.irq_level);
        assert_eq!(&ram.as_slice()[0x4000..0x4002], &3u16.to_le_bytes());
        assert_eq!(&ram.as_slice()[0x4004..0x4008], &16384i32.to_le_bytes());
    }
}
