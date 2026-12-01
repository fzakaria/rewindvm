//! VirtIO-MMIO v2 `virtio-net` device for deterministic cluster networking.
//!
//! Replaces the custom paravirtual NIC (`rewind-net.patch` / `PORT_NET_TX`)
//! with a standard VirtIO-MMIO v2 network device (`DEVICE_ID = 1`,
//! `VIRTIO_NET_F_MAC`). Outbound Ethernet frames transmitted by the guest are
//! stamped with the post-step virtual clock (`now_ns`) and drained by
//! [`Cluster`](crate::cluster::Cluster); inbound frames from [`NetSwitch`](crate::net::NetSwitch)
//! are written into the `rx` virtqueue with a 12-byte `virtio_net_hdr_v1`
//! prefix.

use std::collections::VecDeque;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::memory::Mapping;

const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976;
const VIRTIO_MMIO_VERSION: u32 = 2;
const VIRTIO_ID_NET: u32 = 1;
const VIRTIO_VENDOR_ID: u32 = 0x5257_4e44;

const VIRTIO_NET_F_MAC: u32 = 1 << 5;
const VIRTIO_F_VERSION_1_HIGH: u32 = 1 << 0;

const QUEUE_NUM_MAX: u32 = 256;
const INT_VRING: u32 = 1 << 0;

const VRING_DESC_F_NEXT: u16 = 1 << 0;
const VRING_DESC_F_WRITE: u16 = 1 << 1;

const VIRTIO_NET_HDR_LEN: usize = 12;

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

/// Outcome of a `virtio-net` MMIO write or RX frame delivery.
#[derive(Clone, Debug, Default)]
pub struct NetWriteOutcome {
    pub irq_level: bool,
    pub dirty_pages: Vec<usize>,
}

/// Complete serializable state of [`VirtioNet`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtioNetSnapshot {
    mac: [u8; 6],
    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    interrupt_status: u32,
    queues: Vec<VringState>,
    tx_queue: VecDeque<(u64, Vec<u8>)>,
}

/// VirtIO-MMIO v2 `virtio-net` device.
#[derive(Clone, Debug)]
pub struct VirtioNet {
    mac: [u8; 6],
    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    interrupt_status: u32,
    /// Queue 0 = rx, Queue 1 = tx.
    queues: [VringState; 2],
    tx_queue: VecDeque<(u64, Vec<u8>)>,
}

impl Default for VirtioNet {
    fn default() -> Self {
        Self::new([0x02, 0x52, 0x57, 0x00, 0x00, 0x01])
    }
}

impl VirtioNet {
    /// Creates a new `virtio-net` device with the given guest MAC address.
    pub fn new(mac: [u8; 6]) -> Self {
        Self {
            mac,
            status: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            interrupt_status: 0,
            queues: [VringState::default(), VringState::default()],
            tx_queue: VecDeque::new(),
        }
    }

    /// Captures a deterministic snapshot of the device state.
    pub fn snapshot(&self) -> VirtioNetSnapshot {
        VirtioNetSnapshot {
            mac: self.mac,
            status: self.status,
            device_features_sel: self.device_features_sel,
            driver_features_sel: self.driver_features_sel,
            driver_features: self.driver_features,
            queue_sel: self.queue_sel,
            interrupt_status: self.interrupt_status,
            queues: self.queues.to_vec(),
            tx_queue: self.tx_queue.clone(),
        }
    }

    /// Restores device state from a snapshot.
    pub fn restore(&mut self, snap: &VirtioNetSnapshot) {
        self.mac = snap.mac;
        self.status = snap.status;
        self.device_features_sel = snap.device_features_sel;
        self.driver_features_sel = snap.driver_features_sel;
        self.driver_features = snap.driver_features;
        self.queue_sel = snap.queue_sel;
        self.interrupt_status = snap.interrupt_status;
        for (dst, src) in self.queues.iter_mut().zip(snap.queues.iter()) {
            *dst = src.clone();
        }
        self.tx_queue = snap.tx_queue.clone();
    }

    /// Drains all outbound Ethernet frames queued by the guest.
    pub fn take_tx_frames(&mut self) -> Vec<(u64, Vec<u8>)> {
        self.tx_queue.drain(..).collect()
    }

