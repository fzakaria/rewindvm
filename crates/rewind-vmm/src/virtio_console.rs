//! VirtIO-MMIO v2 `virtio-console` device.
//!
//! Replaces the custom `/dev/rewind-console` bidirectional byte stream with a
//! standard single-port VirtIO-MMIO v2 console (`DEVICE_ID = 3`, `/dev/hvc0`).
//! Queue 0 (`receiveq`) delivers host-to-guest input bytes with bounded
//! backpressure; queue 1 (`transmitq`) captures guest-to-host output bytes and
//! emits them as `REWIND_EV_OUTPUT` trace records on `REWIND_TERM_FD` (`fd = 3`).

use std::collections::VecDeque;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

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
    push_used, read_avail_head, read_chain_readable, restore_queues, set_high, set_low,
    validate_sync_vring, walk_chain, writable_capacity, write_chain_prefix,
};

const VIRTIO_ID_CONSOLE: u32 = 3;
const QUEUE_NUM_MAX: u32 = 64;
const OFFERED_FEATURES: u64 = VIRTIO_F_VERSION_1;

/// Maximum buffered host-to-guest input bytes held until guest `receiveq`
/// descriptors are available.
pub const MAX_RX_QUEUE_BYTES: usize = 64 * 1024;

/// Maximum bytes drained from a single guest TX descriptor chain.
const MAX_TX_CHUNK_BYTES: usize = 64 * 1024;

/// Record kind `REWIND_EV_OUTPUT` and terminal fd `REWIND_TERM_FD` matching
/// `guest/linux/rewind-guest.patch` and `rewind-init`.
const REWIND_EV_OUTPUT: u16 = 2;
const REWIND_TERM_FD: u32 = 3;

/// Outcome of a `VirtioConsole` MMIO write or host input injection.
#[derive(Debug, Default)]
pub struct ConsoleWriteOutcome {
    pub irq_level: bool,
    pub dirty_pages: Vec<usize>,
    /// Guest-to-host output chunks drained from `transmitq`.
    pub tx_chunks: Vec<Vec<u8>>,
}

/// Serializable snapshot of [`VirtioConsole`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtioConsoleSnapshot {
    pub status: u32,
    pub device_features_sel: u32,
    pub driver_features_sel: u32,
    pub driver_features: u64,
    pub queue_sel: u32,
    pub interrupt_status: u32,
    pub queues: Vec<VringState>,
    pub rx_queue: Vec<u8>,
}

impl VirtioConsoleSnapshot {
    /// Validates structural invariants shared by restore and `rewind gc`.
    pub fn validate(&self) -> Result<()> {
        if self.queues.len() != 2 {
            bail!(
                "virtio-console snapshot contains {} queues (expected 2)",
                self.queues.len()
            );
        }
        if (self.interrupt_status & !(INT_VRING | INT_CONFIG)) != 0 {
            bail!(
                "virtio-console snapshot has invalid interrupt_status {:#x}",
                self.interrupt_status
            );
        }
        for (i, q) in self.queues.iter().enumerate() {
            validate_sync_vring("virtio-console", i, q, QUEUE_NUM_MAX)?;
        }
        if self.rx_queue.len() > MAX_RX_QUEUE_BYTES {
            bail!(
                "virtio-console snapshot rx_queue length {} exceeds maximum {MAX_RX_QUEUE_BYTES}",
                self.rx_queue.len()
            );
        }
        Ok(())
    }
}

/// VirtIO-MMIO v2 single-port `virtio-console` device
/// (queue 0 = `receiveq`, queue 1 = `transmitq`).
#[derive(Clone, Debug, Default)]
pub struct VirtioConsole {
    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    interrupt_status: u32,
    queues: [VringState; 2],
    rx_queue: VecDeque<u8>,
}

impl VirtioConsole {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> VirtioConsoleSnapshot {
        VirtioConsoleSnapshot {
            status: self.status,
            device_features_sel: self.device_features_sel,
            driver_features_sel: self.driver_features_sel,
            driver_features: self.driver_features,
            queue_sel: self.queue_sel,
            interrupt_status: self.interrupt_status,
            queues: self.queues.to_vec(),
            rx_queue: self.rx_queue.iter().copied().collect(),
        }
    }

    pub fn restore(&mut self, snap: &VirtioConsoleSnapshot) {
        self.status = snap.status;
        self.device_features_sel = snap.device_features_sel;
        self.driver_features_sel = snap.driver_features_sel;
        self.driver_features = snap.driver_features;
        self.queue_sel = snap.queue_sel;
        self.interrupt_status = snap.interrupt_status;
        restore_queues(&mut self.queues, &snap.queues);
        self.rx_queue = snap.rx_queue.iter().copied().collect();
    }

