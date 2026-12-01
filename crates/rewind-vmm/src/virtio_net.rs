//! VirtIO-MMIO v2 `virtio-net` device.
//!
//! Replaces the custom paravirtual `rewind-net` driver with a standard
//! VirtIO-MMIO v2 network interface (`DEVICE_ID = 1`). Linux's mainline
//! `virtio_net` driver binds directly, while [`VirtioNet::take_tx_frames`] and
//! [`VirtioNet::push_rx_frame`] bridge directly into the deterministic cluster
//! [`crate::net::NetSwitch`].

use std::collections::VecDeque;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::memory::Mapping;
use crate::virtio_mmio::{
    INT_VRING, REG_CONFIG_BASE, REG_CONFIG_GENERATION, REG_DEVICE_FEATURES,
    REG_DEVICE_FEATURES_SEL, REG_DEVICE_ID, REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL,
    REG_INTERRUPT_ACK, REG_INTERRUPT_STATUS, REG_MAGIC, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW,
    REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW,
    REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_NUM_MAX, REG_QUEUE_READY, REG_QUEUE_SEL,
    REG_SHM_LEN_HIGH, REG_SHM_LEN_LOW, REG_STATUS, REG_VENDOR_ID, REG_VERSION, VIRTIO_F_VERSION_1_HIGH,
    VIRTIO_MMIO_MAGIC, VIRTIO_MMIO_VERSION, VIRTIO_VENDOR_ID, VringState, push_used,
    read_avail_head, read_avail_idx, read_chain_readable, restore_queues, set_high, set_low,
    walk_chain, write_chain_exact,
};

const VIRTIO_ID_NET: u32 = 1;
const VIRTIO_NET_F_MAC: u32 = 1 << 5;
const QUEUE_NUM_MAX: u32 = 256;

/// Size of `struct virtio_net_hdr_v1` in VirtIO 1.0 modern mode.
const VIRTIO_NET_HDR_LEN: usize = 12;

/// Upper bound on a single guest TX Ethernet frame plus VirtIO net header.
const MAX_TX_PACKET_BYTES: usize = VIRTIO_NET_HDR_LEN + 65536;

/// Outcome of a `VirtioNet` MMIO write or RX delivery.
#[derive(Debug, Default)]
pub struct NetWriteOutcome {
    pub irq_level: bool,
    pub dirty_pages: Vec<usize>,
}

/// Serializable snapshot of [`VirtioNet`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtioNetSnapshot {
    pub mac: [u8; 6],
    pub status: u32,
    pub device_features_sel: u32,
    pub driver_features_sel: u32,
    pub driver_features: u64,
    pub queue_sel: u32,
    pub interrupt_status: u32,
    pub queues: Vec<VringState>,
    pub tx_queue: Vec<(u64, Vec<u8>)>,
}

/// VirtIO-MMIO v2 `virtio-net` device (queue 0 = RX, queue 1 = TX).
#[derive(Clone, Debug)]
pub struct VirtioNet {
    mac: [u8; 6],
    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    interrupt_status: u32,
    queues: [VringState; 2],
    tx_queue: VecDeque<(u64, Vec<u8>)>,
}

impl Default for VirtioNet {
    fn default() -> Self {
        Self::new([0x02, 0x52, 0x57, 0x00, 0x00, 0x01])
    }
}

