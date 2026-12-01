//! VirtIO-MMIO v2 `virtio-input` device for deterministic HID input.
//!
//! Replaces the custom `rewind_shared.hid_ring` / `PENDING_HID` driver with
//! standard VirtIO-MMIO v2 input devices (`DEVICE_ID = 18`):
//! - Pointer (`VirtioInputKind::Pointer`): `EV_KEY` (`BTN_LEFT`..`BTN_MIDDLE`),
//!   `EV_REL` (`REL_WHEEL`, `REL_HWHEEL`), and `EV_ABS` (`ABS_X`, `ABS_Y` in
//!   `0..=32767`).
//! - Keyboard (`VirtioInputKind::Keyboard`): `EV_KEY` (keycodes `1..=255`).

use std::collections::VecDeque;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::memory::Mapping;
use crate::net::HidEvent;
use crate::virtio_mmio::{
    INT_VRING, REG_CONFIG_BASE, REG_CONFIG_GENERATION, REG_DEVICE_FEATURES,
    REG_DEVICE_FEATURES_SEL, REG_DEVICE_ID, REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL,
    REG_INTERRUPT_ACK, REG_INTERRUPT_STATUS, REG_MAGIC, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW,
    REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW,
    REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_NUM_MAX, REG_QUEUE_READY, REG_QUEUE_SEL,
    REG_SHM_LEN_HIGH, REG_SHM_LEN_LOW, REG_STATUS, REG_VENDOR_ID, REG_VERSION, VIRTIO_F_VERSION_1_HIGH,
    VIRTIO_MMIO_MAGIC, VIRTIO_MMIO_VERSION, VIRTIO_VENDOR_ID, VringState, push_used,
    read_avail_head, read_avail_idx, restore_queues, set_high, set_low, walk_chain,
    write_chain_exact,
};

const VIRTIO_ID_INPUT: u32 = 18;
const QUEUE_NUM_MAX: u32 = 64;
const MAX_PENDING_EVENTS: usize = 4096;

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

/// Outcome of a `virtio-input` MMIO write or event injection.
#[derive(Clone, Debug, Default)]
pub struct InputWriteOutcome {
    pub irq_level: bool,
    pub dirty_pages: Vec<usize>,
}

