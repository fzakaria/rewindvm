//! Keyframes on Linux ARM64 KVM: capturing and restoring complete vCPU state
//! via `KVM_GET_REG_LIST` / `KVM_GET_ONE_REG` / `KVM_SET_ONE_REG`, device
//! state, and content-addressed guest memory.

use anyhow::{Context, Result, bail};
use kvm_bindings::{
    KVM_ARM_IRQ_TYPE_SHIFT, KVM_ARM_IRQ_TYPE_SPI, KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
    KVM_DEV_ARM_VGIC_GRP_DIST_REGS, KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO,
    KVM_DEV_ARM_VGIC_GRP_NR_IRQS, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, KVM_REG_ARM_COPROC_MASK,
    KVM_REG_ARM_DEMUX, KVM_REG_ARM_FW, KVM_REG_ARM_FW_FEAT_BMAP, KVM_REG_ARM64_SYSREG_CRM_SHIFT,
    KVM_REG_ARM64_SYSREG_CRN_SHIFT, KVM_REG_ARM64_SYSREG_OP0_SHIFT,
    KVM_REG_ARM64_SYSREG_OP1_SHIFT, KVM_REG_ARM64_SYSREG_OP2_SHIFT, KVM_REG_SIZE_MASK,
    KVM_REG_SIZE_SHIFT, RegList, VGIC_LEVEL_INFO_LINE_LEVEL, kvm_device_attr,
};
use kvm_ioctls::{DeviceFd, VcpuExit, VcpuFd};
use serde::{Deserialize, Serialize};

use crate::arm64::layout::{
    PAGE_SIZE, RAM_BASE, VIRTIO_BLK_SPI_INTID, VIRTIO_CONSOLE_SPI_INTID, VIRTIO_FS_SPI_INTID,
    VIRTIO_GPU_SPI_INTID, VIRTIO_INPUT_KBD_SPI_INTID, VIRTIO_INPUT_PTR_SPI_INTID,
    VIRTIO_NET_SPI_INTID, VIRTIO_RNG_SPI_INTID, VIRTIO_VSOCK_SPI_INTID,
};
use crate::kvm_arm64::state::{is_host_timer_reg, is_id_sysreg, reg_name};
use crate::pv::Clock;
use crate::{Config, DirtyLog, Machine};

/// Where keyframe pages go: a content-addressed page store.
pub trait Pages {
    fn put_all(&mut self, pages: &[&[u8]]) -> Result<Vec<[u8; 32]>>;
    fn get(&self, hash: &[u8; 32], out: &mut [u8]) -> Result<()>;
    /// Optional path to a `rewind-store` directory backing these pages.
    /// Cluster workers open it directly in parallel instead of copying raw
    /// page bytes across IPC channels.
    fn store_path(&self) -> Option<&std::path::Path> {
        None
    }
}

/// The hash the all-zero page goes by; see rewind-store.
pub const ZERO_PAGE: [u8; 32] = [0; 32];

/// A machine captured at a step.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Keyframe {
    pub step: u64,
    pub parent: Option<u64>,
    pub(crate) cpu: CpuState,
    pub(crate) irqchips: Vec<Vec<u8>>,
    pub(crate) devices: DeviceState,
    pub pages: Vec<(u32, [u8; 32])>,
}

/// Keyframe metadata preceding `pages`.
#[derive(Debug, Deserialize)]
pub struct KeyframeHead {
    step: u64,
    parent: Option<u64>,
    cpu: CpuState,
    irqchips: Vec<Vec<u8>>,
    devices: DeviceState,
}

impl Keyframe {
    pub fn from_head(head: KeyframeHead, pages: Vec<(u32, [u8; 32])>) -> Keyframe {
        Keyframe {
            step: head.step,
            parent: head.parent,
            cpu: head.cpu,
            irqchips: head.irqchips,
            devices: head.devices,
            pages,
        }
    }

    /// Out-of-band VirtIO-MMIO device state serialized in versioned envelopes.
    pub fn virtio_state(&self) -> &crate::virtio_mmio::VirtioDevicesSnapshot {
        &self.devices.virtio
    }

    /// Replaces the out-of-band VirtIO-MMIO device state after decoding a
    /// versioned envelope.
    pub fn set_virtio_state(&mut self, virtio: crate::virtio_mmio::VirtioDevicesSnapshot) {
        self.devices.virtio = virtio;
    }

    /// Returns a zeroed keyframe whose architecture-specific CPU state is valid
    /// for `state_differences` in unit tests.
    #[doc(hidden)]
    pub fn blank_for_test() -> Keyframe {
        Keyframe::default()
    }

    /// Out-of-band x86_64 KVM nested state (unused on ARM64 KVM; kept for
    /// cross-platform envelope codec parity).
    pub fn nested_state(&self) -> Option<&[u8]> {
        self.devices.nested_state.as_deref()
    }

    /// Replaces the out-of-band x86_64 KVM nested state after decoding a
    /// versioned envelope.
    pub fn set_nested_state(&mut self, nested_state: Option<Vec<u8>>) {
        self.devices.nested_state = nested_state;
    }

    /// Whether the guest's last exit said nothing is runnable with no timer
    /// armed. Stored out-of-band in format 4+ keyframes.
    pub fn monitor_idle(&self) -> bool {
        self.devices.idle
    }

    /// Sets the monitor's idle flag after decoding a versioned keyframe
    /// envelope.
    pub fn set_monitor_idle(&mut self, idle: bool) {
        self.devices.idle = idle;
    }
}

/// Complete architectural ARM64 vCPU state captured from Linux KVM.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CpuState {
    /// Every register returned by `KVM_GET_REG_LIST` as `(reg_id, bytes)`.
    pub(crate) regs: Vec<(u64, Vec<u8>)>,
    /// Whether the monitor's virtual IRQ line (`KVM_ARM_IRQ_TYPE_CPU`) is asserted.
    pub(crate) irq_pending: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct DeviceState {
    pub(crate) now: u64,
    pub(crate) deadline: Option<u64>,
    pub(crate) shared: Option<u64>,
    pub(crate) epoch: u64,
    pub(crate) step: u64,
    pub(crate) branches: u64,
    /// Out-of-band VirtIO-MMIO device state, skipped from the v1 bincode body
    /// so historical keyframes remain byte-for-byte decodable.
    #[serde(skip)]
    pub(crate) virtio: crate::virtio_mmio::VirtioDevicesSnapshot,
    /// Out-of-band x86_64 nested KVM state (unused on ARM64 KVM; kept for
    /// cross-platform envelope codec parity).
    #[serde(skip)]
    pub(crate) nested_state: Option<Vec<u8>>,
    /// Whether the guest's last exit said nothing is runnable with no timer
    /// armed. Stored out-of-band in format 4+ keyframes.
    #[serde(skip)]
    pub(crate) idle: bool,
}