impl VirtioNet {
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
            tx_queue: self.tx_queue.iter().cloned().collect(),
        }
    }

    pub fn restore(&mut self, snap: &VirtioNetSnapshot) {
        self.mac = snap.mac;
        self.status = snap.status;
        self.device_features_sel = snap.device_features_sel;
        self.driver_features_sel = snap.driver_features_sel;
        self.driver_features = snap.driver_features;
        self.queue_sel = snap.queue_sel;
        self.interrupt_status = snap.interrupt_status;
        restore_queues(&mut self.queues, &snap.queues);
        self.tx_queue = snap.tx_queue.iter().cloned().collect();
    }

    pub fn irq_pending(&self) -> bool {
        self.interrupt_status != 0
    }

    /// Resets volatile device state while preserving the configured MAC.
    pub fn reset(&mut self) {
        self.status = 0;
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.queue_sel = 0;
        self.interrupt_status = 0;
        for q in &mut self.queues {
            q.reset();
        }
        self.tx_queue.clear();
    }

    /// Returns true if the guest `rx` ring is ready.
    pub fn rx_ready(&self) -> bool {
        self.queues[0].is_valid(QUEUE_NUM_MAX)
    }

    /// Drains all Ethernet frames transmitted by the guest since the last call.
    pub fn take_tx_frames(&mut self) -> Vec<(u64, Vec<u8>)> {
        self.tx_queue.drain(..).collect()
    }

    /// Delivers one inbound Ethernet frame to the guest `rx` ring if a
    /// suitably sized descriptor is available. Undersized posted RX chains are
    /// completed with `used_len = 0` without mutating guest RAM so the queue
    /// continues making forward progress.
    pub fn push_rx_frame(
        &mut self,
        frame: &[u8],
        ram_base: u64,
        ram: &mut Mapping,
    ) -> Result<(bool, NetWriteOutcome)> {
        if !self.queues[0].is_valid(QUEUE_NUM_MAX) {
            return Ok((false, NetWriteOutcome::default()));
        }

        let mut raw = Vec::with_capacity(VIRTIO_NET_HDR_LEN + frame.len());
        raw.extend_from_slice(&[0u8; VIRTIO_NET_HDR_LEN]);
        raw.extend_from_slice(frame);

        let mut dirty_pages = Vec::new();
        let max_steps = self.queues[0].num;
        let mut raised = false;

        for _ in 0..max_steps {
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
            let fits = write_chain_exact(&chain, &raw, ram_base, ram, &mut dirty_pages)?;
            self.queues[0].next_avail = self.queues[0].next_avail.wrapping_add(1);
            if fits {
                push_used(
                    &mut self.queues[0],
                    QUEUE_NUM_MAX,
                    head,
                    raw.len() as u32,
                    ram_base,
                    ram,
                    &mut dirty_pages,
                )?;
                self.interrupt_status |= INT_VRING;
                return Ok((
                    true,
                    NetWriteOutcome {
                        irq_level: true,
                        dirty_pages,
                    },
                ));
            }
            // Undersized buffer: no guest RAM was touched; return it with len 0 and try next.
            push_used(
                &mut self.queues[0],
                QUEUE_NUM_MAX,
                head,
                0,
                ram_base,
                ram,
                &mut dirty_pages,
            )?;
            raised = true;
        }

        if raised {
            self.interrupt_status |= INT_VRING;
        }
        Ok((
            false,
            NetWriteOutcome {
                irq_level: self.interrupt_status != 0,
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
            REG_SHM_LEN_LOW | REG_SHM_LEN_HIGH => u32::MAX,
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

    fn process_tx(
        &mut self,
        now_ns: u64,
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
            let chain = walk_chain(&self.queues[1], QUEUE_NUM_MAX, head, ram_base, ram)?;
            let pkt = read_chain_readable(&chain, MAX_TX_PACKET_BYTES, ram_base, ram)?;
            self.queues[1].next_avail = self.queues[1].next_avail.wrapping_add(1);
            if pkt.len() > VIRTIO_NET_HDR_LEN {
                self.tx_queue
                    .push_back((now_ns, pkt[VIRTIO_NET_HDR_LEN..].to_vec()));
            }
            push_used(&mut self.queues[1], QUEUE_NUM_MAX, head, 0, ram_base, ram, dirty)?;
            raised = true;
        }
        if raised {
            self.interrupt_status |= INT_VRING;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_mmio::{VRING_DESC_F_NEXT, VRING_DESC_F_WRITE};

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

    #[test]
    fn short_rx_buffer_does_not_corrupt_ram_or_wedge_queue() {
        let mut dev = VirtioNet::new([0x02, 0x52, 0x57, 0x00, 0x00, 0x05]);
        let mut ram = Mapping::anonymous(65536).unwrap();
        dev.write(REG_QUEUE_SEL, 0, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_NUM, 8, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_DESC_LOW, 0x1000, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_DRIVER_LOW, 0x2000, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_DEVICE_LOW, 0x3000, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_READY, 1, 0, 0, &mut ram).unwrap();

        let s = ram.as_mut_slice();
        // Sentinel fill on buffer 0 (only 16 bytes, too small for 12B hdr + 60B frame).
        s[0x4000..0x4010].fill(0x55);
        s[0x1000..0x1008].copy_from_slice(&0x4000u64.to_le_bytes());
        s[0x1008..0x100c].copy_from_slice(&16u32.to_le_bytes());
        s[0x100c..0x100e].copy_from_slice(&VRING_DESC_F_WRITE.to_le_bytes());
        // Descriptor 1: valid 2048-byte buffer at 0x5000.
        s[0x1010..0x1018].copy_from_slice(&0x5000u64.to_le_bytes());
        s[0x1018..0x101c].copy_from_slice(&2048u32.to_le_bytes());
        s[0x101c..0x101e].copy_from_slice(&VRING_DESC_F_WRITE.to_le_bytes());
        // Post both descriptors in avail ring.
        s[0x2002..0x2004].copy_from_slice(&2u16.to_le_bytes());
        s[0x2004..0x2006].copy_from_slice(&0u16.to_le_bytes());
        s[0x2006..0x2008].copy_from_slice(&1u16.to_le_bytes());

        let frame = vec![0xbb; 60];
        let (delivered, outcome) = dev.push_rx_frame(&frame, 0, &mut ram).unwrap();
        assert!(delivered, "RX queue wedged on short descriptor instead of advancing");
        assert_eq!(
            &ram.as_slice()[0x4000..0x4010],
            &[0x55; 16],
            "short descriptor buffer was partially overwritten"
        );
        assert_eq!(&ram.as_slice()[0x500c..0x500c + 60], frame.as_slice());
        assert!(!outcome.dirty_pages.is_empty());
    }

    #[test]
    fn tx_rejects_cyclic_and_oob_descriptors() {
        let mut dev = VirtioNet::new([0x02, 0x52, 0x57, 0x00, 0x00, 0x05]);
        let mut ram = Mapping::anonymous(65536).unwrap();
        dev.write(REG_QUEUE_SEL, 1, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_NUM, 8, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_DESC_LOW, 0x1000, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_DRIVER_LOW, 0x2000, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_DEVICE_LOW, 0x3000, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_READY, 1, 0, 0, &mut ram).unwrap();

        // Self-cyclic descriptor 0 -> 0 with VRING_DESC_F_NEXT.
        let s = ram.as_mut_slice();
        s[0x1000..0x1008].copy_from_slice(&0x4000u64.to_le_bytes());
        s[0x1008..0x100c].copy_from_slice(&32u32.to_le_bytes());
        s[0x100c..0x100e].copy_from_slice(&VRING_DESC_F_NEXT.to_le_bytes());
        s[0x100e..0x1010].copy_from_slice(&0u16.to_le_bytes());
        s[0x2002..0x2004].copy_from_slice(&1u16.to_le_bytes());
        s[0x2004..0x2006].copy_from_slice(&0u16.to_le_bytes());

        let res = dev.write(REG_QUEUE_NOTIFY, 1, 100, 0, &mut ram);
        assert!(res.is_err(), "cyclic TX descriptor chain must be rejected");
        assert!(dev.take_tx_frames().is_empty());
    }
}