    pub fn irq_pending(&self) -> bool {
        self.interrupt_status != 0
    }

    pub fn rx_buffered(&self) -> usize {
        self.rx_queue.len()
    }

    /// Resets volatile transport state while preserving queued host-to-guest
    /// input bytes so Linux's initial VirtIO driver reset does not drop input
    /// already accepted by the host before the driver registers.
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
    }

    /// Enqueues host-to-guest input bytes and immediately drains as many as fit
    /// into available `receiveq` descriptors.
    ///
    /// Stage-then-commit: if the guest's `receiveq` is active and malformed,
    /// fails before enqueueing or mutating guest RAM.
    pub fn push_input(
        &mut self,
        data: &[u8],
        ram_base: u64,
        ram: &mut Mapping,
    ) -> Result<ConsoleWriteOutcome> {
        let mut outcome = ConsoleWriteOutcome {
            irq_level: self.irq_pending(),
            dirty_pages: Vec::new(),
            tx_chunks: Vec::new(),
        };
        if data.is_empty() {
            return Ok(outcome);
        }
        let total_rx = self
            .rx_queue
            .len()
            .checked_add(data.len())
            .ok_or_else(|| anyhow::anyhow!("virtio-console input buffer length overflow"))?;
        if total_rx > MAX_RX_QUEUE_BYTES {
            bail!(
                "virtio-console input buffer full ({} + {} > {MAX_RX_QUEUE_BYTES} bytes)",
                self.rx_queue.len(),
                data.len()
            );
        }
        // Stage all descriptors that will be consumed before modifying rx_queue or RAM.
        let staged = self.stage_rx(total_rx, ram_base, ram)?;
        self.rx_queue.extend(data.iter().copied());
        self.commit_rx(staged, ram_base, ram, &mut outcome.dirty_pages)?;
        outcome.irq_level = self.irq_pending();
        Ok(outcome)
    }

    /// Reads 1, 2, 4, or 8 bytes from the VirtIO-MMIO register page.
    pub fn read_mmio(&self, offset: u16, _size: usize) -> u64 {
        if offset >= REG_CONFIG_BASE {
            return 0;
        }
        let val = match offset {
            REG_MAGIC => VIRTIO_MMIO_MAGIC,
            REG_VERSION => VIRTIO_MMIO_VERSION,
            REG_DEVICE_ID => VIRTIO_ID_CONSOLE,
            REG_VENDOR_ID => VIRTIO_VENDOR_ID,
            REG_DEVICE_FEATURES => match self.device_features_sel {
                0 => 0,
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
            REG_QUEUE_READY => self.current_queue().map_or(0, |q| u32::from(q.ready)),
            REG_INTERRUPT_STATUS => self.interrupt_status,
            REG_STATUS => self.status,
            REG_SHM_LEN_LOW | REG_SHM_LEN_HIGH => u32::MAX,
            REG_CONFIG_GENERATION => 0,
            _ => 0,
        };
        u64::from(val)
    }

    /// Handles a write to the VirtIO-MMIO register page.
    pub fn write_mmio(
        &mut self,
        offset: u16,
        value: u32,
        ram_base: u64,
        ram: &mut Mapping,
    ) -> Result<ConsoleWriteOutcome> {
        let mut outcome = ConsoleWriteOutcome {
            irq_level: self.irq_pending(),
            dirty_pages: Vec::new(),
            tx_chunks: Vec::new(),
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
            REG_QUEUE_NOTIFY => match value {
                0 => self.drain_rx(ram_base, ram, &mut outcome.dirty_pages)?,
                1 => self.process_tx(ram_base, ram, &mut outcome)?,
                _ => {}
            },
            REG_INTERRUPT_ACK => {
                self.interrupt_status &= !value;
            }
            REG_STATUS => {
                if value == 0 {
                    self.reset();
                } else {
                    let was_driver_ok = (self.status & STATUS_DRIVER_OK) != 0;
                    self.status = negotiate_status(value, self.driver_features, OFFERED_FEATURES);
                    if !was_driver_ok && (self.status & STATUS_DRIVER_OK) != 0 {
                        self.drain_rx(ram_base, ram, &mut outcome.dirty_pages)?;
                    }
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

    fn stage_rx(
        &self,
        mut remaining: usize,
        ram_base: u64,
        ram: &Mapping,
    ) -> Result<Vec<(u16, Vec<crate::virtio_mmio::Desc>)>> {
        if remaining == 0
            || (self.status & STATUS_DRIVER_OK) == 0
            || !self.queues[0].is_valid(QUEUE_NUM_MAX)
        {
            return Ok(Vec::new());
        }
        let pending = check_avail_pending(&self.queues[0], QUEUE_NUM_MAX, ram_base, ram)?;
        let mut staged = Vec::new();
        for i in 0..pending {
            if remaining == 0 {
                break;
            }
            let avail_idx = self.queues[0].next_avail.wrapping_add(i);
            let head = read_avail_head(&self.queues[0], QUEUE_NUM_MAX, avail_idx, ram_base, ram)?;
            let chain = walk_chain(&self.queues[0], QUEUE_NUM_MAX, head, ram_base, ram)?;
            let cap = writable_capacity(&chain, ram_base, ram)?;
            preflight_push_used_at(&self.queues[0], QUEUE_NUM_MAX, i, ram_base, ram)?;
            remaining = remaining.saturating_sub(cap);
            staged.push((head, chain));
        }
        Ok(staged)
    }

    fn commit_rx(
        &mut self,
        staged: Vec<(u16, Vec<crate::virtio_mmio::Desc>)>,
        ram_base: u64,
        ram: &mut Mapping,
        dirty_pages: &mut Vec<usize>,
    ) -> Result<()> {
        for (head, chain) in staged {
            if self.rx_queue.is_empty() {
                break;
            }
            let contiguous = self.rx_queue.make_contiguous();
            let wrote = write_chain_prefix(&chain, contiguous, ram_base, ram, dirty_pages)?;
            self.rx_queue.drain(..wrote);
            self.queues[0].next_avail = self.queues[0].next_avail.wrapping_add(1);
            push_used(
                &mut self.queues[0],
                QUEUE_NUM_MAX,
                head,
                wrote as u32,
                ram_base,
                ram,
                dirty_pages,
            )?;
            self.interrupt_status |= INT_VRING;
        }
        Ok(())
    }

    fn drain_rx(
        &mut self,
        ram_base: u64,
        ram: &mut Mapping,
        dirty_pages: &mut Vec<usize>,
    ) -> Result<()> {
        let staged = self.stage_rx(self.rx_queue.len(), ram_base, ram)?;
        self.commit_rx(staged, ram_base, ram, dirty_pages)
    }

    fn process_tx(
        &mut self,
        ram_base: u64,
        ram: &mut Mapping,
        outcome: &mut ConsoleWriteOutcome,
    ) -> Result<()> {
        if (self.status & STATUS_DRIVER_OK) == 0 || !self.queues[1].is_valid(QUEUE_NUM_MAX) {
            return Ok(());
        }
        let pending = check_avail_pending(&self.queues[1], QUEUE_NUM_MAX, ram_base, ram)?;
        if pending == 0 {
            return Ok(());
        }
        let mut staged = Vec::with_capacity(usize::from(pending));
        for i in 0..pending {
            let avail_idx = self.queues[1].next_avail.wrapping_add(i);
            let head = read_avail_head(&self.queues[1], QUEUE_NUM_MAX, avail_idx, ram_base, ram)?;
            let chain = walk_chain(&self.queues[1], QUEUE_NUM_MAX, head, ram_base, ram)?;
            let bytes = read_chain_readable(&chain, MAX_TX_CHUNK_BYTES, ram_base, ram)?;
            preflight_push_used_at(&self.queues[1], QUEUE_NUM_MAX, i, ram_base, ram)?;
            staged.push((head, bytes));
        }
        for (head, bytes) in staged {
            if !bytes.is_empty() {
                outcome.tx_chunks.push(bytes);
            }
            self.queues[1].next_avail = self.queues[1].next_avail.wrapping_add(1);
            push_used(
                &mut self.queues[1],
                QUEUE_NUM_MAX,
                head,
                0,
                ram_base,
                ram,
                &mut outcome.dirty_pages,
            )?;
            self.interrupt_status |= INT_VRING;
        }
        Ok(())
    }
}

/// Encodes `bytes` written to `virtio-console` into stamped `REWIND_EV_OUTPUT`
/// trace records on `REWIND_TERM_FD` (`fd = 3`) and delivers them to `obs`.
pub fn emit_console_output(step: u64, ns: u64, bytes: &[u8], obs: &mut dyn crate::Observer) {
    let max_payload = rewind_trace::RECORD_MAX - rewind_trace::HEADER_LEN;
    let mut raw = Vec::new();
    let mut stamped = Vec::new();
    for chunk in bytes.chunks(max_payload) {
        let len = (rewind_trace::HEADER_LEN + chunk.len()) as u32;
        raw.clear();
        raw.extend_from_slice(&len.to_le_bytes());
        raw.extend_from_slice(&REWIND_EV_OUTPUT.to_le_bytes());
        raw.extend_from_slice(&0u16.to_le_bytes()); // flags
        raw.extend_from_slice(&0u32.to_le_bytes()); // pid (device-emitted)
        raw.extend_from_slice(&0u32.to_le_bytes()); // tid
        raw.extend_from_slice(&REWIND_TERM_FD.to_le_bytes());
        raw.extend_from_slice(chunk);
        rewind_trace::stamp_into(&raw, ns, &mut stamped);
        obs.record(step, &stamped);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_mmio::VRING_DESC_F_WRITE;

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

    fn setup_console() -> (VirtioConsole, Mapping) {
        let mut con = VirtioConsole::new();
        let mut ram = Mapping::anonymous(65536).unwrap();
        con.write_mmio(REG_DRIVER_FEATURES_SEL, 1, 0, &mut ram)
            .unwrap();
        con.write_mmio(REG_DRIVER_FEATURES, VIRTIO_F_VERSION_1_HIGH, 0, &mut ram)
            .unwrap();
        con.write_mmio(REG_STATUS, crate::virtio_mmio::STATUS_FEATURES_OK, 0, &mut ram)
            .unwrap();
        // Queue 0 = RX, Queue 1 = TX
        for (q, base) in [(0u32, 0x1000u32), (1u32, 0x4000u32)] {
            con.write_mmio(REG_QUEUE_SEL, q, 0, &mut ram).unwrap();
            con.write_mmio(REG_QUEUE_NUM, 8, 0, &mut ram).unwrap();
            con.write_mmio(REG_QUEUE_DESC_LOW, base, 0, &mut ram)
                .unwrap();
            con.write_mmio(REG_QUEUE_DRIVER_LOW, base + 0x1000, 0, &mut ram)
                .unwrap();
            con.write_mmio(REG_QUEUE_DEVICE_LOW, base + 0x2000, 0, &mut ram)
                .unwrap();
            con.write_mmio(REG_QUEUE_READY, 1, 0, &mut ram).unwrap();
        }
        con.write_mmio(
            REG_STATUS,
            crate::virtio_mmio::STATUS_FEATURES_OK | STATUS_DRIVER_OK,
            0,
            &mut ram,
        )
        .unwrap();
        (con, ram)
    }

    #[test]
    fn rx_buffering_partial_drain_and_backpressure() {
        let (mut con, mut ram) = setup_console();

        // Push input before any RX descriptors are posted: buffered cleanly.
        let out = con.push_input(b"hello world", 0, &mut ram).unwrap();
        assert!(!out.irq_level);
        assert_eq!(con.rx_buffered(), 11);

        // Post a 5-byte RX buffer and kick queue 0: drains first 5 bytes.
        write_desc(&mut ram, 0x1000, 0, 0x8000, 5, VRING_DESC_F_WRITE, 0);
        push_avail(&mut ram, 0x2000, 0, 0);
        let out = con.write_mmio(REG_QUEUE_NOTIFY, 0, 0, &mut ram).unwrap();
        assert!(out.irq_level);
        assert_eq!(&ram.as_slice()[0x8000..0x8005], b"hello");
        assert_eq!(con.rx_buffered(), 6);

        // Post a 16-byte RX buffer: drains remaining 6 bytes.
        write_desc(&mut ram, 0x1000, 1, 0x8100, 16, VRING_DESC_F_WRITE, 0);
        push_avail(&mut ram, 0x2000, 1, 1);
        con.write_mmio(REG_QUEUE_NOTIFY, 0, 0, &mut ram).unwrap();
        assert_eq!(&ram.as_slice()[0x8100..0x8106], b" world");
        assert_eq!(con.rx_buffered(), 0);

        // Exceeding MAX_RX_QUEUE_BYTES fails closed without dropping prior bytes.
        let huge = vec![b'x'; MAX_RX_QUEUE_BYTES + 1];
        assert!(con.push_input(&huge, 0, &mut ram).is_err());
        assert_eq!(con.rx_buffered(), 0);

        // Pre-reset host input survives Linux's initial driver reset and drains on DRIVER_OK.
        con.push_input(b"early", 0, &mut ram).unwrap();
        assert_eq!(con.rx_buffered(), 5);
        con.write_mmio(REG_STATUS, 0, 0, &mut ram).unwrap();
        assert_eq!(con.rx_buffered(), 5);
        con.write_mmio(REG_DRIVER_FEATURES_SEL, 1, 0, &mut ram)
            .unwrap();
        con.write_mmio(REG_DRIVER_FEATURES, VIRTIO_F_VERSION_1_HIGH, 0, &mut ram)
            .unwrap();
        con.write_mmio(REG_QUEUE_SEL, 0, 0, &mut ram).unwrap();
        con.write_mmio(REG_QUEUE_NUM, 8, 0, &mut ram).unwrap();
        con.write_mmio(REG_QUEUE_DESC_LOW, 0x1000, 0, &mut ram)
            .unwrap();
        con.write_mmio(REG_QUEUE_DRIVER_LOW, 0x2000, 0, &mut ram)
            .unwrap();
        con.write_mmio(REG_QUEUE_DEVICE_LOW, 0x3000, 0, &mut ram)
            .unwrap();
        con.write_mmio(REG_QUEUE_READY, 1, 0, &mut ram).unwrap();
        // Reset avail ring index to 0 and post a descriptor before DRIVER_OK.
        ram.as_mut_slice()[0x2002..0x2004].copy_from_slice(&0u16.to_le_bytes());
        ram.as_mut_slice()[0x8200..0x8208].fill(0);
        write_desc(&mut ram, 0x1000, 0, 0x8200, 8, VRING_DESC_F_WRITE, 0);
        push_avail(&mut ram, 0x2000, 0, 0);
        // Before DRIVER_OK, kick must NOT consume RX buffers.
        con.write_mmio(REG_QUEUE_NOTIFY, 0, 0, &mut ram).unwrap();
        assert_eq!(con.rx_buffered(), 5);
        // Transitioning to DRIVER_OK drains pre-reset buffered bytes immediately.
        let out = con
            .write_mmio(
                REG_STATUS,
                crate::virtio_mmio::STATUS_FEATURES_OK | STATUS_DRIVER_OK,
                0,
                &mut ram,
            )
            .unwrap();
        assert!(out.irq_level);
        assert_eq!(con.rx_buffered(), 0);
        assert_eq!(&ram.as_slice()[0x8200..0x8205], b"early");

        // Malformed used ring on push_input fails atomically without consuming input or mutating RAM.
        con.write_mmio(REG_QUEUE_DEVICE_LOW, 0xffff_f000, 0, &mut ram)
            .unwrap();
        ram.as_mut_slice()[0x8300..0x8308].fill(0);
        write_desc(&mut ram, 0x1000, 1, 0x8300, 8, VRING_DESC_F_WRITE, 0);
        push_avail(&mut ram, 0x2000, 1, 1);
        assert!(con.push_input(b"atomic", 0, &mut ram).is_err());
        assert_eq!(con.rx_buffered(), 0);
        assert_eq!(&ram.as_slice()[0x8300..0x8306], &[0u8; 6]);
    }

    #[test]
    fn tx_emits_stamped_console_output_and_snapshot_validates() {
        let (mut con, mut ram) = setup_console();
        ram.as_mut_slice()[0x9000..0x9005].copy_from_slice(b"hi!\r\n");
        write_desc(&mut ram, 0x4000, 0, 0x9000, 5, 0, 0);
        push_avail(&mut ram, 0x5000, 0, 0);

        let out = con.write_mmio(REG_QUEUE_NOTIFY, 1, 0, &mut ram).unwrap();
        assert!(out.irq_level);
        assert_eq!(out.tx_chunks, vec![b"hi!\r\n".to_vec()]);

        struct Collect(Vec<rewind_trace::Event>);
        impl crate::Observer for Collect {
            fn record(&mut self, step: u64, record: &[u8]) {
                self.0
                    .push(rewind_trace::Event::decode(step, record).unwrap());
            }
        }
        let mut obs = Collect(Vec::new());
        emit_console_output(42, 1234, &out.tx_chunks[0], &mut obs);
        assert_eq!(obs.0.len(), 1);
        assert_eq!(obs.0[0].step, 42);
        assert_eq!(obs.0[0].ns, 1234);
        assert_eq!(
            obs.0[0].kind,
            rewind_trace::EventKind::Output {
                fd: REWIND_TERM_FD,
                bytes: b"hi!\r\n".to_vec(),
            }
        );

        let mut snap = con.snapshot();
        snap.validate().unwrap();
        snap.rx_queue = vec![0u8; MAX_RX_QUEUE_BYTES + 1];
        assert!(snap.validate().is_err());
        snap.rx_queue.clear();
        snap.queues.push(VringState::default());
        assert!(snap.validate().is_err());
    }
}