#[cfg(not(test))]
const PUT_AT_ONCE: usize = 16_384;
#[cfg(test)]
const PUT_AT_ONCE: usize = 16;

fn reg_byte_len(id: u64) -> Option<usize> {
    let shift = (id & KVM_REG_SIZE_MASK) >> KVM_REG_SIZE_SHIFT;
    if shift > 10 {
        return None;
    }
    Some(1usize << shift)
}

fn is_readonly_or_fw_reg(id: u64) -> bool {
    if is_id_sysreg(id) {
        return true;
    }
    let coproc = (id as u32) & KVM_REG_ARM_COPROC_MASK;
    matches!(
        coproc,
        KVM_REG_ARM_DEMUX | KVM_REG_ARM_FW | KVM_REG_ARM_FW_FEAT_BMAP
    )
}

fn put_pages(
    pages: &mut dyn Pages,
    ram: &[u8],
    indices: &[usize],
    parent: Option<u64>,
) -> Result<Vec<(u32, [u8; 32])>> {
    let mut stored = Vec::new();
    for batch in indices.chunks(PUT_AT_ONCE) {
        let contents: Vec<&[u8]> = batch
            .iter()
            .map(|&i| &ram[i * PAGE_SIZE..(i + 1) * PAGE_SIZE])
            .collect();
        let hashes = pages.put_all(&contents)?;
        if hashes.len() != batch.len() {
            bail!(
                "{} pages were put and {} hashes came back",
                batch.len(),
                hashes.len()
            );
        }
        for (&i, hash) in batch.iter().zip(hashes) {
            if parent.is_some() || hash != ZERO_PAGE {
                stored.push((i as u32, hash));
            }
        }
    }
    Ok(stored)
}

/// Validates a single-boot RAM keyframe chain (full keyframe first and every
/// page index inside `ram_pages`), returning the final non-zero page map.
/// Shared by [`Machine::restore`], cluster restore, and `rewind gc`.
pub fn validate_keyframe_chain<'a>(
    chain: &[&'a Keyframe],
    ram_pages: usize,
) -> Result<Vec<(u32, &'a [u8; 32])>> {
    let first = chain.first().context("restoring from no keyframes")?;
    if first.parent.is_some() {
        bail!("a keyframe chain must start with a full keyframe");
    }
    final_pages(chain.iter().copied(), ram_pages)
}

pub(crate) fn final_pages<'a>(
    chain: impl IntoIterator<Item = &'a Keyframe>,
    ram_pages: usize,
) -> Result<Vec<(u32, &'a [u8; 32])>> {
    let mut map: std::collections::BTreeMap<u32, &'a [u8; 32]> = std::collections::BTreeMap::new();
    for kf in chain {
        for (page, hash) in &kf.pages {
            if *page as usize >= ram_pages {
                bail!(
                    "keyframe at step {} names page {page}, past the machine's {ram_pages}",
                    kf.step
                );
            }
            if *hash == ZERO_PAGE {
                map.remove(page);
            } else {
                map.insert(*page, hash);
            }
        }
    }
    Ok(map.into_iter().collect())
}

const MAX_PAGE_READERS: usize = 16;
const PAGES_PER_READER: usize = 4096;

pub(crate) fn read_pages(
    ram: &mut [u8],
    restored: &[(u32, &[u8; 32])],
    pages: &(dyn Pages + Sync),
) -> Result<()> {
    if restored.is_empty() {
        return Ok(());
    }
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(MAX_PAGE_READERS)
        .min(restored.len().div_ceil(PAGES_PER_READER))
        .max(1);
    if threads == 1 {
        for &(page, hash) in restored {
            let start = page as usize * PAGE_SIZE;
            pages.get(hash, &mut ram[start..start + PAGE_SIZE])?;
        }
        return Ok(());
    }

    let mut slots: Vec<Option<&mut [u8]>> = ram.chunks_mut(PAGE_SIZE).map(Some).collect();
    let mut work = Vec::with_capacity(restored.len());
    for &(index, hash) in restored {
        let slot = slots
            .get_mut(index as usize)
            .and_then(Option::take)
            .with_context(|| format!("page {index} is restored twice or past the memory"))?;
        work.push((slot, hash));
    }
    let share = work.len().div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        let readers: Vec<_> = work
            .chunks_mut(share)
            .map(|part| {
                scope.spawn(move || -> Result<()> {
                    for (out, hash) in part.iter_mut() {
                        pages.get(hash, out)?;
                    }
                    Ok(())
                })
            })
            .collect();
        for reader in readers {
            reader.join().expect("a page reader panicked")?;
        }
        Ok(())
    })
}

/// CPU, device, and copied dirty guest memory pages captured from a live
/// [`Machine`] on its pinned vCPU thread, ready to be committed into a
/// [`Pages`] store via [`finish_keyframe`].
#[derive(Debug, Serialize, Deserialize)]
pub struct PreparedKeyframe {
    pub step: u64,
    pub parent: Option<u64>,
    pub(crate) cpu: CpuState,
    pub(crate) irqchips: Vec<Vec<u8>>,
    pub(crate) devices: DeviceState,
    pub(crate) indices: Vec<usize>,
    pub(crate) data: Vec<u8>,
}

/// Complete serializable ARM64 KVM vGICv3 state stored in `irqchips[0]`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct GicV3Snapshot {
    nr_irqs: u32,
    mpidr_aff: u32,
    gicd_ctlr: u32,
    gicd_statusr: u32,
    dist_u32: Vec<(u64, u32)>,
    dist_isenabler: Vec<(u64, u32)>,
    dist_ispendr: Vec<(u64, u32)>,
    dist_isactiver: Vec<(u64, u32)>,
    dist_irouter: Vec<(u64, u64)>,
    redist_u32: Vec<(u64, u32)>,
    redist_u64: Vec<(u64, u64)>,
    redist_isenabler0: u32,
    redist_ispendr0: u32,
    redist_isactiver0: u32,
    cpu_sysregs: Vec<(u64, u64)>,
    level_info: Vec<(u32, u32)>,
}

const GICD_CTLR: u64 = 0x0000;
const GICD_STATUSR: u64 = 0x0010;
const GICD_IGROUPR: u64 = 0x0080;
const GICD_ISENABLER: u64 = 0x0100;
const GICD_ICENABLER: u64 = 0x0180;
const GICD_ISPENDR: u64 = 0x0200;
const GICD_ICPENDR: u64 = 0x0280;
const GICD_ISACTIVER: u64 = 0x0300;
const GICD_ICACTIVER: u64 = 0x0380;
const GICD_IPRIORITYR: u64 = 0x0400;
const GICD_ICFGR: u64 = 0x0c00;
const GICD_IGRPMODR: u64 = 0x0d00;
const GICD_IROUTER: u64 = 0x6000;