/// Complete serializable state of [`VirtioInput`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtioInputSnapshot {
    pub kind: VirtioInputKind,
    pub select: u8,
    pub subsel: u8,
    pub status: u32,
    pub device_features_sel: u32,
    pub driver_features_sel: u32,
    pub driver_features: u64,
    pub queue_sel: u32,
    pub interrupt_status: u32,
    pub queues: Vec<VringState>,
    pub pending: Vec<HidEvent>,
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
    /// Undelivered events buffered until the guest replenishes `eventq`.
    pending: VecDeque<HidEvent>,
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
            pending: VecDeque::new(),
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
            pending: self.pending.iter().cloned().collect(),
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
        restore_queues(&mut self.queues, &snap.queues);
        self.pending = snap.pending.iter().cloned().collect();
    }

    pub fn irq_pending(&self) -> bool {
        self.interrupt_status != 0
    }

    /// Resets volatile device state while keeping the input role (`Pointer`/`Keyboard`).
    pub fn reset(&mut self) {
        self.select = 0;
        self.subsel = 0;
        self.status = 0;
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.queue_sel = 0;
        self.interrupt_status = 0;
        for q in &mut self.queues {
            q.reset();
        }
        self.pending.clear();
    }

    fn matches_non_syn(&self, ev: &HidEvent) -> bool {
        let is_ptr = u32::from(ev.kind) == u32::from(EV_ABS)
            || u32::from(ev.kind) == u32::from(EV_REL)
            || (u32::from(ev.kind) == u32::from(EV_KEY)
                && matches!(usize::from(ev.code), BTN_LEFT..=BTN_MIDDLE));
        match self.kind {
            VirtioInputKind::Pointer => is_ptr,
            VirtioInputKind::Keyboard => !is_ptr,
        }
    }

    /// Filters a mixed HID batch for this device, forwarding `EV_SYN` only
    /// when this device received at least one non-`EV_SYN` event in the
    /// preceding segment.
    pub fn filter_batch(&self, events: &[HidEvent]) -> Vec<HidEvent> {
        let mut out = Vec::new();
        let mut saw_event = false;
        for ev in events {
            if ev.kind == u16::from(EV_SYN) {
                if saw_event {
                    out.push(*ev);
                    saw_event = false;
                }
            } else if self.matches_non_syn(ev) {
                out.push(*ev);
                saw_event = true;
            }
        }
        out
    }

    /// Queues `events` and flushes as many as fit into the guest `eventq` ring.
    /// Any remaining events stay buffered in `self.pending` and flush when the
    /// guest replenishes `eventq`.
    pub fn push_events(
        &mut self,
        events: &[HidEvent],
        ram_base: u64,
        ram: &mut Mapping,
    ) -> Result<InputWriteOutcome> {
        if events.is_empty() {
            return Ok(InputWriteOutcome {
                irq_level: self.interrupt_status != 0,
                dirty_pages: Vec::new(),
            });
        }
        if self.pending.len().saturating_add(events.len()) > MAX_PENDING_EVENTS {
            bail!(
                "virtio-input pending event queue overflow ({} + {} > {})",
                self.pending.len(),
                events.len(),
                MAX_PENDING_EVENTS
            );
        }
        self.pending.extend(events.iter().cloned());
        let mut dirty_pages = Vec::new();
        self.flush_eventq(ram_base, ram, &mut dirty_pages)?;
        Ok(InputWriteOutcome {
            irq_level: self.interrupt_status != 0,
            dirty_pages,
        })
    }

    fn flush_eventq(
        &mut self,
        ram_base: u64,
        ram: &mut Mapping,
        dirty_pages: &mut Vec<usize>,
    ) -> Result<()> {
        if !self.queues[0].is_valid(QUEUE_NUM_MAX) || self.pending.is_empty() {
            return Ok(());
        }
        let max_steps = self.queues[0].num;
        let mut pushed = false;
        for _ in 0..max_steps {
            let Some(ev) = self.pending.front() else {
                break;
            };
            let avail_idx = read_avail_idx(&self.queues[0], QUEUE_NUM_MAX, ram_base, ram)?;
            if self.queues[0].next_avail == avail_idx {
                break;
            }
            let head = read_avail_head(
                &self.queues[0],
                QUEUE_NUM_MAX,
                self.queues[0].next_avail,
                ram_base,
                ram,
            )?;
            let chain = walk_chain(&self.queues[0], QUEUE_NUM_MAX, head, ram_base, ram)?;

            let mut pkt = [0u8; 8];
            pkt[0..2].copy_from_slice(&ev.kind.to_le_bytes());
            pkt[2..4].copy_from_slice(&ev.code.to_le_bytes());
            pkt[4..8].copy_from_slice(&ev.value.to_le_bytes());

            let fits = write_chain_exact(&chain, &pkt, ram_base, ram, dirty_pages)?;
            self.queues[0].next_avail = self.queues[0].next_avail.wrapping_add(1);
            if fits {
                let _ = self.pending.pop_front();
                push_used(
                    &mut self.queues[0],
                    QUEUE_NUM_MAX,
                    head,
                    8,
                    ram_base,
                    ram,
                    dirty_pages,
                )?;
            } else {
                // Undersized descriptor: complete with len 0 without losing the event.
                push_used(
                    &mut self.queues[0],
                    QUEUE_NUM_MAX,
                    head,
                    0,
                    ram_base,
                    ram,
                    dirty_pages,
                )?;
            }
            pushed = true;
        }
        if pushed {
            self.interrupt_status |= INT_VRING;
        }
        Ok(())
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
            REG_SHM_LEN_LOW | REG_SHM_LEN_HIGH => u32::MAX,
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
                if v == 0 {
                    self.flush_eventq(ram_base, ram, &mut dirty_pages)?;
                } else if v == 1 {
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
        if !self.queues[1].is_valid(QUEUE_NUM_MAX) {
            return Ok(());
        }
        let max_steps = self.queues[1].num;
        let mut raised = false;
        for _ in 0..max_steps {
            let avail_idx = read_avail_idx(&self.queues[1], QUEUE_NUM_MAX, ram_base, ram)?;
            if self.queues[1].next_avail == avail_idx {
                break;
            }
            let head = read_avail_head(
                &self.queues[1],
                QUEUE_NUM_MAX,
                self.queues[1].next_avail,
                ram_base,
                ram,
            )?;
            self.queues[1].next_avail = self.queues[1].next_avail.wrapping_add(1);
            push_used(&mut self.queues[1], QUEUE_NUM_MAX, head, 0, ram_base, ram, dirty)?;
            raised = true;
        }
        if raised {
            self.interrupt_status |= INT_VRING;
        }
        Ok(())
    }
}

