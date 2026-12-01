//! Keyframes on Linux ARM64 KVM: capturing and restoring complete vCPU state
//! via `KVM_GET_REG_LIST` / `KVM_GET_ONE_REG` / `KVM_SET_ONE_REG`, device
//! state, and content-addressed guest memory.

use anyhow::{Context, Result, bail};
use kvm_bindings::{
    KVM_REG_ARM_COPROC_MASK, KVM_REG_ARM_DEMUX, KVM_REG_ARM_FW, KVM_REG_ARM_FW_FEAT_BMAP,
    KVM_REG_SIZE_MASK, KVM_REG_SIZE_SHIFT, RegList,
};
use kvm_ioctls::VcpuExit;
use serde::{Deserialize, Serialize};

use crate::arm64::layout::{PAGE_SIZE, RAM_BASE};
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
    #[serde(default)]
    pub(crate) virtio_fs: Option<crate::virtio_fs::VirtioFs>,
    #[serde(default)]
    pub(crate) virtio_vsock: Option<crate::virtio_vsock::VirtioVsockSnapshot>,
    #[serde(default)]
    pub(crate) virtio_net: Option<crate::virtio_net::VirtioNetSnapshot>,
    #[serde(default)]
    pub(crate) virtio_gpu: Option<crate::virtio_gpu::VirtioGpuSnapshot>,
    #[serde(default)]
    pub(crate) virtio_input_ptr: Option<crate::virtio_input::VirtioInputSnapshot>,
    #[serde(default)]
    pub(crate) virtio_input_kbd: Option<crate::virtio_input::VirtioInputSnapshot>,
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
        self.complete_pending_exit()?;

        let dirty = self.dirty_pages()?;
        // Retain drained dirty pages until the coordinator commits the prepared
        // keyframe so a store or sibling failure never drops delta pages (#1199).
        self.dev.monitor_dirty_pages = dirty.iter().copied().collect();
        let mut indices: Vec<usize> = match parent {
            None => self.dev.ram.written_pages(),
            Some(_) => dirty,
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
        self.complete_pending_exit()?;

        let dirty = self.dirty_pages()?;
        // Retain drained dirty pages until the coordinator commits the prepared
        // keyframe so a store or sibling failure never drops delta pages (#1199).
        self.dev.monitor_dirty_pages = dirty.iter().copied().collect();
        let mut indices: Vec<usize> = match parent {
            None => self.dev.ram.written_pages(),
            Some(_) => dirty,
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
        self.dev.monitor_dirty_pages.clear();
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
            virtio_fs: self.virtio_fs.clone(),
            virtio_vsock: self
                .virtio_vsock
                .as_ref()
                .map(crate::virtio_vsock::VirtioVsock::snapshot),
            virtio_net: self
                .virtio_net
                .as_ref()
                .map(crate::virtio_net::VirtioNet::snapshot),
            virtio_gpu: self
                .virtio_gpu
                .as_ref()
                .map(crate::virtio_gpu::VirtioGpu::snapshot),
            virtio_input_ptr: self
                .virtio_input_ptr
                .as_ref()
                .map(crate::virtio_input::VirtioInput::snapshot),
            virtio_input_kbd: self
                .virtio_input_kbd
                .as_ref()
                .map(crate::virtio_input::VirtioInput::snapshot),
        };
        Ok((self.cpu_state()?, Vec::new(), devices))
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
        let encoder = rewind_trace::switches::Encoder::resume(trace, step)
            .context("reading the context switches up to the keyframe")?;
        self.dev.switches = Some(encoder);
        Ok(())
    }

    pub(crate) fn validate_state(
        &self,
        cpu: &CpuState,
        _irqchips: &[Vec<u8>],
        _devices: &DeviceState,
    ) -> Result<()> {
        if cpu.regs.is_empty() {
            bail!("ARM64 KVM keyframe holds no CPU registers");
        }
        Ok(())
    }

    pub(crate) fn apply_state(
        &mut self,
        cpu: &CpuState,
        _irqchips: &[Vec<u8>],
        devices: &DeviceState,
    ) -> Result<()> {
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
        self.irq_pending = cpu.irq_pending;
        self.vm
            .set_irq_line(self.rewind_irq_line(), self.irq_pending)
            .context("restoring ARM64 virtual IRQ line")?;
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
        self.dev.epoch = d.epoch;
        self.dev.step = d.step;
        self.dev.stop = None;
        self.dev.idle = false;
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
        if let Some(vfs) = d.virtio_fs.clone() {
            self.virtio_fs = Some(vfs);
        }
        if let Some(snap) = d.virtio_vsock.as_ref() {
            let mut vsock = self.virtio_vsock.take().unwrap_or_default();
            vsock.restore(snap);
            self.virtio_vsock = Some(vsock);
        }
        if let Some(snap) = d.virtio_net.as_ref() {
            let mut vnet = self.virtio_net.take().unwrap_or_default();
            vnet.restore(snap);
            self.virtio_net = Some(vnet);
        }
        if let Some(snap) = d.virtio_gpu.as_ref() {
            let mut gpu = self.virtio_gpu.take().unwrap_or_default();
            gpu.restore(snap);
            self.virtio_gpu = Some(gpu);
        }
        if let Some(snap) = d.virtio_input_ptr.as_ref() {
            let mut ptr = self
                .virtio_input_ptr
                .take()
                .unwrap_or_else(|| crate::virtio_input::VirtioInput::new(crate::virtio_input::VirtioInputKind::Pointer));
            ptr.restore(snap);
            self.virtio_input_ptr = Some(ptr);
        }
        if let Some(snap) = d.virtio_input_kbd.as_ref() {
            let mut kbd = self
                .virtio_input_kbd
                .take()
                .unwrap_or_else(|| crate::virtio_input::VirtioInput::new(crate::virtio_input::VirtioInputKind::Keyboard));
            kbd.restore(snap);
            self.virtio_input_kbd = Some(kbd);
        }
        Ok(())
    }
}
