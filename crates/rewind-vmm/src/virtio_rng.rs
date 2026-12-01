//! VirtIO-MMIO v2 `virtio-rng` device.
//!
//! Exposes a standard VirtIO-MMIO v2 entropy source (`DEVICE_ID = 4`,
//! `/dev/hwrng`) backed by a deterministic BLAKE3 counter-mode stream seeded
//! from the VM's configured seed and reseeded deterministically on seed forks.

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
    push_used, read_avail_head, restore_queues, set_high, set_low, validate_sync_vring, walk_chain,
    writable_capacity, write_chain_prefix,
};

const VIRTIO_ID_RNG: u32 = 4;
const QUEUE_NUM_MAX: u32 = 64;
const OFFERED_FEATURES: u64 = VIRTIO_F_VERSION_1;

/// Maximum bytes produced for a single guest entropy request.
const MAX_RNG_REQ_BYTES: usize = 4096;

/// Outcome of a `VirtioRng` MMIO write.
#[derive(Debug, Default)]
pub struct RngWriteOutcome {
    pub irq_level: bool,
    pub dirty_pages: Vec<usize>,
}

/// Serializable snapshot of [`VirtioRng`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtioRngSnapshot {
    pub seed: [u8; 32],
    pub counter: u64,
    pub status: u32,
    pub device_features_sel: u32,
    pub driver_features_sel: u32,
    pub driver_features: u64,
    pub queue_sel: u32,
    pub interrupt_status: u32,
    pub queues: Vec<VringState>,
}

impl VirtioRngSnapshot {
    /// Validates structural invariants shared by restore and `rewind gc`.
    pub fn validate(&self) -> Result<()> {
        if self.queues.len() != 1 {
            bail!(
                "virtio-rng snapshot contains {} queues (expected 1)",
                self.queues.len()
            );
        }
        if (self.interrupt_status & !(INT_VRING | INT_CONFIG)) != 0 {
            bail!(
                "virtio-rng snapshot has invalid interrupt_status {:#x}",
                self.interrupt_status
            );
        }
        validate_sync_vring("virtio-rng", 0, &self.queues[0], QUEUE_NUM_MAX)?;
        Ok(())
    }
}

/// VirtIO-MMIO v2 deterministic `virtio-rng` device (queue 0 = requestq).
#[derive(Clone, Debug)]
pub struct VirtioRng {
    seed: [u8; 32],
    counter: u64,
    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    interrupt_status: u32,
    queues: [VringState; 1],
}

impl Default for VirtioRng {
    fn default() -> Self {
        Self::new([0u8; 32])
    }
}

impl VirtioRng {
    pub fn new(vm_seed: [u8; 32]) -> Self {
        let mut hasher = blake3::Hasher::new_derive_key("rewind-vm virtio-rng seed");
        hasher.update(&vm_seed);
        Self {
            seed: *hasher.finalize().as_bytes(),
            counter: 0,
            status: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            interrupt_status: 0,
            queues: [VringState::default()],
        }
    }

    /// Mixes fresh fork-reseed material into the deterministic entropy stream.
    pub fn reseed(&mut self, bytes: &[u8; 32]) {
        let mut hasher = blake3::Hasher::new_derive_key("rewind-vm virtio-rng reseed");
        hasher.update(&self.seed);
        hasher.update(&self.counter.to_le_bytes());
        hasher.update(bytes);
        self.seed = *hasher.finalize().as_bytes();
        self.counter = 0;
    }

    pub fn snapshot(&self) -> VirtioRngSnapshot {
        VirtioRngSnapshot {
            seed: self.seed,
            counter: self.counter,
            status: self.status,
            device_features_sel: self.device_features_sel,
            driver_features_sel: self.driver_features_sel,
            driver_features: self.driver_features,
            queue_sel: self.queue_sel,
            interrupt_status: self.interrupt_status,
            queues: self.queues.to_vec(),
        }
    }