const GICR_CTLR: u64 = 0x0000;
const GICR_STATUSR: u64 = 0x0010;
const GICR_WAKER: u64 = 0x0014;
const GICR_PROPBASER: u64 = 0x0070;
const GICR_PENDBASER: u64 = 0x0078;
const GICR_SGI_BASE: u64 = 0x1_0000;
const GICR_IGROUPR0: u64 = GICR_SGI_BASE + 0x0080;
const GICR_ISENABLER0: u64 = GICR_SGI_BASE + 0x0100;
const GICR_ICENABLER0: u64 = GICR_SGI_BASE + 0x0180;
const GICR_ISPENDR0: u64 = GICR_SGI_BASE + 0x0200;
const GICR_ICPENDR0: u64 = GICR_SGI_BASE + 0x0280;
const GICR_ISACTIVER0: u64 = GICR_SGI_BASE + 0x0300;
const GICR_ICACTIVER0: u64 = GICR_SGI_BASE + 0x0380;
const GICR_IPRIORITYR0: u64 = GICR_SGI_BASE + 0x0400;
const GICR_ICFGR0: u64 = GICR_SGI_BASE + 0x0c00;
const GICR_IGRPMODR0: u64 = GICR_SGI_BASE + 0x0d00;

const KVM_REG_MPIDR_EL1: u64 = 0x6030_0000_0013_c005;

const fn icc_sysreg_attr(op0: u64, op1: u64, crn: u64, crm: u64, op2: u64) -> u64 {
    (op0 << KVM_REG_ARM64_SYSREG_OP0_SHIFT)
        | (op1 << KVM_REG_ARM64_SYSREG_OP1_SHIFT)
        | (crn << KVM_REG_ARM64_SYSREG_CRN_SHIFT)
        | (crm << KVM_REG_ARM64_SYSREG_CRM_SHIFT)
        | (op2 << KVM_REG_ARM64_SYSREG_OP2_SHIFT)
}

const ICC_SYSREGS: &[u64] = &[
    icc_sysreg_attr(3, 0, 12, 12, 5), // ICC_SRE_EL1
    icc_sysreg_attr(3, 0, 12, 12, 4), // ICC_CTLR_EL1
    icc_sysreg_attr(3, 0, 4, 6, 0),   // ICC_PMR_EL1
    icc_sysreg_attr(3, 0, 12, 8, 3),  // ICC_BPR0_EL1
    icc_sysreg_attr(3, 0, 12, 12, 3), // ICC_BPR1_EL1
    icc_sysreg_attr(3, 0, 12, 8, 4),  // ICC_AP0R0_EL1
    icc_sysreg_attr(3, 0, 12, 9, 0),  // ICC_AP1R0_EL1
    icc_sysreg_attr(3, 0, 12, 12, 6), // ICC_IGRPEN0_EL1
    icc_sysreg_attr(3, 0, 12, 12, 7), // ICC_IGRPEN1_EL1
];

fn gic_get_u32(gic: &DeviceFd, group: u32, attr_id: u64) -> Result<u32> {
    let mut val = 0u32;
    let mut attr = kvm_device_attr {
        group,
        attr: attr_id,
        addr: (&raw mut val) as u64,
        flags: 0,
    };
    // SAFETY: `val` is an aligned writable `u32` matching KVM's 32-bit GIC attr size.
    unsafe { gic.get_device_attr(&mut attr) }
        .with_context(|| format!("reading GICv3 attr group={group} attr={attr_id:#x}"))?;
    Ok(val)
}

fn gic_set_u32(gic: &DeviceFd, group: u32, attr_id: u64, mut val: u32) -> Result<()> {
    let attr = kvm_device_attr {
        group,
        attr: attr_id,
        addr: (&raw mut val) as u64,
        flags: 0,
    };
    gic.set_device_attr(&attr)
        .with_context(|| format!("writing GICv3 attr group={group} attr={attr_id:#x}"))
}

fn gic_get_u64(gic: &DeviceFd, group: u32, attr_id: u64) -> Result<u64> {
    let mut val = 0u64;
    let mut attr = kvm_device_attr {
        group,
        attr: attr_id,
        addr: (&raw mut val) as u64,
        flags: 0,
    };
    // SAFETY: `val` is an aligned writable `u64` matching KVM's 64-bit GIC attr size.
    unsafe { gic.get_device_attr(&mut attr) }
        .with_context(|| format!("reading GICv3 64-bit attr group={group} attr={attr_id:#x}"))?;
    Ok(val)
}

fn gic_set_u64(gic: &DeviceFd, group: u32, attr_id: u64, mut val: u64) -> Result<()> {
    let attr = kvm_device_attr {
        group,
        attr: attr_id,
        addr: (&raw mut val) as u64,
        flags: 0,
    };
    gic.set_device_attr(&attr)
        .with_context(|| format!("writing GICv3 64-bit attr group={group} attr={attr_id:#x}"))
}

fn vcpu_mpidr_aff(vcpu: &VcpuFd) -> u32 {
    let mut buf = [0u8; 8];
    if vcpu.get_one_reg(KVM_REG_MPIDR_EL1, &mut buf).is_err() {
        return 0;
    }
    let mpidr = u64::from_le_bytes(buf);
    ((mpidr & 0xff)
        | (((mpidr >> 8) & 0xff) << 8)
        | (((mpidr >> 16) & 0xff) << 16)
        | (((mpidr >> 32) & 0xff) << 24)) as u32
}