fn set_bit(buf: &mut [u8], bit: usize) {
    let byte = bit / 8;
    if let Some(slot) = buf.get_mut(byte) {
        *slot |= 1u8 << (bit % 8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_mmio::VRING_DESC_F_WRITE;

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

    #[test]
    fn buffers_overflow_events_until_guest_replenishes_ring() {
        let mut kbd = VirtioInput::new(VirtioInputKind::Keyboard);
        let ptr = VirtioInput::new(VirtioInputKind::Pointer);
        let mut ram = Mapping::anonymous(65536).unwrap();

        // Keyboard batch with SYN_REPORT must not emit spurious EV_SYN to Pointer.
        let batch = vec![
            HidEvent { kind: 1, code: 30, value: 1 },
            HidEvent { kind: 0, code: 0, value: 0 },
        ];
        assert_eq!(kbd.filter_batch(&batch).len(), 2);
        assert!(ptr.filter_batch(&batch).is_empty());

        kbd.write(REG_QUEUE_SEL, 0, 0, &mut ram).unwrap();
        kbd.write(REG_QUEUE_NUM, 8, 0, &mut ram).unwrap();
        kbd.write(REG_QUEUE_DESC_LOW, 0x1000, 0, &mut ram).unwrap();
        kbd.write(REG_QUEUE_DRIVER_LOW, 0x2000, 0, &mut ram).unwrap();
        kbd.write(REG_QUEUE_DEVICE_LOW, 0x3000, 0, &mut ram).unwrap();
        kbd.write(REG_QUEUE_READY, 1, 0, &mut ram).unwrap();

        // Only 1 descriptor posted, but push 2 events (press + SYN_REPORT).
        let s = ram.as_mut_slice();
        s[0x1000..0x1008].copy_from_slice(&0x4000u64.to_le_bytes());
        s[0x1008..0x100c].copy_from_slice(&8u32.to_le_bytes());
        s[0x100c..0x100e].copy_from_slice(&VRING_DESC_F_WRITE.to_le_bytes());
        s[0x2002..0x2004].copy_from_slice(&1u16.to_le_bytes());

        kbd.push_events(&batch, 0, &mut ram).unwrap();

        // Snapshot and restore with buffered event still pending.
        let snap = kbd.snapshot();
        let mut kbd2 = VirtioInput::new(VirtioInputKind::Keyboard);
        kbd2.restore(&snap);

        // Replenish descriptor 1 and notify eventq (queue 0).
        let s = ram.as_mut_slice();
        s[0x1010..0x1018].copy_from_slice(&0x4010u64.to_le_bytes());
        s[0x1018..0x101c].copy_from_slice(&8u32.to_le_bytes());
        s[0x101c..0x101e].copy_from_slice(&VRING_DESC_F_WRITE.to_le_bytes());
        s[0x2006..0x2008].copy_from_slice(&1u16.to_le_bytes());
        s[0x2002..0x2004].copy_from_slice(&2u16.to_le_bytes());

        kbd2.write(REG_QUEUE_NOTIFY, 0, 0, &mut ram).unwrap();
        let used_idx = u16::from_le_bytes(ram.as_slice()[0x3002..0x3004].try_into().unwrap());
        assert_eq!(used_idx, 2, "second buffered event must be flushed when ring is replenished");
    }
}