    pub fn restore(&mut self, snap: &VirtioRngSnapshot) {
        self.seed = snap.seed;
        self.counter = snap.counter;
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

    /// Resets volatile transport state while preserving the deterministic PRNG
    /// state so a driver reset cannot replay earlier entropy bytes.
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
    pub fn read_mmio(&self, offset: u16, _size: usize) -> u64 {
        if offset >= REG_CONFIG_BASE {
            return 0;
        }
        let val = match offset {
            REG_MAGIC => VIRTIO_MMIO_MAGIC,
            REG_VERSION => VIRTIO_MMIO_VERSION,
            REG_DEVICE_ID => VIRTIO_ID_RNG,
            REG_VENDOR_ID => VIRTIO_VENDOR_ID,
            REG_DEVICE_FEATURES => match self.device_features_sel {
                0 => 0,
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

    /// Handles a write to the VirtIO-MMIO register page.
    pub fn write_mmio(
        &mut self,
        offset: u16,
        value: u32,
        ram_base: u64,
        ram: &mut Mapping,
    ) -> Result<RngWriteOutcome> {
        let mut outcome = RngWriteOutcome {
            irq_level: self.irq_pending(),
            dirty_pages: Vec::new(),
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
                    self.process_requests(ram_base, ram, &mut outcome.dirty_pages)?;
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

    fn fill_bytes(&mut self, out: &mut [u8]) {
        let mut hasher = blake3::Hasher::new_keyed(&self.seed);
        hasher.update(&self.counter.to_le_bytes());
        self.counter = self.counter.wrapping_add(1);
        hasher.finalize_xof().fill(out);
    }

    fn process_requests(
        &mut self,
        ram_base: u64,
        ram: &mut Mapping,
        dirty_pages: &mut Vec<usize>,
    ) -> Result<()> {
        if (self.status & STATUS_DRIVER_OK) == 0 || !self.queues[0].is_valid(QUEUE_NUM_MAX) {
            return Ok(());
        }
        let pending = check_avail_pending(&self.queues[0], QUEUE_NUM_MAX, ram_base, ram)?;
        if pending == 0 {
            return Ok(());
        }
        // Stage phase: validate every descriptor chain and used-ring entry
        // before advancing the PRNG counter or mutating guest RAM.
        let mut staged = Vec::with_capacity(usize::from(pending));
        for i in 0..pending {
            let avail_idx = self.queues[0].next_avail.wrapping_add(i);
            let head = read_avail_head(&self.queues[0], QUEUE_NUM_MAX, avail_idx, ram_base, ram)?;
            let chain = walk_chain(&self.queues[0], QUEUE_NUM_MAX, head, ram_base, ram)?;
            let cap = writable_capacity(&chain, ram_base, ram)?.min(MAX_RNG_REQ_BYTES);
            preflight_push_used_at(&self.queues[0], QUEUE_NUM_MAX, i, ram_base, ram)?;
            staged.push((head, chain, cap));
        }
        for (head, chain, cap) in staged {
            let wrote = if cap > 0 {
                let mut buf = vec![0u8; cap];
                self.fill_bytes(&mut buf);
                write_chain_prefix(&chain, &buf, ram_base, ram, dirty_pages)?
            } else {
                0
            };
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
}

#[cfg(test)]
mod tests {
    use super::*;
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

    fn setup_rng(seed: [u8; 32]) -> (VirtioRng, Mapping) {
        let mut rng = VirtioRng::new(seed);
        let mut ram = Mapping::anonymous(65536).unwrap();
        rng.write_mmio(REG_DRIVER_FEATURES_SEL, 1, 0, &mut ram)
            .unwrap();
        rng.write_mmio(REG_DRIVER_FEATURES, VIRTIO_F_VERSION_1_HIGH, 0, &mut ram)
            .unwrap();
        rng.write_mmio(REG_STATUS, crate::virtio_mmio::STATUS_FEATURES_OK, 0, &mut ram)
            .unwrap();
        rng.write_mmio(REG_QUEUE_SEL, 0, 0, &mut ram).unwrap();
        rng.write_mmio(REG_QUEUE_NUM, 8, 0, &mut ram).unwrap();
        rng.write_mmio(REG_QUEUE_DESC_LOW, 0x1000, 0, &mut ram)
            .unwrap();
        rng.write_mmio(REG_QUEUE_DRIVER_LOW, 0x2000, 0, &mut ram)
            .unwrap();
        rng.write_mmio(REG_QUEUE_DEVICE_LOW, 0x3000, 0, &mut ram)
            .unwrap();
        rng.write_mmio(REG_QUEUE_READY, 1, 0, &mut ram).unwrap();
        rng.write_mmio(
            REG_STATUS,
            crate::virtio_mmio::STATUS_FEATURES_OK | STATUS_DRIVER_OK,
            0,
            &mut ram,
        )
        .unwrap();
        (rng, ram)
    }

    #[test]
    fn deterministic_stream_reseed_and_snapshot_roundtrip() {
        let (mut rng1, mut ram1) = setup_rng([7u8; 32]);
        let (mut rng2, mut ram2) = setup_rng([7u8; 32]);
        let (mut rng3, mut ram3) = setup_rng([8u8; 32]);

        for ram in [&mut ram1, &mut ram2, &mut ram3] {
            write_desc(
                ram,
                0x1000,
                0,
                0x5000,
                16,
                VRING_DESC_F_WRITE | VRING_DESC_F_NEXT,
                1,
            );
            write_desc(ram, 0x1000, 1, 0x5010, 16, VRING_DESC_F_WRITE, 0);
            push_avail(ram, 0x2000, 0, 0);
        }

        let out1 = rng1.write_mmio(REG_QUEUE_NOTIFY, 0, 0, &mut ram1).unwrap();
        let _ = rng2.write_mmio(REG_QUEUE_NOTIFY, 0, 0, &mut ram2).unwrap();
        let _ = rng3.write_mmio(REG_QUEUE_NOTIFY, 0, 0, &mut ram3).unwrap();
        assert!(out1.irq_level);
        assert_eq!(ram1.as_slice()[0x5000..0x5020], ram2.as_slice()[0x5000..0x5020]);
        assert_ne!(ram1.as_slice()[0x5000..0x5020], ram3.as_slice()[0x5000..0x5020]);

        // Snapshot before reseed, then reseed and verify divergence + restore replay.
        let snap = rng1.snapshot();
        snap.validate().unwrap();

        rng2.reseed(&[0x99u8; 32]);
        for ram in [&mut ram1, &mut ram2] {
            write_desc(ram, 0x1000, 2, 0x6000, 32, VRING_DESC_F_WRITE, 0);
            push_avail(ram, 0x2000, 1, 2);
        }
        rng1.write_mmio(REG_QUEUE_NOTIFY, 0, 0, &mut ram1).unwrap();
        rng2.write_mmio(REG_QUEUE_NOTIFY, 0, 0, &mut ram2).unwrap();
        assert_ne!(ram1.as_slice()[0x6000..0x6020], ram2.as_slice()[0x6000..0x6020]);

        // Restore rng2 to pre-reseed snapshot: must reproduce rng1's exact bytes.
        rng2.restore(&snap);
        ram2.as_mut_slice()[0x6000..0x6020].fill(0);
        write_desc(&mut ram2, 0x1000, 2, 0x6000, 32, VRING_DESC_F_WRITE, 0);
        push_avail(&mut ram2, 0x2000, 1, 2);
        rng2.write_mmio(REG_QUEUE_NOTIFY, 0, 0, &mut ram2).unwrap();
        assert_eq!(ram1.as_slice()[0x6000..0x6020], ram2.as_slice()[0x6000..0x6020]);

        let mut bad = snap.clone();
        bad.queues.push(VringState::default());
        assert!(bad.validate().is_err());

        let mut mismatch = snap;
        mismatch.queues[0].next_used = mismatch.queues[0].next_avail.wrapping_add(1);
        assert!(mismatch.validate().is_err());
    }
}