fn capture_gic_v3(gic: &DeviceFd, vcpu: &VcpuFd) -> Result<Vec<u8>> {
    let nr_irqs = gic_get_u32(gic, KVM_DEV_ARM_VGIC_GRP_NR_IRQS, 0)?.max(64);
    let mpidr_aff = vcpu_mpidr_aff(vcpu);
    let mpidr_hi = u64::from(mpidr_aff) << 32;

    let gicd_ctlr = gic_get_u32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_CTLR)?;
    let gicd_statusr = gic_get_u32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_STATUSR)?;

    let mut dist_u32 = Vec::new();
    let mut dist_isenabler = Vec::new();
    let mut dist_ispendr = Vec::new();
    let mut dist_isactiver = Vec::new();
    let mut dist_irouter = Vec::new();

    for bank in 1..(nr_irqs / 32) {
        let off = u64::from(bank) * 4;
        dist_u32.push((
            GICD_IGROUPR + off,
            gic_get_u32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_IGROUPR + off)?,
        ));
        dist_u32.push((
            GICD_IGRPMODR + off,
            gic_get_u32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_IGRPMODR + off)?,
        ));
        dist_isenabler.push((
            GICD_ISENABLER + off,
            gic_get_u32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_ISENABLER + off)?,
        ));
        dist_ispendr.push((
            GICD_ISPENDR + off,
            gic_get_u32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_ISPENDR + off)?,
        ));
        dist_isactiver.push((
            GICD_ISACTIVER + off,
            gic_get_u32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_ISACTIVER + off)?,
        ));
    }
    for i in 8..(nr_irqs / 4) {
        let off = GICD_IPRIORITYR + u64::from(i) * 4;
        dist_u32.push((off, gic_get_u32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, off)?));
    }
    for i in 2..(nr_irqs / 16) {
        let off = GICD_ICFGR + u64::from(i) * 4;
        dist_u32.push((off, gic_get_u32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, off)?));
    }
    for irq in 32..nr_irqs {
        let off = GICD_IROUTER + u64::from(irq) * 8;
        dist_irouter.push((off, gic_get_u64(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, off)?));
    }

    let mut redist_u32 = Vec::new();
    for off in [GICR_CTLR, GICR_STATUSR, GICR_WAKER, GICR_IGROUPR0, GICR_IGRPMODR0] {
        redist_u32.push((
            off,
            gic_get_u32(gic, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, mpidr_hi | off)?,
        ));
    }
    for i in 0..8u64 {
        let off = GICR_IPRIORITYR0 + i * 4;
        redist_u32.push((
            off,
            gic_get_u32(gic, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, mpidr_hi | off)?,
        ));
    }
    for i in 0..2u64 {
        let off = GICR_ICFGR0 + i * 4;
        redist_u32.push((
            off,
            gic_get_u32(gic, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, mpidr_hi | off)?,
        ));
    }
    let redist_u64 = vec![
        (
            GICR_PROPBASER,
            gic_get_u64(
                gic,
                KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
                mpidr_hi | GICR_PROPBASER,
            )?,
        ),
        (
            GICR_PENDBASER,
            gic_get_u64(
                gic,
                KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
                mpidr_hi | GICR_PENDBASER,
            )?,
        ),
    ];
    let redist_isenabler0 = gic_get_u32(
        gic,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_hi | GICR_ISENABLER0,
    )?;
    let redist_ispendr0 = gic_get_u32(
        gic,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_hi | GICR_ISPENDR0,
    )?;
    let redist_isactiver0 = gic_get_u32(
        gic,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_hi | GICR_ISACTIVER0,
    )?;

    let mut cpu_sysregs = Vec::with_capacity(ICC_SYSREGS.len());
    for &reg in ICC_SYSREGS {
        if let Ok(val) = gic_get_u64(gic, KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS, mpidr_hi | reg) {
            cpu_sysregs.push((reg, val));
        }
    }

    let mut level_info = Vec::new();
    let mut base = 0u32;
    while base < nr_irqs {
        let attr = mpidr_hi | (u64::from(VGIC_LEVEL_INFO_LINE_LEVEL) << 10) | u64::from(base);
        let val = gic_get_u32(gic, KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO, attr)?;
        level_info.push((base, val));
        base += 32;
    }

    let snap = GicV3Snapshot {
        nr_irqs,
        mpidr_aff,
        gicd_ctlr,
        gicd_statusr,
        dist_u32,
        dist_isenabler,
        dist_ispendr,
        dist_isactiver,
        dist_irouter,
        redist_u32,
        redist_u64,
        redist_isenabler0,
        redist_ispendr0,
        redist_isactiver0,
        cpu_sysregs,
        level_info,
    };
    bincode::serialize(&snap).context("serializing ARM64 KVM GICv3 snapshot")
}

fn validate_gic_v3(gic: &DeviceFd, blob: &[u8]) -> Result<()> {
    let snap: GicV3Snapshot =
        bincode::deserialize(blob).context("deserializing ARM64 KVM GICv3 snapshot")?;
    let mpidr_hi = u64::from(snap.mpidr_aff) << 32;

    // Linux KVM resets `GICR_PROPBASER` to 0 at vGIC creation, but any
    // userspace write with InnerCache (bits 9:7) == 0 is canonicalized to
    // RaWaWb (0x180). If the live register already differs from such a saved
    // value, an in-place restore cannot reproduce it faithfully; reject during
    // preflight before touching RAM or CPU registers.
    for &(off, val) in &snap.redist_u64 {
        let live = gic_get_u64(gic, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, mpidr_hi | off)?;
        if live != val && off == GICR_PROPBASER && (val & (0b111 << 7)) == 0 {
            bail!(
                "cannot restore GICR_PROPBASER in place from {live:#x} to {val:#x}: \
                 Linux KVM canonicalizes InnerCache=0 to RaWaWb (0x180)"
            );
        }
    }
    Ok(())
}