    /// Delivers one inbound Ethernet frame to the guest `rx` ring if a
    /// descriptor is available. Returns `(delivered, outcome)`.
    pub fn push_rx_frame(
        &mut self,
        frame: &[u8],
        ram_base: u64,
        ram: &mut Mapping,
    ) -> Result<(bool, NetWriteOutcome)> {
        let q = &self.queues[0];
        if !q.ready || q.num == 0 {
            return Ok((false, NetWriteOutcome::default()));
        }
        let q_num = q.num as u16;
        let desc_addr = q.desc_addr;
        let driver_addr = q.driver_addr;
        let device_addr = q.device_addr;

        let avail_idx = read_u16(ram, ram_base, driver_addr + 2)?;
        if self.queues[0].next_avail == avail_idx {
            return Ok((false, NetWriteOutcome::default()));
        }
        let ring_slot = self.queues[0].next_avail % q_num;
        let head = read_u16(ram, ram_base, driver_addr + 4 + u64::from(ring_slot) * 2)?;

        let mut raw = Vec::with_capacity(VIRTIO_NET_HDR_LEN + frame.len());
        raw.extend_from_slice(&[0u8; VIRTIO_NET_HDR_LEN]);
        raw.extend_from_slice(frame);

        let mut dirty_pages = Vec::new();
        let written = write_desc_chain(ram, ram_base, desc_addr, q_num, head, &raw, &mut dirty_pages)?;
        if written < raw.len() {
            return Ok((false, NetWriteOutcome::default()));
        }
        self.queues[0].next_avail = self.queues[0].next_avail.wrapping_add(1);

        let used_idx = self.queues[0].next_used;
        let used_slot = used_idx % q_num;
        let elem_addr = device_addr + 4 + u64::from(used_slot) * 8;
        write_u32(ram, ram_base, elem_addr, u32::from(head), &mut dirty_pages)?;
        write_u32(ram, ram_base, elem_addr + 4, written as u32, &mut dirty_pages)?;
        let next_used = used_idx.wrapping_add(1);
        self.queues[0].next_used = next_used;
        write_u16(ram, ram_base, device_addr + 2, next_used, &mut dirty_pages)?;

        self.interrupt_status |= INT_VRING;
        Ok((
            true,
            NetWriteOutcome {
                irq_level: true,
                dirty_pages,
            },
        ))
    }

