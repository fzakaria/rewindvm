//! Keyframes on Apple Silicon Hypervisor.framework: capturing and restoring
//! full ARM64 vCPU state, device state, and content-addressed guest memory.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::hvf::layout::{HOST_PAGE_SIZE, PAGE_SIZE};
use crate::hvf::state::{
    SAVED_EL2_SYS_REGS, SAVED_GIC_ICC_REGS, SAVED_GIC_ICH_REGS, SAVED_GIC_ICV_REGS, SAVED_SYS_REGS,
};
use crate::hvf::sys;
use crate::pv::Clock;
use crate::{Config, DirtyLog, Machine};

/// Where keyframe pages go: a content-addressed page store.
pub trait Pages {
    fn put_all(&mut self, pages: &[&[u8]]) -> Result<Vec<[u8; 32]>>;
    fn get(&self, hash: &[u8; 32], out: &mut [u8]) -> Result<()>;
    /// Optional path to a `rewind-store` directory backing these pages.
    /// Out-of-process cluster workers open it directly in parallel instead of
    /// streaming raw page bytes over pipes.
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

    /// Out-of-band x86_64 KVM nested state (unused on Apple Silicon HVF; kept
    /// for cross-platform envelope codec parity).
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

/// Complete architectural ARM64 vCPU state captured from HVF.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CpuState {
    /// `X0..=X30` (31), `PC` (31), `FPCR` (32), `FPSR` (33), `CPSR` (34).
    pub(crate) regs: Vec<u64>,
    /// `Q0..=Q31` (32 × 16-byte SIMD/FP registers).
    pub(crate) simd: Vec<[u8; 16]>,
    /// Architectural EL0/EL1 (and EL2 when nested KVM is enabled) system registers.
    pub(crate) sys_regs: Vec<(u16, u64)>,
    /// Whether the monitor's virtual IRQ line is currently asserted.
    pub(crate) irq_pending: bool,
    /// GICv3 ICC CPU interface registers (populated when GICv3 is enabled).
    #[serde(default)]
    pub(crate) gic_icc_regs: Vec<(u16, u64)>,
    /// GICv3 ICH virtualization control registers (populated when EL2 + GICv3 is enabled).
    #[serde(default)]
    pub(crate) gic_ich_regs: Vec<(u16, u64)>,
    /// GICv3 ICV virtual CPU interface registers (populated when EL2 + GICv3 is enabled).
    #[serde(default)]
    pub(crate) gic_icv_regs: Vec<(u16, u64)>,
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
    /// Out-of-band x86_64 nested KVM state (unused on Apple Silicon HVF; kept
    /// for cross-platform envelope codec parity).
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
/// [`Machine`] on its pinned vCPU thread/process, ready to be committed into a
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

impl PreparedKeyframe {
    pub(crate) fn virtio_state(&self) -> &crate::virtio_mmio::VirtioDevicesSnapshot {
        &self.devices.virtio
    }

    pub(crate) fn set_virtio_state(&mut self, virtio: crate::virtio_mmio::VirtioDevicesSnapshot) {
        self.devices.virtio = virtio;
    }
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
        // so a store or sibling failure never loses delta dirty pages (#1199).
        let mut indices: Vec<usize> = match parent {
            None => self.dev.ram.written_pages(),
            Some(_) => self.dev.keyframe_dirty_pages.to_vec(),
        };
        if let Some(shared) = self.dev.shared
            && let Some(off) = shared.checked_sub(crate::hvf::layout::RAM_BASE)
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