fn restore_gic_v3(gic: &DeviceFd, blob: &[u8]) -> Result<()> {
    let snap: GicV3Snapshot =
        bincode::deserialize(blob).context("deserializing ARM64 KVM GICv3 snapshot")?;
    let mpidr_hi = u64::from(snap.mpidr_aff) << 32;

    // 1. Disable distributor while loading state.
    gic_set_u32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_CTLR, 0)?;
    gic_set_u32(
        gic,
        KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
        GICD_STATUSR,
        snap.gicd_statusr,
    )?;
    for &(off, val) in &snap.dist_u32 {
        gic_set_u32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, off, val)?;
    }
    for &(off, val) in &snap.dist_irouter {
        gic_set_u64(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, off, val)?;
    }
    // Clear stale enable/pending/active bits before setting saved bits so
    // in-place rewinds drop later-timeline interrupts cleanly. On KVM vGICv3,
    // userspace `GICD_ISPENDR` reads/writes `irq->pending_latch` independently
    // of `irq->line_level` (`KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO`).
    for &(off, val) in &snap.dist_isenabler {
        let clear_off = off + (GICD_ICENABLER - GICD_ISENABLER);
        gic_set_u32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, clear_off, u32::MAX)?;
        gic_set_u32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, off, val)?;
    }
    for &(off, val) in &snap.dist_ispendr {
        let clear_off = off + (GICD_ICPENDR - GICD_ISPENDR);
        gic_set_u32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, clear_off, u32::MAX)?;
        gic_set_u32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, off, val)?;
    }
    for &(off, val) in &snap.dist_isactiver {
        let clear_off = off + (GICD_ICACTIVER - GICD_ISACTIVER);
        gic_set_u32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, clear_off, u32::MAX)?;
        gic_set_u32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, off, val)?;
    }

    // 2. Restore redistributor registers and SGI/PPI state.
    for &(off, val) in &snap.redist_u64 {
        // Writing 0 to an untouched GICR_PROPBASER causes Linux KVM to
        // canonicalize InnerCache (bits 9:7) from 0 to RaWaWb (0x180),
        // diverging from a fresh-boot replay. Skip redundant writes when the
        // live register already matches `val`.
        if gic_get_u64(gic, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, mpidr_hi | off)? != val {
            gic_set_u64(gic, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, mpidr_hi | off, val)?;
        }
    }
    for &(off, val) in &snap.redist_u32 {
        gic_set_u32(gic, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, mpidr_hi | off, val)?;
    }
    gic_set_u32(
        gic,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_hi | GICR_ICENABLER0,
        u32::MAX,
    )?;
    gic_set_u32(
        gic,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_hi | GICR_ISENABLER0,
        snap.redist_isenabler0,
    )?;
    gic_set_u32(
        gic,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_hi | GICR_ICPENDR0,
        u32::MAX,
    )?;
    gic_set_u32(
        gic,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_hi | GICR_ISPENDR0,
        snap.redist_ispendr0,
    )?;
    gic_set_u32(
        gic,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_hi | GICR_ICACTIVER0,
        u32::MAX,
    )?;
    gic_set_u32(
        gic,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_hi | GICR_ISACTIVER0,
        snap.redist_isactiver0,
    )?;

    // 3. Restore level-triggered input line state.
    for &(base, val) in &snap.level_info {
        let attr = mpidr_hi | (u64::from(VGIC_LEVEL_INFO_LINE_LEVEL) << 10) | u64::from(base);
        gic_set_u32(gic, KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO, attr, val)?;
    }

    // 4. Restore CPU interface system registers (`ICC_*_EL1`), propagating
    //    errors on every supported register captured from the source GICv3.
    for &(reg, val) in &snap.cpu_sysregs {
        gic_set_u64(gic, KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS, mpidr_hi | reg, val)?;
    }

    // 5. Re-enable distributor with its saved `GICD_CTLR`.
    gic_set_u32(
        gic,
        KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
        GICD_CTLR,
        snap.gicd_ctlr,
    )?;
    Ok(())
}

/// Commits a [`PreparedKeyframe`] into `pages`, returning the finalized
/// [`Keyframe`].
pub fn finish_keyframe(prepared: PreparedKeyframe, pages: &mut dyn Pages) -> Result<Keyframe> {
    let mut stored = Vec::new();
    for (batch_idx, batch) in prepared.indices.chunks(PUT_AT_ONCE).enumerate() {
        let base = batch_idx * PUT_AT_ONCE;
        let contents: Vec<&[u8]> = (0..batch.len())
            .map(|k| {
                let off = (base + k) * PAGE_SIZE;
                &prepared.data[off..off + PAGE_SIZE]
            })
            .collect();
        let hashes = pages.put_all(&contents)?;
        if hashes.len() != batch.len() {
            bail!(
                "{} pages were put and {} hashes came back",
                batch.len(),
                hashes.len()
            );
        }
        for (&i, hash) in batch.iter().zip(hashes) {
            if prepared.parent.is_some() || hash != ZERO_PAGE {
                stored.push((i as u32, hash));
            }
        }
    }
    Ok(Keyframe {
        step: prepared.step,
        parent: prepared.parent,
        cpu: prepared.cpu,
        irqchips: prepared.irqchips,
        devices: prepared.devices,
        pages: stored,
    })
}

impl Machine {
    /// Captures dirty pages, CPU state, and device state without touching the
    /// [`Pages`] store, so cluster workers can prepare keyframes concurrently.
    pub fn prepare_keyframe(&mut self, parent: Option<u64>) -> Result<PreparedKeyframe> {
        self.check_not_poisoned()?;
        self.complete_pending_exit()?;

        let _ = self.dirty_pages()?;
        // `keyframe_dirty_pages` retains every drained dirty page until the
        // coordinator commits the prepared keyframe via `commit_prepared_keyframe`,
        // so a store or sibling failure never drops delta pages (#1199).
        let mut indices: Vec<usize> = match parent {
            None => self.dev.ram.written_pages(),
            Some(_) => self.dev.keyframe_dirty_pages.to_vec(),
        };
        if let Some(shared) = self.dev.shared
            && let Some(off) = shared.checked_sub(RAM_BASE)
        {
            indices.push(off as usize / PAGE_SIZE);
        }
        if !indices.is_empty() {
            indices.sort_unstable();
            indices.dedup();
        }

        let ram = self.dev.ram.as_slice();
        let mut data = Vec::with_capacity(indices.len() * PAGE_SIZE);
        for &i in &indices {
            data.extend_from_slice(&ram[i * PAGE_SIZE..(i + 1) * PAGE_SIZE]);
        }

        let (cpu, irqchips, devices) = self.state()?;
        Ok(PreparedKeyframe {
            step: self.dev.step,
            parent,
            cpu,
            irqchips,
            devices,
            indices,
            data,
        })
    }

    /// Captures the ARM64 KVM VM at its current step.
    pub fn keyframe(&mut self, pages: &mut dyn Pages, parent: Option<u64>) -> Result<Keyframe> {
        self.check_not_poisoned()?;
        self.complete_pending_exit()?;

        let _ = self.dirty_pages()?;
        let mut indices: Vec<usize> = match parent {
            None => self.dev.ram.written_pages(),
            Some(_) => self.dev.keyframe_dirty_pages.to_vec(),
        };
        if let Some(shared) = self.dev.shared
            && let Some(off) = shared.checked_sub(RAM_BASE)
        {
            indices.push(off as usize / PAGE_SIZE);
        }
        if !indices.is_empty() {
            indices.sort_unstable();
            indices.dedup();
        }

        let stored = put_pages(pages, self.dev.ram.as_slice(), &indices, parent)?;
        if parent.is_none() && self.dirty_log == DirtyLog::On {
            self.set_keyframe_origin(stored.clone());
        }
        let (cpu, irqchips, devices) = self.state()?;
        self.dev.keyframe_dirty_pages.clear();
        Ok(Keyframe {
            step: self.dev.step,
            parent,
            cpu,
            irqchips,
            devices,
            pages: stored,
        })
    }

    /// Captures a full standalone keyframe without reading or clearing KVM's
    /// dirty log (for zero-perturbation live inspection).
    pub fn snapshot_non_destructive(&mut self, pages: &mut dyn Pages) -> Result<Keyframe> {
        self.complete_pending_exit()?;

        let ram = self.dev.ram.as_slice();
        let page_count = ram.len() / PAGE_SIZE;
        let mut indices = Vec::new();
        for i in 0..page_count {
            let chunk = &ram[i * PAGE_SIZE..(i + 1) * PAGE_SIZE];
            if chunk.iter().any(|&b| b != 0) {
                indices.push(i);
            }
        }
        let stored = put_pages(pages, ram, &indices, None)?;
        let (cpu, irqchips, devices) = self.state()?;
        Ok(Keyframe {
            step: self.dev.step,
            parent: None,
            cpu,
            irqchips,
            devices,
            pages: stored,
        })
    }