    /// Reads a VirtIO-MMIO register at `offset`.
    pub fn read(&self, offset: u16, size: usize) -> u64 {
        if offset >= REG_CONFIG_BASE {
            let cfg_off = usize::from(offset - REG_CONFIG_BASE);
            let mut val = 0u64;
            for i in 0..size.min(8) {
                if let Some(&b) = self.mac.get(cfg_off + i) {
                    val |= u64::from(b) << (i * 8);
                }
            }
            return val;
        }

        let val = match offset {
            REG_MAGIC => VIRTIO_MMIO_MAGIC,
            REG_VERSION => VIRTIO_MMIO_VERSION,
            REG_DEVICE_ID => VIRTIO_ID_NET,
            REG_VENDOR_ID => VIRTIO_VENDOR_ID,
            REG_DEVICE_FEATURES => match self.device_features_sel {
                0 => VIRTIO_NET_F_MAC,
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

    /// Writes `val` to MMIO register `offset` and processes any notified queue.
    pub fn write(
        &mut self,
        offset: u16,
        val: u64,
        now_ns: u64,
        ram_base: u64,
        ram: &mut Mapping,
    ) -> Result<NetWriteOutcome> {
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
                    self.process_tx(now_ns, ram_base, ram, &mut dirty_pages)?;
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
        Ok(NetWriteOutcome {
            irq_level: self.interrupt_status != 0,
            dirty_pages,
        })
    }

    fn reset(&mut self) {
        self.status = 0;
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.queue_sel = 0;
        self.interrupt_status = 0;
        for q in &mut self.queues {
            *q = VringState::default();
        }
        self.tx_queue.clear();
    }

    fn process_tx(
        &mut self,
        now_ns: u64,
        ram_base: u64,
        ram: &mut Mapping,
        dirty: &mut Vec<usize>,
    ) -> Result<()> {
        let q = &self.queues[1];
        if !q.ready || q.num == 0 {
            return Ok(());
        }
        let q_num = q.num as u16;
        let desc_addr = q.desc_addr;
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

            let pkt = read_desc_chain(ram, ram_base, desc_addr, q_num, head)?;
            if pkt.len() > VIRTIO_NET_HDR_LEN {
                self.tx_queue
                    .push_back((now_ns, pkt[VIRTIO_NET_HDR_LEN..].to_vec()));
            }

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

fn gpa_slice_mut(
    ram: &mut Mapping,
    ram_base: u64,
    gpa: u64,
    len: usize,
) -> Result<&mut [u8]> {
    let off = gpa
        .checked_sub(ram_base)
        .ok_or_else(|| anyhow::anyhow!("virtio-net GPA {gpa:#x} below ram_base {ram_base:#x}"))?;
    let off = usize::try_from(off)?;
    let end = off
        .checked_add(len)
        .ok_or_else(|| anyhow::anyhow!("virtio-net GPA range overflow"))?;
    let slice = ram.as_mut_slice();
    if end > slice.len() {
        bail!("virtio-net GPA {gpa:#x}+{len} out of RAM bounds");
    }
    Ok(&mut slice[off..end])
}

fn gpa_slice(ram: &Mapping, ram_base: u64, gpa: u64, len: usize) -> Result<&[u8]> {
    let off = gpa
        .checked_sub(ram_base)
        .ok_or_else(|| anyhow::anyhow!("virtio-net GPA {gpa:#x} below ram_base {ram_base:#x}"))?;
    let off = usize::try_from(off)?;
    let end = off
        .checked_add(len)
        .ok_or_else(|| anyhow::anyhow!("virtio-net GPA range overflow"))?;
    let slice = ram.as_slice();
    if end > slice.len() {
        bail!("virtio-net GPA {gpa:#x}+{len} out of RAM bounds");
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

fn read_desc_chain(
    ram: &Mapping,
    ram_base: u64,
    desc_addr: u64,
    q_num: u16,
    head: u16,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut idx = head;
    for _ in 0..q_num {
        let d = read_desc(ram, ram_base, desc_addr, idx)?;
        if (d.flags & VRING_DESC_F_WRITE) == 0 && d.len > 0 {
            out.extend_from_slice(gpa_slice(ram, ram_base, d.addr, d.len as usize)?);
        }
        if (d.flags & VRING_DESC_F_NEXT) == 0 {
            break;
        }
        idx = d.next;
    }
    Ok(out)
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
    fn virtio_net_rx_tx_and_snapshot_roundtrip() {
        let mac = [0x02, 0x52, 0x57, 0x00, 0x00, 0x05];
        let mut dev = VirtioNet::new(mac);
        assert_eq!(dev.read(REG_MAGIC, 4), u64::from(VIRTIO_MMIO_MAGIC));
        assert_eq!(dev.read(REG_DEVICE_ID, 4), u64::from(VIRTIO_ID_NET));
        assert_eq!(dev.read(REG_CONFIG_BASE, 4), 0x0057_5202);
        assert_eq!(dev.read(REG_CONFIG_BASE + 4, 2), 0x0500);

        let mut ram = Mapping::anonymous(65536).unwrap();
        // Set up RX queue (queue 0) at 0x1000..0x4000.
        dev.write(REG_QUEUE_SEL, 0, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_NUM, 8, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_DESC_LOW, 0x1000, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_DRIVER_LOW, 0x2000, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_DEVICE_LOW, 0x3000, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_READY, 1, 0, 0, &mut ram).unwrap();

        // Populate descriptor 0: writable 2048 bytes at 0x4000.
        let s = ram.as_mut_slice();
        s[0x1000..0x1008].copy_from_slice(&0x4000u64.to_le_bytes());
        s[0x1008..0x100c].copy_from_slice(&2048u32.to_le_bytes());
        s[0x100c..0x100e].copy_from_slice(&VRING_DESC_F_WRITE.to_le_bytes());
        s[0x2002..0x2004].copy_from_slice(&1u16.to_le_bytes());
        s[0x2004..0x2006].copy_from_slice(&0u16.to_le_bytes());

        let frame = vec![0xaa; 60];
        let (delivered, outcome) = dev.push_rx_frame(&frame, 0, &mut ram).unwrap();
        assert!(delivered);
        assert!(outcome.irq_level);
        assert!(!outcome.dirty_pages.is_empty());
        assert_eq!(&ram.as_slice()[0x4000..0x400c], &[0u8; 12]);
        assert_eq!(&ram.as_slice()[0x400c..0x400c + 60], frame.as_slice());

        let snap = dev.snapshot();
        let mut dev2 = VirtioNet::default();
        dev2.restore(&snap);
        assert_eq!(dev2.snapshot(), snap);
    }
}