    /// Captures the ARM64 VM at its current step.
    pub fn keyframe(&mut self, pages: &mut dyn Pages, parent: Option<u64>) -> Result<Keyframe> {
        self.check_not_poisoned()?;
        self.complete_pending_exit()?;

        let _ = self.dirty_pages()?;
        let mut indices: Vec<usize> = match parent {
            None => self.dev.ram.written_pages(),
            Some(_) => self.dev.keyframe_dirty_pages.to_vec(),
        };
        if let Some(shared) = self.dev.shared
            && let Some(off) = shared.checked_sub(crate::hvf::layout::RAM_BASE)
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

    /// Captures a full standalone keyframe without draining or clearing the
    /// dirty tracker (for zero-perturbation live inspection).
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

    /// On HVF, synchronous exits (`HVC`, `MMIO`) complete immediately during the
    /// exit handler (there is no deferred instruction completion like KVM's I/O
    /// port completion), so this is a no-op.
    pub fn complete_pending_exit(&mut self) -> Result<()> {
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
        let irqchips = if self.vm.gic_enabled() {
            vec![self.vm.capture_gic_state()?]
        } else {
            Vec::new()
        };
        Ok((self.cpu_state()?, irqchips, devices))
    }

    fn cpu_state(&self) -> Result<CpuState> {
        let mut regs = Vec::with_capacity(35);
        for reg in sys::HV_REG_X0..=sys::HV_REG_CPSR {
            regs.push(self.vcpu.get_reg(reg)?);
        }
        let mut simd = Vec::with_capacity(32);
        for q in 0..32 {
            simd.push(self.vcpu.get_simd(q)?);
        }
        let mut sys_regs = Vec::with_capacity(
            SAVED_SYS_REGS.len() + if self.vm.el2_enabled() { SAVED_EL2_SYS_REGS.len() } else { 0 },
        );
        for &(id, _) in SAVED_SYS_REGS {
            if let Ok(val) = self.vcpu.get_sys_reg(id) {
                sys_regs.push((id, val));
            }
        }
        let mut gic_icc_regs = Vec::new();
        let mut gic_ich_regs = Vec::new();
        let mut gic_icv_regs = Vec::new();
        if self.vm.el2_enabled() {
            for &(id, _) in SAVED_EL2_SYS_REGS {
                if let Ok(val) = self.vcpu.get_sys_reg(id) {
                    sys_regs.push((id, val));
                }
            }
            for &(id, _) in SAVED_GIC_ICH_REGS {
                if let Ok(val) = self.vcpu.get_ich_reg(id) {
                    gic_ich_regs.push((id, val));
                }
            }
            for &(id, _) in SAVED_GIC_ICV_REGS {
                if let Ok(val) = self.vcpu.get_icv_reg(id) {
                    gic_icv_regs.push((id, val));
                }
            }
        }
        if self.vm.gic_enabled() {
            for &(id, _) in SAVED_GIC_ICC_REGS {
                if let Ok(val) = self.vcpu.get_icc_reg(id) {
                    gic_icc_regs.push((id, val));
                }
            }
        }
        Ok(CpuState {
            regs,
            simd,
            sys_regs,
            irq_pending: self.irq_pending,
            gic_icc_regs,
            gic_ich_regs,
            gic_icv_regs,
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
        crate::hvf::cpu::configure_feature_id_regs(&m.vcpu, config.nested_kvm, m.vm.gic_enabled())?;

        for (page, _) in &restored {
            m.dev.ram.mark_page(*page as usize);
        }
        read_pages(m.dev.ram.as_mut_slice(), &restored, pages)?;
        m.origin = crate::Origin::Restored(restored.into_iter().map(|(i, h)| (i, *h)).collect());
        m.cache_restored_origin_pages();
        if m.dirty_log == DirtyLog::On {
            m.dirty.arm_all(&m.vm)?;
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
        _irqchips: &[Vec<u8>],
        devices: &DeviceState,
    ) -> Result<()> {
        if cpu.regs.len() != 35 {
            bail!(
                "ARM64 keyframe holds {} core registers; expected 35",
                cpu.regs.len()
            );
        }
        if cpu.simd.len() != 32 {
            bail!(
                "ARM64 keyframe holds {} SIMD registers; expected 32",
                cpu.simd.len()
            );
        }
        if devices.nested_state.is_some() {
            bail!("cannot restore x86 nested KVM state onto an Apple Silicon HVF machine");
        }
        // Validate VirtIO snapshot payloads before mutating any live state.
        devices.virtio.validate()?;
        if let Some(saved) = devices.virtio.fs.as_ref() {
            if let Some(cov) = self.dev.cov_region {
                saved.validate_against_region(
                    cov.addr,
                    u64::from(cov.size),
                    HOST_PAGE_SIZE as u64,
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

    /// Invalidates all guest Stage-1 (and EL2/Stage-2 when `el2_enabled`) TLB
    /// entries for this VMID by running the read-only monitor-private `TLBI`
    /// trampoline with MMU disabled and DAIF masked before restoring registers.
    fn flush_guest_tlb(&mut self) -> Result<()> {
        use crate::hvf::cpu::{
            CPSR_EL1H_DAIF_MASKED, CPSR_EL2H_DAIF_MASKED, HCR_EL2_RW, SCTLR_EL1_RESET,
            SCTLR_EL2_RESET,
        };
        use crate::hvf::layout::{TLBI_EXIT_IPA, TLBI_TRAMPOLINE_EL2_OFFSET, TLBI_TRAMPOLINE_IPA};

        if !self.vm.gic_enabled() {
            self.vcpu.set_pending_irq(false)?;
        }
        self.vcpu.set_vtimer_mask(true)?;
        self.vcpu.set_sys_reg(sys::HV_SYS_REG_MDSCR_EL1, 0)?;
        self.vcpu
            .set_sys_reg(sys::HV_SYS_REG_SCTLR_EL1, SCTLR_EL1_RESET)?;
        if self.vm.el2_enabled() {
            self.vcpu
                .set_sys_reg(sys::HV_SYS_REG_SCTLR_EL2, SCTLR_EL2_RESET)?;
            self.vcpu.set_sys_reg(sys::HV_SYS_REG_HCR_EL2, HCR_EL2_RW)?;
            self.vcpu.set_sys_reg(sys::HV_SYS_REG_CPTR_EL2, 0)?;
            self.vcpu
                .set_reg(sys::HV_REG_CPSR, CPSR_EL2H_DAIF_MASKED)?;
            self.vcpu.set_reg(
                sys::HV_REG_PC,
                TLBI_TRAMPOLINE_IPA + TLBI_TRAMPOLINE_EL2_OFFSET,
            )?;
        } else {
            self.vcpu
                .set_reg(sys::HV_REG_CPSR, CPSR_EL1H_DAIF_MASKED)?;
            self.vcpu.set_reg(sys::HV_REG_PC, TLBI_TRAMPOLINE_IPA)?;
        }
        self.vcpu.set_reg(sys::HV_REG_X0, TLBI_EXIT_IPA)?;

        loop {
            let exit = self.vcpu.run()?;
            match exit.reason {
                sys::HV_EXIT_REASON_CANCELED | sys::HV_EXIT_REASON_VTIMER_ACTIVATED => {
                    self.vcpu.set_vtimer_mask(true)?;
                }
                sys::HV_EXIT_REASON_EXCEPTION
                    if exit.exception.physical_address == TLBI_EXIT_IPA =>
                {
                    return Ok(());
                }
                other => {
                    bail!(
                        "unexpected HVF exit during guest TLB flush: reason={other}, \
                         syndrome={:#x}, ipa={:#x}",
                        exit.exception.syndrome,
                        exit.exception.physical_address
                    );
                }
            }
        }
    }

    pub(crate) fn apply_state_with_shared(
        &mut self,
        cpu: &CpuState,
        irqchips: &[Vec<u8>],
        devices: &DeviceState,
        validated_shared: Option<crate::checkpoint::ValidatedSharedPage>,
    ) -> Result<()> {
        if cpu.regs.len() != 35 {
            bail!(
                "ARM64 keyframe holds {} core registers; expected 35",
                cpu.regs.len()
            );
        }
        if cpu.simd.len() != 32 {
            bail!(
                "ARM64 keyframe holds {} SIMD registers; expected 32",
                cpu.simd.len()
            );
        }
        if devices.nested_state.is_some() {
            bail!("cannot restore x86 nested KVM state onto an Apple Silicon HVF machine");
        }
        // Validate VirtIO snapshot payloads before mutating any live state.
        devices.virtio.validate()?;
        if let Some(saved) = devices.virtio.fs.as_ref() {
            if let Some(cov) = self.dev.cov_region {
                saved.validate_against_region(
                    cov.addr,
                    u64::from(cov.size),
                    HOST_PAGE_SIZE as u64,
                )?;
            } else {
                bail!("snapshot contains virtio-fs state but live VM has no coverage region");
            }
        }
        // Flush stale Stage-1 (and EL2/Stage-2) TLB entries cached under this
        // VMID before loading restored registers so in-place rewinds cannot hit
        // mappings from the abandoned timeline.
        self.flush_guest_tlb()?;
        if self.vm.gic_enabled()
            && let Some(blob) = irqchips.first()
            && !blob.is_empty()
        {
            self.vm.restore_gic_state(blob)?;
        }
        for (i, &val) in cpu.regs.iter().enumerate() {
            self.vcpu.set_reg(i as u32, val)?;
        }
        for (q, &bytes) in cpu.simd.iter().enumerate() {
            self.vcpu.set_simd(q as u32, bytes)?;
        }
        for &(id, val) in &cpu.sys_regs {
            self.vcpu
                .set_sys_reg(id, val)
                .with_context(|| format!("restoring {}", crate::hvf::state::sys_reg_name(id)))?;
        }
        if self.vm.gic_enabled() {
            for &(id, val) in &cpu.gic_icc_regs {
                let _ = self.vcpu.set_icc_reg(id, val);
            }
        }
        if self.vm.el2_enabled() {
            for &(id, val) in &cpu.gic_ich_regs {
                let _ = self.vcpu.set_ich_reg(id, val);
            }
            for &(id, val) in &cpu.gic_icv_regs {
                let _ = self.vcpu.set_icv_reg(id, val);
            }
        }
        self.irq_pending = cpu.irq_pending;
        self.vcpu.set_vtimer_mask(true)?;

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
        let prev_dax = self
            .virtio_fs
            .as_ref()
            .map(|vfs| vfs.dax_mappings().clone())
            .unwrap_or_default();
        // Validate any restored VirtioFs state and apply stage-2 DAX mappings
        // BEFORE mutating live device state (stage-then-commit).
        if let Some(saved) = d.virtio.fs.as_ref() {
            if let Some(cov) = self.dev.cov_region {
                saved.validate_against_region(
                    cov.addr,
                    u64::from(cov.size),
                    HOST_PAGE_SIZE as u64,
                )?;
            } else {
                bail!("snapshot contains virtio-fs state but live VM has no coverage region");
            }
        }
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
            crate::hvf::machine::apply_hvf_dax_mappings(
                &self.vm,
                &mut self.dirty,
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
        if self.vm.gic_enabled() {
            if let Some(vfs) = self.virtio_fs.as_ref() {
                self.vm
                    .set_gic_spi(crate::hvf::layout::VIRTIO_FS_SPI_INTID, vfs.irq_pending())?;
            }
            if let Some(vsock) = self.virtio_vsock.as_ref() {
                self.vm.set_gic_spi(
                    crate::hvf::layout::VIRTIO_VSOCK_SPI_INTID,
                    vsock.irq_pending(),
                )?;
            }
            if let Some(vnet) = self.virtio_net.as_ref() {
                self.vm
                    .set_gic_spi(crate::hvf::layout::VIRTIO_NET_SPI_INTID, vnet.irq_pending())?;
            }
            if let Some(gpu) = self.virtio_gpu.as_ref() {
                self.vm
                    .set_gic_spi(crate::hvf::layout::VIRTIO_GPU_SPI_INTID, gpu.irq_pending())?;
            }
            if let Some(ptr) = self.virtio_input_ptr.as_ref() {
                self.vm.set_gic_spi(
                    crate::hvf::layout::VIRTIO_INPUT_PTR_SPI_INTID,
                    ptr.irq_pending(),
                )?;
            }
            if let Some(kbd) = self.virtio_input_kbd.as_ref() {
                self.vm.set_gic_spi(
                    crate::hvf::layout::VIRTIO_INPUT_KBD_SPI_INTID,
                    kbd.irq_pending(),
                )?;
            }
            if let Some(blk) = self.virtio_blk.as_ref() {
                self.vm.set_gic_spi(
                    crate::hvf::layout::VIRTIO_BLK_SPI_INTID,
                    blk.irq_pending(),
                )?;
            } else if had_blk {
                self.vm
                    .set_gic_spi(crate::hvf::layout::VIRTIO_BLK_SPI_INTID, false)?;
            }
            if let Some(con) = self.virtio_console.as_ref() {
                self.vm.set_gic_spi(
                    crate::hvf::layout::VIRTIO_CONSOLE_SPI_INTID,
                    con.irq_pending(),
                )?;
            }
            if let Some(rng) = self.virtio_rng.as_ref() {
                self.vm.set_gic_spi(
                    crate::hvf::layout::VIRTIO_RNG_SPI_INTID,
                    rng.irq_pending(),
                )?;
            }
        }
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
        Ok(())
    }
}