    /// Completes a pending `KVM_EXIT_MMIO` instruction (`kvm_handle_mmio_return`
    /// writes the loaded register and increments `PC` on the next `KVM_RUN`)
    /// without executing any further guest instruction.
    pub fn complete_pending_exit(&mut self) -> Result<()> {
        if !self.pending_exit {
            return Ok(());
        }
        self.vcpu.set_kvm_immediate_exit(1);
        let outcome = match self.vcpu.run() {
            Ok(VcpuExit::Intr) => Ok(()),
            Err(e) if e.errno() == libc::EINTR => Ok(()),
            other => Err(anyhow::anyhow!(
                "completing pending ARM64 KVM MMIO exit: {other:?}"
            )),
        };
        self.vcpu.set_kvm_immediate_exit(0);
        outcome?;
        self.pending_exit = false;
        Ok(())
    }

    pub(crate) fn state(&self) -> Result<(CpuState, Vec<Vec<u8>>, DeviceState)> {
        let devices = DeviceState {
            now: self.dev.clock.now,
            deadline: self.dev.clock.deadline,
            shared: self.dev.shared,
            epoch: self.dev.epoch,
            step: self.dev.step,
            branches: self.branches(),
            virtio: crate::virtio_mmio::VirtioDevicesSnapshot {
                fs: self.virtio_fs.clone(),
                vsock: self
                    .virtio_vsock
                    .as_ref()
                    .map(crate::virtio_vsock::VirtioVsock::snapshot),
                net: self
                    .virtio_net
                    .as_ref()
                    .map(crate::virtio_net::VirtioNet::snapshot),
                gpu: self
                    .virtio_gpu
                    .as_ref()
                    .map(crate::virtio_gpu::VirtioGpu::snapshot),
                input_ptr: self
                    .virtio_input_ptr
                    .as_ref()
                    .map(crate::virtio_input::VirtioInput::snapshot),
                input_kbd: self
                    .virtio_input_kbd
                    .as_ref()
                    .map(crate::virtio_input::VirtioInput::snapshot),
                blk: self
                    .virtio_blk
                    .as_ref()
                    .map(crate::virtio_blk::VirtioBlk::snapshot),
                console: self
                    .virtio_console
                    .as_ref()
                    .map(crate::virtio_console::VirtioConsole::snapshot),
                rng: self
                    .virtio_rng
                    .as_ref()
                    .map(crate::virtio_rng::VirtioRng::snapshot),
            },
            nested_state: None,
            idle: self.dev.idle,
        };
        let irqchips = if let Some(gic) = self.gic.as_ref() {
            vec![capture_gic_v3(gic, &self.vcpu)?]
        } else {
            Vec::new()
        };
        Ok((self.cpu_state()?, irqchips, devices))
    }

    fn cpu_state(&self) -> Result<CpuState> {
        let mut reg_list = RegList::new(1).context("allocating initial KVM reg list")?;
        if let Err(e) = self.vcpu.get_reg_list(&mut reg_list) {
            if e.errno() != libc::E2BIG {
                return Err(e).context("KVM_GET_REG_LIST sizing");
            }
            let count = reg_list.as_fam_struct_ref().n as usize;
            reg_list = RegList::new(count).context("allocating full KVM reg list")?;
            self.vcpu
                .get_reg_list(&mut reg_list)
                .context("KVM_GET_REG_LIST")?;
        }

        let mut ids: Vec<u64> = reg_list.as_slice().to_vec();
        ids.sort_unstable();

        let mut regs = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(len) = reg_byte_len(id) else {
                continue;
            };
            let mut buf = vec![0u8; len];
            match self.vcpu.get_one_reg(id, &mut buf) {
                Ok(_) => regs.push((id, buf)),
                Err(e) if matches!(e.errno(), libc::ENOENT | libc::EINVAL) => continue,
                Err(e) => return Err(e).with_context(|| format!("reading {}", reg_name(id))),
            }
        }
        Ok(CpuState {
            regs,
            irq_pending: self.irq_pending,
        })
    }

    /// Restores a machine from a chain of keyframes (full keyframe first).
    pub fn restore(
        config: &Config,
        chain: &[Keyframe],
        pages: &(dyn Pages + Sync),
        trace: &[(u64, Vec<u8>)],
        dirty_log: DirtyLog,
    ) -> Result<Machine> {
        let last = chain.last().context("restoring from no keyframes")?;
        let refs: Vec<&Keyframe> = chain.iter().collect();
        let ram_pages = crate::ram_pages_for_mem_bytes(config.mem_bytes)?;
        let restored = validate_keyframe_chain(&refs, ram_pages)?;
        let mut m = Self::create(config, dirty_log)?;
        debug_assert_eq!(m.dev.ram.len() / PAGE_SIZE, ram_pages);

        for (page, _) in &restored {
            m.dev.ram.mark_page(*page as usize);
        }
        read_pages(m.dev.ram.as_mut_slice(), &restored, pages)?;
        m.origin = crate::Origin::Restored(restored.into_iter().map(|(i, h)| (i, *h)).collect());
        m.cache_restored_origin_pages();
        if m.dirty_log == DirtyLog::On {
            let _ = m.drain_dirty_log()?;
        }

        m.apply_state(&last.cpu, &last.irqchips, &last.devices)?;
        m.resume_records(trace, last.devices.step)?;
        Ok(m)
    }

    pub(crate) fn resume_records(&mut self, trace: &[(u64, Vec<u8>)], step: u64) -> Result<()> {
        self.dev.io = None;
        self.dev.switches = None;
        let Some(shared) = self.dev.shared else {
            return Ok(());
        };
        crate::pv::check_interface(self.dev.guest_interface(shared)?)?;
        let through = trace.partition_point(|(s, _)| *s <= step);
        let encoder = rewind_trace::io_records::Encoder::resume(&trace[..through])
            .context("reading the read and write records up to the keyframe")?;
        self.dev.io = Some(encoder);
        let buffered_switches =
            self.dev.guest_trace_flags(shared)? & crate::pv::TRACE_FLAG_BUFFER_SWITCH != 0;
        let encoder = if buffered_switches {
            rewind_trace::switches::Encoder::resume_through(trace, step)
        } else {
            rewind_trace::switches::Encoder::resume(trace, step)
        }
        .context("reading the context switches up to the keyframe")?;
        self.dev.switches = Some(encoder);
        Ok(())
    }

    pub(crate) fn validate_state(
        &self,
        cpu: &CpuState,
        irqchips: &[Vec<u8>],
        devices: &DeviceState,
    ) -> Result<()> {
        if cpu.regs.is_empty() {
            bail!("ARM64 KVM keyframe holds no CPU registers");
        }
        if let Some(gic) = self.gic.as_ref()
            && let Some(blob) = irqchips.first()
            && !blob.is_empty()
        {
            validate_gic_v3(gic, blob)?;
        }
        if devices.nested_state.is_some() {
            bail!("cannot restore x86 nested KVM state onto an ARM64 KVM machine");
        }
        devices.virtio.validate()?;
        if let Some(saved) = devices.virtio.fs.as_ref() {
            if let Some(cov) = self.dev.cov_region {
                saved.validate_against_region(
                    cov.addr,
                    u64::from(cov.size),
                    crate::arm64::layout::HOST_PAGE_SIZE as u64,
                )?;
            } else {
                bail!("snapshot contains virtio-fs state but live VM has no coverage region");
            }
        }
        Ok(())
    }

    pub(crate) fn apply_state(
        &mut self,
        cpu: &CpuState,
        irqchips: &[Vec<u8>],
        devices: &DeviceState,
    ) -> Result<()> {
        self.apply_state_with_shared(cpu, irqchips, devices, None)
    }

    /// Invalidates all guest Stage-1 TLB entries cached under this VMID by
    /// running the read-only monitor-private `TLBI` trampoline with MMU off and
    /// DAIF masked before restoring vCPU registers.
    fn flush_guest_tlb(&mut self) -> Result<()> {
        use crate::arm64::layout::{TLBI_EXIT_IPA, TLBI_TRAMPOLINE_IPA};
        use crate::kvm_arm64::cpu::{
            PSTATE_EL1H_DAIF_MASKED, REG_PC, REG_PSTATE, REG_X0, SCTLR_EL1_RESET, SYS_MDSCR_EL1,
            SYS_SCTLR_EL1, set_u64,
        };

        self.complete_pending_exit()?;
        let had_debug = self.debugging.is_some()
            || self.passing_breakpoint
            || self.watching_step.is_some()
            || !self.int3s.replaced.is_empty();
        if had_debug {
            self.vcpu
                .set_guest_debug(&kvm_bindings::kvm_guest_debug::default())
                .context("temporarily clearing ARM64 guest debug before TLB flush")?;
        }
        if self.gic.is_none() {
            self.vm
                .set_irq_line(self.rewind_irq_line(), false)
                .context("deasserting ARM64 virtual IRQ line before TLB flush")?;
        }
        set_u64(&self.vcpu, SYS_MDSCR_EL1, 0)?;
        set_u64(&self.vcpu, SYS_SCTLR_EL1, SCTLR_EL1_RESET)?;
        set_u64(&self.vcpu, REG_PSTATE, PSTATE_EL1H_DAIF_MASKED)?;
        set_u64(&self.vcpu, REG_PC, TLBI_TRAMPOLINE_IPA)?;
        set_u64(&self.vcpu, REG_X0, TLBI_EXIT_IPA)?;

        let flush_res = loop {
            match self.vcpu.run() {
                Ok(VcpuExit::Intr) => continue,
                Err(e) if e.errno() == libc::EINTR => continue,
                Ok(VcpuExit::MmioWrite(addr, _)) if addr == TLBI_EXIT_IPA => {
                    self.pending_exit = true;
                    break self.complete_pending_exit();
                }
                other => {
                    break Err(anyhow::anyhow!(
                        "unexpected ARM64 KVM exit during guest TLB flush: {other:?}"
                    ));
                }
            }
        };
        if had_debug {
            let _ = self.apply_guest_debug();
        }
        flush_res
    }

    pub(crate) fn apply_state_with_shared(
        &mut self,
        cpu: &CpuState,
        irqchips: &[Vec<u8>],
        devices: &DeviceState,
        validated_shared: Option<crate::checkpoint::ValidatedSharedPage>,
    ) -> Result<()> {
        self.validate_state(cpu, irqchips, devices)?;
        // Flush stale Stage-1 TLB entries cached under this VMID before
        // loading restored registers, since `KVM_SET_ONE_REG` does not issue
        // `TLBI VMALLE1IS`.
        self.flush_guest_tlb()?;
        for (id, bytes) in &cpu.regs {
            if is_host_timer_reg(*id) {
                continue;
            }
            match self.vcpu.set_one_reg(*id, bytes) {
                Ok(_) => {}
                Err(e)
                    if is_readonly_or_fw_reg(*id)
                        && matches!(e.errno(), libc::EINVAL | libc::EPERM | libc::ENOENT) => {}
                Err(e) => return Err(e).with_context(|| format!("restoring {}", reg_name(*id))),
            }
        }
        let restored_gic = if let Some(gic) = self.gic.as_ref()
            && let Some(blob) = irqchips.first()
            && !blob.is_empty()
        {
            restore_gic_v3(gic, blob)?;
            true
        } else {
            false
        };
        self.irq_pending = cpu.irq_pending;
        if !restored_gic {
            self.vm
                .set_irq_line(self.rewind_irq_line(), self.irq_pending)
                .context("restoring ARM64 virtual IRQ line")?;
        }
        self.pending_exit = false;

        let d = devices;
        self.dev.clock = Clock {
            now: d.now,
            deadline: d.deadline,
            quantum: self.config.quantum,
        };
        self.dev.shared = d.shared;
        self.dev.net_rx_ring = None;
        self.dev.net_rx_slots = 0;
        if let Some(shared) = self.dev.shared {
            if let Some(vs) = validated_shared {
                self.dev.net_rx_ring = vs.net_rx_ring;
                self.dev.net_rx_slots = vs.net_rx_slots;
            } else {
                crate::pv::check_interface(self.dev.guest_interface(shared)?)?;
                if self.config.net.is_some() {
                    let mut ring_b = [0u8; 8];
                    let mut slots_b = [0u8; 4];
                    self.dev
                        .ram_read(shared + crate::pv::SHARED_NET_RX_RING, &mut ring_b)?;
                    self.dev
                        .ram_read(shared + crate::pv::SHARED_NET_RX_SLOTS, &mut slots_b)?;
                    let ring = u64::from_le_bytes(ring_b);
                    let slots = u32::from_le_bytes(slots_b);
                    if ring != 0 && (1..=crate::pv::NET_RX_SLOTS_MAX).contains(&slots) {
                        self.dev.net_rx_ring = Some(ring);
                        self.dev.net_rx_slots = slots;
                    }
                }
            }
        }
        self.dev.epoch = d.epoch;
        self.dev.step = d.step;
        self.dev.stop = None;
        self.dev.idle = d.idle;
        self.dev.net_rx_pending = false;
        self.dev.tx_queue.clear();
        self.dev.tx_pending = None;
        self.dev.monitor_dirty_pages.clear();
        self.dev.record_buffer.clear();
        self.dev.event_buffer.clear();
        self.dev.event_pending = false;
        self.dev.inspect = false;
        self.dev.input_sent = false;
        self.dev.timer_armed_at = None;
        self.passing_breakpoint = false;
        self.watching_step = None;
        self.work_base = d.branches;
        let prev_dax = self
            .virtio_fs
            .as_ref()
            .map(|vfs| vfs.dax_mappings().clone())
            .unwrap_or_default();
        let next_dax = if self.virtio_fs.is_some() {
            d.virtio
                .fs
                .as_ref()
                .map(|vfs| vfs.dax_mappings().clone())
                .unwrap_or_default()
        } else {
            std::collections::BTreeMap::new()
        };
        if prev_dax != next_dax
            && let Some(cov) = self.dev.cov_region
        {
            crate::kvm_arm64::machine::apply_kvm_dax_mappings(
                &self.vm,
                &mut self.dax_slots,
                self.dirty_log,
                &mut self.dev.monitor_dirty_pages,
                &mut self.checkpoints.since,
                cov,
                self.dev.ram.host_addr(),
                self.dev.ram.len(),
                &prev_dax,
                &next_dax,
            )?;
        }
        if let Some(vfs) = self.virtio_fs.as_mut() {
            if let Some(saved) = d.virtio.fs.as_ref() {
                *vfs = saved.clone();
            } else {
                vfs.reset();
            }
        }
        if let Some(vsock) = self.virtio_vsock.as_mut() {
            if let Some(snap) = d.virtio.vsock.as_ref() {
                vsock.restore(snap);
            } else {
                vsock.reset();
            }
        }
        if let Some(vnet) = self.virtio_net.as_mut() {
            if let Some(snap) = d.virtio.net.as_ref() {
                vnet.restore(snap);
            } else {
                vnet.reset();
            }
        }
        if let Some(gpu) = self.virtio_gpu.as_mut() {
            if let Some(snap) = d.virtio.gpu.as_ref() {
                gpu.restore(snap);
            } else {
                gpu.reset();
            }
        }
        if let Some(ptr) = self.virtio_input_ptr.as_mut() {
            if let Some(snap) = d.virtio.input_ptr.as_ref() {
                ptr.restore(snap);
            } else {
                ptr.reset();
            }
        }
        if let Some(kbd) = self.virtio_input_kbd.as_mut() {
            if let Some(snap) = d.virtio.input_kbd.as_ref() {
                kbd.restore(snap);
            } else {
                kbd.reset();
            }
        }
        let had_blk = if let Some(snap) = d.virtio.blk.as_ref() {
            if self.virtio_console.is_none() {
                bail!("cannot restore virtio-blk snapshot onto a machine without VirtIO v2");
            }
            if self.virtio_blk.is_none() && self.dev.disk.is_none() && !self.config.disk_attached {
                bail!("cannot restore virtio-blk snapshot onto a diskless VM");
            }
            let blk = self.virtio_blk.get_or_insert_with(|| {
                crate::virtio_blk::VirtioBlk::new(
                    snap.capacity_sectors
                        .saturating_mul(crate::disk::SECTOR_SIZE as u64),
                )
            });
            blk.restore(snap);
            self.dev.virtio_blk_enabled = true;
            false
        } else {
            self.dev.virtio_blk_enabled = false;
            self.virtio_blk.take().is_some()
        };
        if let Some(con) = self.virtio_console.as_mut() {
            if let Some(snap) = d.virtio.console.as_ref() {
                con.restore(snap);
            } else {
                con.reset();
            }
            self.dev.virtio_console_pending = con.irq_pending();
        } else {
            self.dev.virtio_console_pending = false;
        }
        if let Some(rng) = self.virtio_rng.as_mut() {
            if let Some(snap) = d.virtio.rng.as_ref() {
                rng.restore(snap);
            } else {
                rng.reset();
            }
        }
        if self.gic.is_some() {
            let sync_spi = |intid: u32, level: bool| -> Result<()> {
                let spi = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT) | intid;
                self.vm
                    .set_irq_line(spi, level)
                    .with_context(|| format!("syncing ARM64 VirtIO SPI {intid}"))
            };
            if let Some(vfs) = self.virtio_fs.as_ref()
                && (!restored_gic || d.virtio.fs.is_none())
            {
                sync_spi(VIRTIO_FS_SPI_INTID, vfs.irq_pending())?;
            }
            if let Some(vsock) = self.virtio_vsock.as_ref()
                && (!restored_gic || d.virtio.vsock.is_none())
            {
                sync_spi(VIRTIO_VSOCK_SPI_INTID, vsock.irq_pending())?;
            }
            if let Some(vnet) = self.virtio_net.as_ref()
                && (!restored_gic || d.virtio.net.is_none())
            {
                sync_spi(VIRTIO_NET_SPI_INTID, vnet.irq_pending())?;
            }
            if let Some(gpu) = self.virtio_gpu.as_ref()
                && (!restored_gic || d.virtio.gpu.is_none())
            {
                sync_spi(VIRTIO_GPU_SPI_INTID, gpu.irq_pending())?;
            }
            if let Some(ptr) = self.virtio_input_ptr.as_ref()
                && (!restored_gic || d.virtio.input_ptr.is_none())
            {
                sync_spi(VIRTIO_INPUT_PTR_SPI_INTID, ptr.irq_pending())?;
            }
            if let Some(kbd) = self.virtio_input_kbd.as_ref()
                && (!restored_gic || d.virtio.input_kbd.is_none())
            {
                sync_spi(VIRTIO_INPUT_KBD_SPI_INTID, kbd.irq_pending())?;
            }
            if let Some(blk) = self.virtio_blk.as_ref()
                && (!restored_gic || d.virtio.blk.is_none())
            {
                sync_spi(VIRTIO_BLK_SPI_INTID, blk.irq_pending())?;
            } else if had_blk && !restored_gic {
                sync_spi(VIRTIO_BLK_SPI_INTID, false)?;
            }
            if let Some(con) = self.virtio_console.as_ref()
                && (!restored_gic || d.virtio.console.is_none())
            {
                sync_spi(VIRTIO_CONSOLE_SPI_INTID, con.irq_pending())?;
            }
            if let Some(rng) = self.virtio_rng.as_ref()
                && (!restored_gic || d.virtio.rng.is_none())
            {
                sync_spi(VIRTIO_RNG_SPI_INTID, rng.irq_pending())?;
            }
        }
        Ok(())
    }
}
