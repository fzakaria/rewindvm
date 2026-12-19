//! Deterministic ARM64 virtual machine monitor on Linux KVM.

use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, bail};
use kvm_bindings::{
    KVM_ARM_IRQ_CPU_IRQ, KVM_ARM_IRQ_TYPE_CPU, KVM_ARM_IRQ_TYPE_SHIFT, KVM_ARM_IRQ_TYPE_SPI,
    KVM_ARM_IRQ_VCPU_SHIFT, KVM_DEV_ARM_VGIC_CTRL_INIT, KVM_DEV_ARM_VGIC_GRP_ADDR,
    KVM_DEV_ARM_VGIC_GRP_CTRL, KVM_MEM_LOG_DIRTY_PAGES, KVM_MEM_READONLY,
    KVM_VGIC_V3_ADDR_TYPE_DIST, KVM_VGIC_V3_ADDR_TYPE_REDIST, KVM_VM_TYPE_ARM_IPA_SIZE_MASK,
    kvm_create_device, kvm_device_attr, kvm_device_type_KVM_DEV_TYPE_ARM_VGIC_V3,
    kvm_userspace_memory_region, kvm_vcpu_init,
};
use kvm_ioctls::{Cap, DeviceFd, Kvm, VcpuExit, VcpuFd, VmFd};

use crate::arm64::boot::{self, BootSpec};
use crate::arm64::debug::{
    DebugStop, EC_BRK64, EC_HW_BP_LOWER, EC_SW_STEP_LOWER, EC_WATCHPOINT_LOWER, Stepping, TrapSet,
    match_watchpoints,
};
use crate::arm64::layout::*;
use crate::kvm_arm64::cpu;
use crate::memory::Mapping;
use crate::pv::{self, Clock, GuestExit};
use crate::{
    Config, CpuMode, Devices, DirtyLog, Input, Interrupter, Observer, Origin, Outcome, Stall, Stop,
    checkpoint, interrupt, watchdog,
};

const SLOT_RAM: u32 = 0;
const SLOT_PMEM: u32 = 1;
const SLOT_EXTRAS: u32 = 2;
const SLOT_RAM_TAIL: u32 = 3;
const SLOT_TLBI_TRAMPOLINE: u32 = 4;
const SLOT_DAX_BASE: u32 = 8;
/// The slot of the first store layer; layer `i` is in slot `SLOT_LAYERS + i`.
const SLOT_LAYERS: u32 = 256;

/// One active KVM memslot mapping a contiguous segment of the `virtio-fs` DAX
/// coverage window `[gpa, gpa + len)` to canonical backing offset `foffset`
/// inside the coverage region.
#[derive(Clone, Copy, Debug)]
pub(crate) struct KvmDaxSlot {
    pub slot: u32,
    pub gpa: u64,
    pub foffset: u64,
    pub len: u64,
}

fn kvm_host_page_size() -> usize {
    // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions or side effects.
    match unsafe { libc::sysconf(libc::_SC_PAGESIZE) } {
        n if n > 0 => n as usize,
        _ => PAGE_SIZE,
    }
}

/// Builds static RAM slots for `[RAM_BASE, RAM_BASE + ram_len)`, carving out
/// `dax_cov` when `virtio-fs` DAX manages the coverage window dynamically.
fn build_static_ram_slots(
    ram_len: u64,
    dax_cov: Option<crate::coverage::CoverageInfo>,
) -> Vec<(u32, u64, u64)> {
    let Some(cov) = dax_cov else {
        return vec![(SLOT_RAM, RAM_BASE, ram_len)];
    };
    let cov_start = cov.addr;
    let cov_end = cov.addr + u64::from(cov.size);
    let ram_end = RAM_BASE + ram_len;
    let mut out = Vec::new();
    if cov_start > RAM_BASE {
        out.push((SLOT_RAM, RAM_BASE, cov_start - RAM_BASE));
    }
    if cov_end < ram_end {
        out.push((SLOT_RAM_TAIL, cov_end, ram_end - cov_end));
    }
    out
}

fn read_slot_dirty_pages(
    vm: &VmFd,
    slot: u32,
    len: usize,
    canonical_base_guest_page: usize,
    max_guest_pages: usize,
) -> Result<Vec<usize>> {
    let host_page = kvm_host_page_size();
    let guest_per_host = (host_page / PAGE_SIZE).max(1);
    let host_pages = len.div_ceil(host_page);
    let dirty = vm
        .get_dirty_log(slot, len)
        .with_context(|| format!("reading ARM64 KVM dirty log for slot {slot}"))?;
    let mut pages = Vec::new();
    for (word_idx, &word) in dirty.iter().enumerate() {
        let mut bits = word;
        while bits != 0 {
            let h = word_idx * 64 + bits.trailing_zeros() as usize;
            if h < host_pages {
                let first = canonical_base_guest_page + h * guest_per_host;
                let last = (first + guest_per_host).min(max_guest_pages);
                pages.extend(first..last);
            }
            bits &= bits - 1;
        }
    }
    Ok(pages)
}

/// Validates and applies a complete set of `virtio-fs` DAX window mappings to
/// ARM64 KVM memslots, preserving dirty pages and rolling back on error.
#[allow(
    clippy::too_many_arguments,
    reason = "splits borrows of Machine fields while virtio_fs is mutably borrowed"
)]
pub(crate) fn apply_kvm_dax_mappings(
    vm: &VmFd,
    dax_slots: &mut Vec<KvmDaxSlot>,
    dirty_log: DirtyLog,
    monitor_dirty_pages: &mut std::collections::BTreeSet<usize>,
    checkpoints_since: &mut std::collections::BTreeSet<u32>,
    cov: crate::coverage::CoverageInfo,
    ram_host_addr: u64,
    ram_len: usize,
    prev_mappings: &std::collections::BTreeMap<u64, crate::virtio_fs::DaxMapping>,
    mappings: &std::collections::BTreeMap<u64, crate::virtio_fs::DaxMapping>,
) -> Result<()> {
    let cov_size = u64::from(cov.size);
    let align = (HOST_PAGE_SIZE as u64).max(kvm_host_page_size() as u64);
    let Some(cov_off) = cov.addr.checked_sub(RAM_BASE) else {
        bail!("coverage region {:#x} lies below RAM_BASE {RAM_BASE:#x}", cov.addr);
    };
    if !cov_off.is_multiple_of(align)
        || !cov_size.is_multiple_of(align)
        || cov_off
            .checked_add(cov_size)
            .is_none_or(|end| end > ram_len as u64)
    {
        bail!(
            "coverage region {:#x}+{cov_size:#x} is unaligned or exceeds RAM ({ram_len:#x})",
            cov.addr
        );
    }
    crate::virtio_fs::validate_dax_mappings(cov_size, mappings, align)?;
    crate::virtio_fs::validate_dax_mappings(cov_size, prev_mappings, align)?;

    let ram_flags = match dirty_log {
        DirtyLog::On => KVM_MEM_LOG_DIRTY_PAGES,
        DirtyLog::Off => 0,
    };

    if dirty_log == DirtyLog::On && !dax_slots.is_empty() {
        let max_guest_pages = ram_len / PAGE_SIZE;
        for ds in dax_slots.iter() {
            let base_page = ((cov_off + ds.foffset) as usize) / PAGE_SIZE;
            for p in read_slot_dirty_pages(vm, ds.slot, ds.len as usize, base_page, max_guest_pages)?
            {
                monitor_dirty_pages.insert(p);
                checkpoints_since.insert(p as u32);
            }
        }
    }

    let delete_slots = |slots: &[KvmDaxSlot]| {
        for ds in slots {
            // SAFETY: deleting a previously registered KVM memslot by setting memory_size = 0.
            let _ = unsafe {
                vm.set_user_memory_region(kvm_userspace_memory_region {
                    slot: ds.slot,
                    flags: 0,
                    guest_phys_addr: ds.gpa,
                    memory_size: 0,
                    userspace_addr: 0,
                })
            };
        }
    };

    let install_segs = |segs: &[crate::virtio_fs::DaxSegment]| -> Result<Vec<KvmDaxSlot>> {
        let mut installed = Vec::with_capacity(segs.len());
        for (i, seg) in segs.iter().enumerate() {
            let slot = SLOT_DAX_BASE + i as u32;
            let gpa = cov.addr + seg.moffset;
            let host_off = cov_off + seg.foffset;
            let userspace_addr = ram_host_addr
                .checked_add(host_off)
                .ok_or_else(|| anyhow::anyhow!("DAX host address overflow"))?;
            // SAFETY: `dev.ram` outlives `vm`, and `host_off + seg.len <= ram_len`
            // was verified above.
            if let Err(err) = unsafe {
                vm.set_user_memory_region(kvm_userspace_memory_region {
                    slot,
                    flags: ram_flags,
                    guest_phys_addr: gpa,
                    memory_size: seg.len,
                    userspace_addr,
                })
            } {
                delete_slots(&installed);
                return Err(err).context("installing ARM64 KVM virtio-fs DAX memslot");
            }
            installed.push(KvmDaxSlot {
                slot,
                gpa,
                foffset: seg.foffset,
                len: seg.len,
            });
        }
        Ok(installed)
    };

    delete_slots(dax_slots);
    let new_segs = crate::virtio_fs::dax_segments_for(cov_size, mappings);
    match install_segs(&new_segs) {
        Ok(installed) => {
            *dax_slots = installed;
            Ok(())
        }
        Err(err) => {
            let prev_segs = crate::virtio_fs::dax_segments_for(cov_size, prev_mappings);
            if let Ok(restored) = install_segs(&prev_segs) {
                *dax_slots = restored;
            } else {
                dax_slots.clear();
            }
            Err(err)
        }
    }
}

const PMEM_ALIGN: usize = 2 << 20;

/// Virtual IRQ line targeting vCPU 0's `HCR_EL2.VI` without requiring a GIC.
pub(crate) const ARM_CPU_IRQ: u32 =
    (KVM_ARM_IRQ_TYPE_CPU << KVM_ARM_IRQ_TYPE_SHIFT)
        | (0 << KVM_ARM_IRQ_VCPU_SHIFT)
        | KVM_ARM_IRQ_CPU_IRQ;

/// Whether a run on this ARM64 Linux host reserves the extras slot.
pub fn extras_for(cpu_model: crate::CpuModel) -> Result<crate::Extras> {
    let kvm = crate::kvm_arm64::kvm::open()?;
    let bits = cpu::address_bits(&kvm)?;
    if bits >= EXTRAS_ADDRESS_BITS {
        return Ok(crate::Extras::Reserved);
    }
    match cpu_model {
        crate::CpuModel::Host => Ok(crate::Extras::Absent),
        _ => bail!(
            "this ARM64 host reaches {bits} IPA bits, where the extras slot needs \
             {EXTRAS_ADDRESS_BITS}"
        ),
    }
}

pub struct Machine {
    // Field order matters: vCPU and VM must drop before host memory mappings.
    pub(crate) vcpu: VcpuFd,
    pub(crate) vm: VmFd,
    pub(crate) _kvm: Kvm,
    pub(crate) dev: Devices,
    pub(crate) _tlbi_trampoline: Mapping,
    pub(crate) pmem: Vec<Mapping>,
    pub(crate) extras: Option<Mapping>,
    pub(crate) config: Config,
    pub(crate) dirty_log: DirtyLog,
    pub(crate) irq_pending: bool,
    pub(crate) pending_exit: bool,
    pub profile: Option<std::collections::HashMap<(u16, u64), u64>>,
    pub pmu: Option<(crate::pmu::Counter, u64)>,
    pub(crate) work_base: u64,
    pub(crate) debugging: Option<crate::debug::Debugging>,
    pub(crate) passing_breakpoint: bool,
    pub(crate) watching_step: Option<(u64, TrapSet)>,
    pub(crate) int3s: crate::debug::Int3s,
    pub(crate) deadline: Option<crate::Deadline>,
    pub(crate) last_exit: std::time::Instant,
    pub(crate) origin: Origin,
    pub(crate) checkpoints: checkpoint::Checkpoints,
    pub(crate) interrupt: Arc<interrupt::Shared>,
    pub(crate) gic: Option<DeviceFd>,
    pub(crate) virtio_fs: Option<crate::virtio_fs::VirtioFs>,
    pub(crate) virtio_vsock: Option<crate::virtio_vsock::VirtioVsock>,
    pub(crate) virtio_net: Option<crate::virtio_net::VirtioNet>,
    pub(crate) virtio_gpu: Option<crate::virtio_gpu::VirtioGpu>,
    pub(crate) virtio_input_ptr: Option<crate::virtio_input::VirtioInput>,
    pub(crate) virtio_input_kbd: Option<crate::virtio_input::VirtioInput>,
    pub(crate) virtio_blk: Option<crate::virtio_blk::VirtioBlk>,
    pub(crate) virtio_console: Option<crate::virtio_console::VirtioConsole>,
    pub(crate) virtio_rng: Option<crate::virtio_rng::VirtioRng>,
    pub(crate) static_ram_slots: Vec<(u32, u64, u64)>,
    pub(crate) dax_slots: Vec<KvmDaxSlot>,
}

impl Drop for Machine {
    fn drop(&mut self) {
        self.interrupt.forget();
    }
}

impl std::fmt::Debug for Machine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Machine")
            .field("config", &self.config)
            .field("step", &self.dev.step)
            .finish_non_exhaustive()
    }
}

fn map_region(vm: &VmFd, slot: u32, gpa: u64, mapping: &Mapping, flags: u32) -> Result<()> {
    let region = kvm_userspace_memory_region {
        slot,
        flags,
        guest_phys_addr: gpa,
        memory_size: mapping.len() as u64,
        userspace_addr: mapping.host_addr(),
    };
    // SAFETY: `mapping` is owned by `Machine` and outlives `vm`.
    unsafe { vm.set_user_memory_region(region) }
        .with_context(|| format!("mapping KVM slot {slot} at {gpa:#x}"))
}

impl Machine {
    pub(crate) fn create(config: &Config, dirty_log: DirtyLog) -> Result<Machine> {
        if config.mem_bytes > MEM_MAX || config.mem_bytes < (64 << 20) {
            bail!("VM memory must be between 64 MiB and {} MiB", MEM_MAX >> 20);
        }
        if matches!(config.clock, crate::ClockSource::Branches(_)) {
            bail!(
                "branch-counter virtual time is not supported on ARM64 KVM; use `--clock exits`"
            );
        }
        if config.preemption == crate::Preemption::AtBranchCounts {
            bail!("branch-count preemption is not supported on ARM64 KVM");
        }

        // Pin to homogeneous cores (e.g. P-cores on Apple Silicon Linux) before
        // querying KVM_ARM_PREFERRED_TARGET so MIDR_EL1 is deterministic.
        cpu::pin_homogeneous_cores();

        let kvm = crate::kvm_arm64::kvm::open()?;
        let max_ipa = kvm.check_extension_int(Cap::ArmVmIPASize);
        let ipa_bits = if max_ipa > 0 {
            (max_ipa as u32).min(40)
        } else {
            40
        };
        let vm = if max_ipa > 0 {
            kvm.create_vm_with_type(u64::from(ipa_bits & KVM_VM_TYPE_ARM_IPA_SIZE_MASK))
                .with_context(|| format!("creating ARM64 KVM VM ({ipa_bits}-bit IPA)"))?
        } else {
            kvm.create_vm().context("creating ARM64 KVM VM")?
        };

        let ram_len = (ram_span(config.mem_bytes) as usize).next_multiple_of(HOST_PAGE_SIZE);
        let ram = Mapping::anonymous(ram_len)?;
        if dirty_log == DirtyLog::Off {
            let _advice = ram.prefer_huge_pages();
        }
        let ram_flags = match dirty_log {
            DirtyLog::On => KVM_MEM_LOG_DIRTY_PAGES,
            DirtyLog::Off => 0,
        };
        let top = crate::top_of_ram(
            RAM_BASE,
            ram.len() as u64,
            config.fb,
            config.coverage,
            config.virtio_devices,
        )?;
        let dax_cov = if config.virtio_devices {
            top.coverage.map(|(info, _)| info)
        } else {
            None
        };
        let static_ram_slots = build_static_ram_slots(ram.len() as u64, dax_cov);
        for &(slot, start, len) in &static_ram_slots {
            // SAFETY: `ram` outlives `vm`, and `[start - RAM_BASE, start - RAM_BASE + len)`
            // lies inside `ram`.
            unsafe {
                vm.set_user_memory_region(kvm_userspace_memory_region {
                    slot,
                    flags: ram_flags,
                    guest_phys_addr: start,
                    memory_size: len,
                    userspace_addr: ram.host_addr() + (start - RAM_BASE),
                })
                .with_context(|| format!("mapping KVM RAM slot {slot} at {start:#x}"))?;
            }
        }
        let mut dax_slots = Vec::new();
        if let Some(cov) = dax_cov {
            let empty = std::collections::BTreeMap::new();
            let mut scratch_dirty = std::collections::BTreeSet::new();
            let mut scratch_since = std::collections::BTreeSet::new();
            apply_kvm_dax_mappings(
                &vm,
                &mut dax_slots,
                dirty_log,
                &mut scratch_dirty,
                &mut scratch_since,
                cov,
                ram.host_addr(),
                ram.len(),
                &empty,
                &empty,
            )?;
        }

        let mut tlbi_trampoline = Mapping::anonymous(HOST_PAGE_SIZE.max(kvm_host_page_size()))?;
        for (i, word) in TLBI_TRAMPOLINE_WORDS.iter().enumerate() {
            tlbi_trampoline.write((i * 4) as u64, &word.to_le_bytes())?;
        }
        map_region(
            &vm,
            SLOT_TLBI_TRAMPOLINE,
            TLBI_TRAMPOLINE_IPA,
            &tlbi_trampoline,
            KVM_MEM_READONLY,
        )?;

        if config.image.is_none() && !config.layers.is_empty() {
            bail!("store layers need an image");
        }
        let pmem = config
            .image
            .iter()
            .chain(&config.layers)
            .map(|path| Mapping::file(path, PMEM_ALIGN))
            .collect::<Result<Vec<_>>>()?;
        let lens: Vec<u64> = pmem.iter().map(|m| m.len() as u64).collect();
        let starts = pmem_starts(ram.len() as u64, &lens);
        for (i, (image, &start)) in pmem.iter().zip(&starts).enumerate() {
            if start + image.len() as u64 > EXTRAS_START {
                bail!("the image and its layers do not fit below the extras slot");
            }
            let slot = if i == 0 {
                SLOT_PMEM
            } else {
                SLOT_LAYERS + i as u32 - 1
            };
            map_region(&vm, slot, start, image, KVM_MEM_READONLY)?;
        }

        let extras = match config.extras {
            crate::Extras::Absent => None,
            crate::Extras::Reserved => {
                if ipa_bits < EXTRAS_ADDRESS_BITS {
                    bail!(
                        "this run reserves the extras slot ({EXTRAS_ADDRESS_BITS} IPA bits), \
                         and this host reaches {ipa_bits}"
                    );
                }
                let slot = Mapping::anonymous(EXTRAS_LEN as usize)?;
                map_region(&vm, SLOT_EXTRAS, EXTRAS_START, &slot, KVM_MEM_READONLY)?;
                Some(slot)
            }
        };

        let mut vcpu = vm.create_vcpu(0).context("creating ARM64 KVM vCPU 0")?;
        let mut kvi = kvm_vcpu_init::default();
        vm.get_preferred_target(&mut kvi)
            .context("KVM_ARM_PREFERRED_TARGET")?;
        // Keep feature bits clean (no PMU_V3, no SVE) for determinism.
        kvi.features = [0; 7];
        vcpu.vcpu_init(&kvi).context("KVM_ARM_VCPU_INIT")?;

        let immediate_exit = &raw mut vcpu.get_kvm_run().immediate_exit;
        let interrupt = interrupt::Shared::new(immediate_exit);

        // Base ARM64 KVM always booted without a GICv3 (using direct CPU IRQ);
        // keep legacy (`virtio_devices = false`) manifests on that historical
        // topology even if `nested_kvm` was set.
        let gic = if config.virtio_devices {
            Some(create_gic_v3(&vm)?)
        } else {
            None
        };
        let virtio_fs = (config.virtio_devices && gic.is_some())
            .then_some(())
            .and(top.coverage)
            .map(|(info, _)| crate::virtio_fs::VirtioFs::new(info.addr, u64::from(info.size)));
        let virtio_vsock = (config.virtio_devices && gic.is_some())
            .then(crate::virtio_vsock::VirtioVsock::default);
        let virtio_net = (config.virtio_devices && gic.is_some())
            .then_some(())
            .and(config.net)
            .map(|n| crate::virtio_net::VirtioNet::new(n.mac));
        let virtio_gpu = (config.virtio_devices && gic.is_some())
            .then_some(())
            .and(top.fb)
            .map(|(info, _, _)| crate::virtio_gpu::VirtioGpu::new(info.width, info.height));
        let virtio_input_ptr = (config.virtio_devices && gic.is_some() && config.fb.is_some())
            .then(|| crate::virtio_input::VirtioInput::new(crate::virtio_input::VirtioInputKind::Pointer));
        let virtio_input_kbd = (config.virtio_devices && gic.is_some() && config.fb.is_some())
            .then(|| crate::virtio_input::VirtioInput::new(crate::virtio_input::VirtioInputKind::Keyboard));
        let disk = crate::disk::VirtualDisk::from_config(
            config.disk_mib,
            config.disk_image.as_deref(),
            config.disk_image_hash,
            config.disk_dir.as_deref(),
        )?
        .map(|d| Arc::new(std::sync::Mutex::new(d)));
        let virtio_v2 = config.virtio_devices && config.virtio_devices_v2 && gic.is_some();
        let has_disk_slot = disk.is_some() || config.disk_attached;
        let virtio_blk = if virtio_v2 && has_disk_slot {
            let cap = disk
                .as_ref()
                .and_then(|d| d.lock().ok().map(|g| g.capacity_bytes()))
                .unwrap_or(0);
            Some(crate::virtio_blk::VirtioBlk::new(cap))
        } else {
            None
        };
        let virtio_console = virtio_v2.then(crate::virtio_console::VirtioConsole::new);
        let virtio_rng = virtio_v2.then(|| crate::virtio_rng::VirtioRng::new(config.seed));
        let virtio_blk_enabled = virtio_blk.is_some();

        Ok(Machine {
            vcpu,
            vm,
            _kvm: kvm,
            dev: Devices {
                ram,
                clock: Clock::new(config.quantum),
                schedule: config.schedule.clone(),
                shared: None,
                epoch: config.epoch,
                step: 0,
                stop: None,
                inspect: false,
                idle: false,
                input: None,
                typed: std::collections::VecDeque::new(),
                input_sent: false,
                virtio_console_pending: false,
                timer_armed_at: None,
                io: None,
                switches: None,
                record_buffer: Vec::new(),
                event_pending: false,
                event_buffer: Vec::new(),
                net_config: config.net,
                fb_region: top.fb.map(|(info, _, _)| info),
                cov_region: top.coverage.map(|(info, _)| info),
                disk,
                net_rx_ring: None,
                net_rx_slots: 0,
                tx_queue: std::collections::VecDeque::new(),
                tx_pending: None,
                cluster_mode: false,
                net_rx_pending: false,
                dirty_log_enabled: dirty_log == DirtyLog::On,
                monitor_dirty_pages: std::collections::BTreeSet::new(),
                keyframe_dirty_pages: checkpoint::PageBitmap::default(),
                virtio_blk_enabled,
                clock_is_exits: config.clock == crate::ClockSource::Exits,
                fast_cluster_exits: config.fast_cluster_exits,
                poisoned: None,
            },
            _tlbi_trampoline: tlbi_trampoline,
            pmem,
            extras,
            config: config.clone(),
            dirty_log,
            irq_pending: false,
            pending_exit: false,
            profile: None,
            pmu: None,
            work_base: 0,
            debugging: None,
            passing_breakpoint: false,
            watching_step: None,
            int3s: crate::debug::Int3s::default(),
            deadline: None,
            last_exit: std::time::Instant::now(),
            origin: Origin::Boot,
            checkpoints: checkpoint::Checkpoints::default(),
            interrupt,
            gic,
            virtio_fs,
            virtio_vsock,
            virtio_net,
            virtio_gpu,
            virtio_input_ptr,
            virtio_input_kbd,
            virtio_blk,
            virtio_console,
            virtio_rng,
            static_ram_slots,
            dax_slots,
        })
    }

    pub(crate) fn gic_layout(&self) -> Option<(u64, u64, u64, u64)> {
        self.gic
            .as_ref()
            .map(|_| (GIC_DIST_BASE, GIC_DIST_SIZE, GIC_REDIST_BASE, 0x2_0000))
    }

    pub(crate) fn rewind_irq_line(&self) -> u32 {
        if self.gic.is_some() {
            (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT) | REWIND_GIC_SPI_INTID
        } else {
            ARM_CPU_IRQ
        }
    }

    /// Boots an ARM64 Linux kernel `Image` on Linux KVM at step 0.
    pub fn boot(config: &Config, dirty_log: DirtyLog) -> Result<Machine> {
        let mut m = Self::create(config, dirty_log)?;
        let addrs = m.write_boot_ram()?;
        m.checkpoints.boot_written = Some(m.dev.ram.clone_written_bitmap());
        cpu::setup_boot_vcpu(&m.vcpu, addrs.kernel_entry, addrs.dtb_gpa)?;
        if m.dirty_log == DirtyLog::On {
            let _ = m.drain_dirty_log()?;
        }
        Ok(m)
    }

    /// Guest physical `(start, len)` pairs for the input image and its store layers.
    fn pmem_regions(&self) -> Vec<(u64, u64)> {
        let lens: Vec<u64> = self.pmem.iter().map(|p| p.len() as u64).collect();
        pmem_starts(self.dev.ram.len() as u64, &lens)
            .into_iter()
            .zip(lens)
            .collect()
    }

    /// What boot loads for a machine of `config` with these memory slots,
    /// `kernel` its kernel's bytes. It takes the machine's fields rather
    /// than the machine, so boot can write into the machine's RAM.
    fn boot_spec<'a>(
        config: &'a Config,
        kernel: &'a [u8],
        pmem: &'a [(u64, u64)],
        extras: Option<&Mapping>,
        gic: Option<(u64, u64, u64, u64)>,
    ) -> BootSpec<'a> {
        BootSpec {
            kernel,
            initrd: &config.initrd,
            cmdline: &config.cmdline,
            seed: config.seed,
            pmem,
            extras_len: extras.map_or(0, |e| e.len() as u64),
            fb: config.fb,
            coverage: config.coverage,
            net: config.net.is_some(),
            disk: config.disk_mib.is_some() || config.disk_image.is_some() || config.disk_attached,
            virtio_devices: config.virtio_devices,
            virtio_devices_v2: config.virtio_devices_v2,
            gic,
            nested_kvm: config.nested_kvm,
        }
    }

    fn write_boot_ram(&mut self) -> Result<boot::BootAddresses> {
        let kernel = crate::memory::read_file_cached(&self.config.kernel)?;
        let pmem = self.pmem_regions();
        let spec = Self::boot_spec(
            &self.config,
            &kernel,
            &pmem,
            self.extras.as_ref(),
            self.gic_layout(),
        );
        boot::load_into(&mut self.dev.ram, &spec)
    }

    pub(crate) fn read_boot_page(&self, page: u32, out: &mut [u8; PAGE_SIZE]) -> Result<()> {
        let kernel = crate::memory::read_file_cached(&self.config.kernel)?;
        let pmem = self.pmem_regions();
        let spec = Self::boot_spec(
            &self.config,
            &kernel,
            &pmem,
            self.extras.as_ref(),
            self.gic_layout(),
        );
        let mut target = crate::memory::SinglePageTarget::new(self.dev.ram.len(), page, out);
        boot::load_into(&mut target, &spec)?;
        Ok(())
    }

    /// Reads and clears the KVM dirty log across static RAM and dynamic
    /// `virtio-fs` DAX memslots, expanding host pages into canonical 4 KiB
    /// backing guest page indices relative to `RAM_BASE`.
    pub(crate) fn drain_dirty_log(&mut self) -> Result<Vec<usize>> {
        let max_guest_pages = self.dev.ram.len() / PAGE_SIZE;
        let mut pages = Vec::new();
        for &(slot, start, len) in &self.static_ram_slots {
            let base_page = ((start - RAM_BASE) as usize) / PAGE_SIZE;
            pages.extend(read_slot_dirty_pages(
                &self.vm,
                slot,
                len as usize,
                base_page,
                max_guest_pages,
            )?);
        }
        if !self.dax_slots.is_empty()
            && let Some(cov) = self.dev.cov_region
            && let Some(cov_off) = cov.addr.checked_sub(RAM_BASE)
        {
            for ds in &self.dax_slots {
                let base_page = ((cov_off + ds.foffset) as usize) / PAGE_SIZE;
                pages.extend(read_slot_dirty_pages(
                    &self.vm,
                    ds.slot,
                    ds.len as usize,
                    base_page,
                    max_guest_pages,
                )?);
            }
        }
        Ok(pages)
    }

    pub fn step(&self) -> u64 {
        self.dev.step
    }

    pub fn timer_armed_at(&self) -> Option<u64> {
        self.dev.timer_armed_at
    }

    pub fn branches(&self) -> u64 {
        self.work_base
    }

    pub fn release_counters(&mut self) {}

    pub fn now(&self) -> u64 {
        self.dev.clock.now
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn ram_pages(&self) -> usize {
        self.dev.ram.len() / PAGE_SIZE
    }

    pub fn set_deadline(&mut self, deadline: Option<std::time::Instant>) {
        self.deadline = deadline.map(crate::Deadline::At);
    }

    pub fn set_late_deadline(&mut self, from: std::time::Instant, limit: crate::LateLimit) {
        self.deadline = Some(crate::Deadline::Late { from, limit });
    }

    pub fn finish_switches(&mut self, obs: &mut dyn Observer) {
        self.dev.finish_switches(obs);
    }

    pub fn interrupter(&self) -> Interrupter {
        Interrupter(self.interrupt.clone())
    }

    fn stall(&self) -> Result<Stall> {
        let pc = cpu::get_u64(&self.vcpu, cpu::REG_PC)?;
        let pstate = cpu::get_u64(&self.vcpu, cpu::REG_PSTATE)?;
        let mode = if (pstate & 0xf) == 0 {
            CpuMode::User
        } else {
            CpuMode::Kernel
        };
        Ok(Stall {
            rip: pc,
            mode,
            since_exit: self.last_exit.elapsed(),
        })
    }

    pub fn run(&mut self, until: Option<u64>, obs: &mut dyn Observer) -> Result<Outcome> {
        self.check_not_poisoned()?;
        self.run_bounded(until, None, false, obs)
    }

    pub fn set_cluster_mode(&mut self, enabled: bool) {
        self.dev.cluster_mode = enabled;
    }

    pub fn set_disk(&mut self, disk: Arc<std::sync::Mutex<crate::disk::VirtualDisk>>) {
        let cap = disk.lock().ok().map(|g| g.capacity_bytes()).unwrap_or(0);
        if let Some(blk) = self.virtio_blk.as_mut() {
            blk.set_capacity_bytes(cap);
        }
        self.dev.disk = Some(disk);
    }

    pub fn clear_disk(&mut self) {
        self.dev.disk = None;
        self.virtio_blk = None;
        self.dev.virtio_blk_enabled = false;
    }

    pub fn disk(&self) -> Option<Arc<std::sync::Mutex<crate::disk::VirtualDisk>>> {
        self.dev.disk.clone()
    }

    pub fn disk_stats(&self) -> Option<crate::disk::DiskStats> {
        self.dev
            .disk
            .as_ref()
            .and_then(|d| d.lock().ok().map(|g| g.stats()))
    }

    pub fn encoders(
        &self,
    ) -> (
        Option<rewind_trace::io_records::Encoder>,
        Option<rewind_trace::switches::Encoder>,
    ) {
        (self.dev.io.clone(), self.dev.switches.clone())
    }

    pub fn set_encoders(
        &mut self,
        io: Option<rewind_trace::io_records::Encoder>,
        switches: Option<rewind_trace::switches::Encoder>,
    ) {
        self.dev.io = io;
        self.dev.switches = switches;
    }

    pub fn run_cluster_slice(
        &mut self,
        horizon_ns: u64,
        max_steps: u64,
        allow_idle_skip: bool,
        obs: &mut dyn Observer,
    ) -> Result<Outcome> {
        self.check_not_poisoned()?;
        let until_step = self.dev.step.saturating_add(max_steps);
        self.run_bounded(Some(until_step), Some(horizon_ns), allow_idle_skip, obs)
    }

    pub fn take_tx_frames(&mut self) -> Vec<(u64, Vec<u8>)> {
        let mut out: Vec<(u64, Vec<u8>)> = self.dev.tx_queue.drain(..).collect();
        if let Some(vnet) = self.virtio_net.as_mut() {
            out.extend(vnet.take_tx_frames());
        }
        out
    }

    pub fn take_vsock_requests(&mut self) -> Vec<(u64, u64, Vec<u8>)> {
        self.virtio_vsock
            .as_mut()
            .map_or_else(Vec::new, crate::virtio_vsock::VirtioVsock::take_http_requests)
    }

    pub fn take_vsock_closed_conns(&mut self) -> Vec<u64> {
        self.virtio_vsock
            .as_mut()
            .map_or_else(Vec::new, crate::virtio_vsock::VirtioVsock::take_closed_conns)
    }

    pub fn deliver_vsock_response(&mut self, conn_id: u64, resp_bytes: Vec<u8>) -> Result<()> {
        let Some(vsock) = self.virtio_vsock.as_mut() else {
            return Ok(());
        };
        let outcome = vsock.push_http_response(conn_id, resp_bytes, RAM_BASE, &mut self.dev.ram)?;
        if self.dev.dirty_log_enabled {
            self.dev.monitor_dirty_pages.extend(outcome.dirty_pages);
        }
        if outcome.irq_level {
            let spi = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT) | VIRTIO_VSOCK_SPI_INTID;
            self.vm
                .set_irq_line(spi, true)
                .context("setting ARM64 virtio-vsock SPI")?;
        }
        if outcome.woke {
            self.dev.idle = false;
        }
        Ok(())
    }

    pub fn deliver_rx_frame(&mut self, frame: &[u8]) -> Result<bool> {
        if let Some(vnet) = self.virtio_net.as_mut() {
            let (delivered, outcome) = vnet.push_rx_frame(frame, RAM_BASE, &mut self.dev.ram)?;
            if self.dev.dirty_log_enabled {
                self.dev.monitor_dirty_pages.extend(outcome.dirty_pages);
            }
            if outcome.irq_level {
                let spi = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT) | VIRTIO_NET_SPI_INTID;
                self.vm
                    .set_irq_line(spi, true)
                    .context("setting ARM64 virtio-net SPI")?;
                self.dev.idle = false;
            }
            return Ok(delivered);
        }
        let (Some(shared), Some(ring)) = (self.dev.shared, self.dev.net_rx_ring) else {
            return Ok(false);
        };
        let slots = self.dev.net_rx_slots;
        if slots == 0 || frame.len() > pv::NET_FRAME_MAX {
            return Ok(false);
        }
        let mut prod_b = [0u8; 4];
        let mut cons_b = [0u8; 4];
        self.dev.ram_read(shared + pv::SHARED_NET_RX_PROD, &mut prod_b)?;
        self.dev.ram_read(shared + pv::SHARED_NET_RX_CONS, &mut cons_b)?;
        let prod = u32::from_le_bytes(prod_b);
        let cons = u32::from_le_bytes(cons_b);
        if prod.wrapping_sub(cons) >= slots {
            return Ok(false);
        }
        let slot_idx = u64::from(prod % slots);
        let slot_addr = ring + slot_idx * pv::NET_SLOT_SIZE as u64;
        self.dev
            .ram_write(slot_addr, &(frame.len() as u32).to_le_bytes())?;
        self.dev.ram_write(slot_addr + 4, frame)?;
        let next_prod = prod.wrapping_add(1);
        self.dev
            .ram_write(shared + pv::SHARED_NET_RX_PROD, &next_prod.to_le_bytes())?;

        if self.dirty_log == DirtyLog::On
            && let Some(off) = slot_addr.checked_sub(RAM_BASE)
        {
            let first_page = (off as usize) / PAGE_SIZE;
            let last_page = ((off as usize) + 4 + frame.len().saturating_sub(1)) / PAGE_SIZE;
            for p in first_page..=last_page {
                self.dev.monitor_dirty_pages.insert(p);
                self.checkpoints.since.insert(p as u32);
            }
        }

        self.dev.net_rx_pending = !self.inject(pv::PENDING_NET)?;
        self.dev.idle = false;
        Ok(true)
    }

    /// Immediately injects `data` into the guest's `/dev/rewind-console`
    /// buffer and wakes the node if it is idle.
    pub fn send_console_input(&mut self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if let Some(con) = self.virtio_console.as_mut() {
            let outcome = con.push_input(data, RAM_BASE, &mut self.dev.ram)?;
            if self.dirty_log == DirtyLog::On {
                for &page in &outcome.dirty_pages {
                    self.dev.monitor_dirty_pages.insert(page);
                    self.checkpoints.since.insert(page as u32);
                }
            }
            if outcome.irq_level {
                let spi = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT)
                    | VIRTIO_CONSOLE_SPI_INTID;
                self.vm
                    .set_irq_line(spi, true)
                    .context("setting ARM64 virtio-console SPI")?;
            }
            self.dev.virtio_console_pending = con.irq_pending();
            self.dev.idle = false;
            return Ok(());
        }
        if data.len() > pv::INPUT_MAX {
            bail!(
                "console input of {} bytes exceeds limit of {} bytes",
                data.len(),
                pv::INPUT_MAX
            );
        }
        let shared = self
            .dev
            .shared
            .context("the VM has not finished booting; cannot send console input")?;
        let mut len = [0u8; 4];
        self.dev
            .ram_read(shared + pv::SHARED_INPUT_LEN, &mut len)?;
        if u32::from_le_bytes(len) != 0 {
            bail!("previous console input has not been drained by the guest yet");
        }
        self.dev.ram_write(shared + pv::SHARED_INPUT, data)?;
        self.dev.ram_write(
            shared + pv::SHARED_INPUT_LEN,
            &(data.len() as u32).to_le_bytes(),
        )?;
        let _ = self.inject(pv::PENDING_INPUT)?;
        self.dev.idle = false;
        Ok(())
    }

    /// Injects deterministic Linux `evdev` HID events into `rewind_shared.hid_ring`
    /// and wakes the node if it is idle.
    pub fn send_hid_events(&mut self, events: &[crate::net::HidEvent]) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        if self.virtio_input_ptr.is_some() || self.virtio_input_kbd.is_some() {
            if let Some(ptr) = self.virtio_input_ptr.as_mut() {
                let ptr_evs = ptr.filter_batch(events);
                if !ptr_evs.is_empty() {
                    let outcome = ptr.push_events(&ptr_evs, RAM_BASE, &mut self.dev.ram)?;
                    if self.dev.dirty_log_enabled {
                        self.dev.monitor_dirty_pages.extend(outcome.dirty_pages);
                    }
                    if outcome.irq_level {
                        let spi = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT)
                            | VIRTIO_INPUT_PTR_SPI_INTID;
                        self.vm
                            .set_irq_line(spi, true)
                            .context("setting ARM64 virtio-input pointer SPI")?;
                    }
                }
            }
            if let Some(kbd) = self.virtio_input_kbd.as_mut() {
                let kbd_evs = kbd.filter_batch(events);
                if !kbd_evs.is_empty() {
                    let outcome = kbd.push_events(&kbd_evs, RAM_BASE, &mut self.dev.ram)?;
                    if self.dev.dirty_log_enabled {
                        self.dev.monitor_dirty_pages.extend(outcome.dirty_pages);
                    }
                    if outcome.irq_level {
                        let spi = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT)
                            | VIRTIO_INPUT_KBD_SPI_INTID;
                        self.vm
                            .set_irq_line(spi, true)
                            .context("setting ARM64 virtio-input keyboard SPI")?;
                    }
                }
            }
            self.dev.idle = false;
            return Ok(());
        }
        let shared = self.dev.push_hid_events(events)?;
        if self.dirty_log == DirtyLog::On
            && let Some(off) = shared.checked_sub(RAM_BASE)
        {
            let page = (off as usize) / PAGE_SIZE;
            self.dev.monitor_dirty_pages.insert(page);
            self.checkpoints.since.insert(page as u32);
        }
        let _ = self.inject(pv::PENDING_HID)?;
        self.dev.idle = false;
        Ok(())
    }

    pub fn read_framebuffer(&self) -> Result<Option<(crate::FramebufferInfo, Vec<u8>)>> {
        if let Some(gpu) = self.virtio_gpu.as_ref() {
            return Ok(Some(gpu.read_framebuffer()));
        }
        self.dev.read_framebuffer()
    }

    pub fn advance_idle_to(&mut self, target_local_ns: u64) -> Result<()> {
        if target_local_ns > self.dev.clock.now {
            self.dev.clock.now = target_local_ns;
        }
        if let Some(shared) = self.dev.shared {
            let now = self.dev.clock.now.to_le_bytes();
            self.dev.ram_write(shared + pv::SHARED_NOW, &now)?;
        }
        if self.dev.clock.due() {
            if self.inject(pv::PENDING_TIMER)? {
                self.dev.clock.deadline = None;
            }
            self.dev.idle = false;
        }
        Ok(())
    }

    pub fn is_idle(&self) -> bool {
        self.dev.idle
    }

    pub(crate) fn set_idle(&mut self, idle: bool, net_rx_pending: bool) {
        self.dev.idle = idle;
        self.dev.net_rx_pending = net_rx_pending;
    }

    pub(crate) fn net_rx_pending(&self) -> bool {
        self.dev.net_rx_pending
    }

    pub fn timer_deadline(&self) -> Option<u64> {
        self.dev.clock.deadline
    }

    pub fn stopped(&self) -> Option<Stop> {
        self.dev.stop
    }

    pub fn set_initial_now(&mut self, now: u64) -> Result<()> {
        self.dev.clock.now = now;
        if let Some(shared) = self.dev.shared {
            self.dev.ram_write(shared + pv::SHARED_NOW, &now.to_le_bytes())?;
        }
        Ok(())
    }

    fn run_bounded(
        &mut self,
        until: Option<u64>,
        until_ns: Option<u64>,
        allow_idle_skip: bool,
        obs: &mut dyn Observer,
    ) -> Result<Outcome> {
        cpu::pin_homogeneous_cores();
        self.interrupt.entered();
        let outcome = self.run_loop(until, until_ns, allow_idle_skip, obs);
        self.interrupt.left();
        outcome
    }

    fn run_loop(
        &mut self,
        until: Option<u64>,
        until_ns: Option<u64>,
        allow_idle_skip: bool,
        obs: &mut dyn Observer,
    ) -> Result<Outcome> {
        const MMIO_PORT: u16 = 0xffff;

        if let Some(stop) = self.dev.stop {
            return Ok(Outcome::Stopped(stop));
        }
        if until.is_some_and(|u| u <= self.dev.step) {
            return Ok(Outcome::Paused);
        }
        if self.dev.cluster_mode && self.dev.idle {
            return Ok(Outcome::Idle);
        }
        if until_ns.is_some_and(|h| self.dev.clock.now >= h) {
            return Ok(Outcome::Paused);
        }

        let watchdog = self.deadline.clone().map(watchdog::Watchdog::start);
        let expired = watchdog.as_ref().map(|w| w.expired());
        self.last_exit = std::time::Instant::now();

        loop {
            if expired
                .as_ref()
                .is_some_and(|e| e.load(Ordering::Relaxed))
            {
                let stop = Stop::TimedOut(self.stall()?);
                self.dev.stop = Some(stop);
                self.dev.end_trace(stop, obs)?;
                return Ok(Outcome::Stopped(stop));
            }
            if let Some(stop) = self.dev.stall_if_idle(obs)? {
                return Ok(Outcome::Stopped(stop));
            }
            if self.interrupt.take() {
                return Ok(Outcome::Interrupted);
            }

            let exit = match self.vcpu.run() {
                Ok(exit) => exit,
                Err(e) if e.errno() == libc::EINTR => continue,
                Err(e) => return Err(e).context("KVM_RUN"),
            };

            let counted = match exit {
                VcpuExit::Intr => None,
                VcpuExit::MmioWrite(addr, data) => {
                    self.pending_exit = true;
                    if (REWIND_MMIO_BASE..REWIND_MMIO_BASE + REWIND_MMIO_SIZE).contains(&addr) {
                        let offset = (addr - REWIND_MMIO_BASE) as u16;
                        let Some(port) = mmio_offset_to_port(offset) else {
                            bail!(
                                "unknown Rewind MMIO write +{offset:#x} at step {}",
                                self.dev.step
                            );
                        };
                        if port == pv::HVC_IRQ_ACK {
                            self.irq_pending = false;
                            self.vm
                                .set_irq_line(self.rewind_irq_line(), false)
                                .context("deasserting ARM64 virtual IRQ")?;
                            None
                        } else {
                            let val = read_le_u64(data);
                            self.dev.step += 1;
                            self.dev.drain_io(obs)?;
                            if port == pv::PORT_COM1 {
                                obs.serial(self.dev.step, val as u8);
                            } else {
                                self.dev.io_out_u64(port, val, obs)?;
                            }
                            Some(port)
                        }
                    } else if (VIRTIO_FS_MMIO_BASE..VIRTIO_FS_MMIO_BASE + VIRTIO_FS_MMIO_SIZE)
                        .contains(&addr)
                        && self.virtio_fs.is_some()
                    {
                        let offset = (addr - VIRTIO_FS_MMIO_BASE) as u16;
                        let val = read_le_u64(data);
                        let cov_region = self.dev.cov_region;
                        let ram_host_addr = self.dev.ram.host_addr();
                        let ram_len = self.dev.ram.len();
                        let dirty_log = self.dirty_log;
                        let vm = &self.vm;
                        let dax_slots = &mut self.dax_slots;
                        let monitor_dirty_pages = &mut self.dev.monitor_dirty_pages;
                        let checkpoints_since = &mut self.checkpoints.since;
                        let align = (HOST_PAGE_SIZE as u64).max(kvm_host_page_size() as u64);
                        let Some(vfs) = self.virtio_fs.as_mut() else {
                            unreachable!()
                        };
                        let outcome = vfs.write_with_dax(
                            offset,
                            val,
                            RAM_BASE,
                            &mut self.dev.ram,
                            align,
                            |prev_mappings, staged_mappings| {
                                let Some(cov) = cov_region else {
                                    bail!("virtio-fs DAX remap requested without coverage region");
                                };
                                apply_kvm_dax_mappings(
                                    vm,
                                    dax_slots,
                                    dirty_log,
                                    monitor_dirty_pages,
                                    checkpoints_since,
                                    cov,
                                    ram_host_addr,
                                    ram_len,
                                    prev_mappings,
                                    staged_mappings,
                                )
                            },
                        )?;
                        if self.dev.dirty_log_enabled {
                            self.dev.monitor_dirty_pages.extend(outcome.dirty_pages);
                        }
                        if let Some(level) = outcome.irq_level {
                            let spi = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT)
                                | VIRTIO_FS_SPI_INTID;
                            self.vm
                                .set_irq_line(spi, level)
                                .context("setting ARM64 virtio-fs SPI")?;
                        }
                        None
                    } else if (VIRTIO_VSOCK_MMIO_BASE
                        ..VIRTIO_VSOCK_MMIO_BASE + VIRTIO_VSOCK_MMIO_SIZE)
                        .contains(&addr)
                        && let Some(vsock) = self.virtio_vsock.as_mut()
                    {
                        let offset = (addr - VIRTIO_VSOCK_MMIO_BASE) as u16;
                        let val = read_le_u64(data);
                        let now_ns = self.dev.clock.now;
                        let outcome =
                            vsock.write(offset, val, now_ns, RAM_BASE, &mut self.dev.ram)?;
                        if self.dev.dirty_log_enabled {
                            self.dev.monitor_dirty_pages.extend(outcome.dirty_pages);
                        }
                        let spi = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT)
                            | VIRTIO_VSOCK_SPI_INTID;
                        self.vm
                            .set_irq_line(spi, outcome.irq_level)
                            .context("setting ARM64 virtio-vsock SPI")?;
                        None
                    } else if (VIRTIO_NET_MMIO_BASE..VIRTIO_NET_MMIO_BASE + VIRTIO_NET_MMIO_SIZE)
                        .contains(&addr)
                        && let Some(vnet) = self.virtio_net.as_mut()
                    {
                        let offset = (addr - VIRTIO_NET_MMIO_BASE) as u16;
                        let val = read_le_u64(data);
                        let now_ns = self.dev.clock.now;
                        let outcome = vnet.write(offset, val, now_ns, RAM_BASE, &mut self.dev.ram)?;
                        if self.dev.dirty_log_enabled {
                            self.dev.monitor_dirty_pages.extend(outcome.dirty_pages);
                        }
                        let spi = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT)
                            | VIRTIO_NET_SPI_INTID;
                        self.vm
                            .set_irq_line(spi, outcome.irq_level)
                            .context("setting ARM64 virtio-net SPI")?;
                        None
                    } else if (VIRTIO_GPU_MMIO_BASE..VIRTIO_GPU_MMIO_BASE + VIRTIO_GPU_MMIO_SIZE)
                        .contains(&addr)
                        && let Some(gpu) = self.virtio_gpu.as_mut()
                    {
                        let offset = (addr - VIRTIO_GPU_MMIO_BASE) as u16;
                        let val = read_le_u64(data);
                        let outcome = gpu.write(offset, val, RAM_BASE, &mut self.dev.ram)?;
                        if self.dev.dirty_log_enabled {
                            self.dev.monitor_dirty_pages.extend(outcome.dirty_pages);
                        }
                        let spi = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT)
                            | VIRTIO_GPU_SPI_INTID;
                        self.vm
                            .set_irq_line(spi, outcome.irq_level)
                            .context("setting ARM64 virtio-gpu SPI")?;
                        None
                    } else if (VIRTIO_INPUT_PTR_MMIO_BASE
                        ..VIRTIO_INPUT_PTR_MMIO_BASE + VIRTIO_INPUT_PTR_MMIO_SIZE)
                        .contains(&addr)
                        && let Some(ptr) = self.virtio_input_ptr.as_mut()
                    {
                        let offset = (addr - VIRTIO_INPUT_PTR_MMIO_BASE) as u16;
                        let val = read_le_u64(data);
                        let outcome = ptr.write(offset, val, RAM_BASE, &mut self.dev.ram)?;
                        if self.dev.dirty_log_enabled {
                            self.dev.monitor_dirty_pages.extend(outcome.dirty_pages);
                        }
                        let spi = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT)
                            | VIRTIO_INPUT_PTR_SPI_INTID;
                        self.vm
                            .set_irq_line(spi, outcome.irq_level)
                            .context("setting ARM64 virtio-input ptr SPI")?;
                        None
                    } else if (VIRTIO_INPUT_KBD_MMIO_BASE
                        ..VIRTIO_INPUT_KBD_MMIO_BASE + VIRTIO_INPUT_KBD_MMIO_SIZE)
                        .contains(&addr)
                        && let Some(kbd) = self.virtio_input_kbd.as_mut()
                    {
                        let offset = (addr - VIRTIO_INPUT_KBD_MMIO_BASE) as u16;
                        let val = read_le_u64(data);
                        let outcome = kbd.write(offset, val, RAM_BASE, &mut self.dev.ram)?;
                        if self.dev.dirty_log_enabled {
                            self.dev.monitor_dirty_pages.extend(outcome.dirty_pages);
                        }
                        let spi = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT)
                            | VIRTIO_INPUT_KBD_SPI_INTID;
                        self.vm
                            .set_irq_line(spi, outcome.irq_level)
                            .context("setting ARM64 virtio-input kbd SPI")?;
                        None
                    } else if (VIRTIO_BLK_MMIO_BASE..VIRTIO_BLK_MMIO_BASE + VIRTIO_BLK_MMIO_SIZE)
                        .contains(&addr)
                        && let Some(blk) = self.virtio_blk.as_mut()
                    {
                        let val = read_le_u64(data) as u32;
                        let outcome = blk.write_mmio(
                            (addr - VIRTIO_BLK_MMIO_BASE) as u16,
                            val,
                            self.dev.disk.as_ref(),
                            RAM_BASE,
                            &mut self.dev.ram,
                        )?;
                        if self.dev.dirty_log_enabled {
                            self.dev.monitor_dirty_pages.extend(outcome.dirty_pages);
                        }
                        let spi = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT)
                            | VIRTIO_BLK_SPI_INTID;
                        self.vm
                            .set_irq_line(spi, outcome.irq_level)
                            .context("setting ARM64 virtio-blk SPI")?;
                        if outcome.delay_ns > 0 {
                            self.dev.clock.now =
                                self.dev.clock.now.saturating_add(outcome.delay_ns);
                            self.dev.step += 1;
                            self.dev.drain_io(obs)?;
                            Some(pv::PORT_BLK_REQ)
                        } else {
                            None
                        }
                    } else if (VIRTIO_CONSOLE_MMIO_BASE
                        ..VIRTIO_CONSOLE_MMIO_BASE + VIRTIO_CONSOLE_MMIO_SIZE)
                        .contains(&addr)
                        && let Some(con) = self.virtio_console.as_mut()
                    {
                        let val = read_le_u64(data) as u32;
                        let outcome = con.write_mmio(
                            (addr - VIRTIO_CONSOLE_MMIO_BASE) as u16,
                            val,
                            RAM_BASE,
                            &mut self.dev.ram,
                        )?;
                        for chunk in &outcome.tx_chunks {
                            crate::virtio_console::emit_console_output(
                                self.dev.step,
                                self.dev.clock.now,
                                chunk,
                                obs,
                            );
                        }
                        if self.dev.dirty_log_enabled {
                            self.dev.monitor_dirty_pages.extend(outcome.dirty_pages);
                        }
                        let spi = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT)
                            | VIRTIO_CONSOLE_SPI_INTID;
                        self.vm
                            .set_irq_line(spi, outcome.irq_level)
                            .context("setting ARM64 virtio-console SPI")?;
                        self.dev.virtio_console_pending = con.irq_pending();
                        None
                    } else if (VIRTIO_RNG_MMIO_BASE..VIRTIO_RNG_MMIO_BASE + VIRTIO_RNG_MMIO_SIZE)
                        .contains(&addr)
                        && let Some(rng) = self.virtio_rng.as_mut()
                    {
                        let val = read_le_u64(data) as u32;
                        let outcome = rng.write_mmio(
                            (addr - VIRTIO_RNG_MMIO_BASE) as u16,
                            val,
                            RAM_BASE,
                            &mut self.dev.ram,
                        )?;
                        if self.dev.dirty_log_enabled {
                            self.dev.monitor_dirty_pages.extend(outcome.dirty_pages);
                        }
                        let spi = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT)
                            | VIRTIO_RNG_SPI_INTID;
                        self.vm
                            .set_irq_line(spi, outcome.irq_level)
                            .context("setting ARM64 virtio-rng SPI")?;
                        None
                    } else {
                        // Unmapped MMIO write: ignore.
                        self.dev.step += 1;
                        self.dev.drain_io(obs)?;
                        Some(MMIO_PORT)
                    }
                }
                VcpuExit::MmioRead(addr, data) => {
                    self.pending_exit = true;
                    if (REWIND_MMIO_BASE..REWIND_MMIO_BASE + REWIND_MMIO_SIZE).contains(&addr) {
                        let offset = (addr - REWIND_MMIO_BASE) as u16;
                        let Some(port) = mmio_offset_to_port(offset) else {
                            bail!(
                                "unknown Rewind MMIO read +{offset:#x} at step {}",
                                self.dev.step
                            );
                        };
                        self.dev.step += 1;
                        self.dev.drain_io(obs)?;
                        if port == pv::PORT_CLOCK {
                            let shared = self
                                .dev
                                .shared
                                .context("the VM read the clock before setup")?;
                            let now = self.dev.clock.now;
                            self.dev
                                .ram_write(shared + pv::SHARED_NOW, &now.to_le_bytes())?;
                            write_le_u64(data, now);
                        } else {
                            data.fill(0);
                        }
                        Some(port)
                    } else if (VIRTIO_FS_MMIO_BASE..VIRTIO_FS_MMIO_BASE + VIRTIO_FS_MMIO_SIZE)
                        .contains(&addr)
                        && let Some(vfs) = self.virtio_fs.as_ref()
                    {
                        let offset = (addr - VIRTIO_FS_MMIO_BASE) as u16;
                        let val = vfs.read(offset, data.len());
                        let bytes = val.to_le_bytes();
                        let n = data.len().min(bytes.len());
                        data[..n].copy_from_slice(&bytes[..n]);
                        None
                    } else if (VIRTIO_VSOCK_MMIO_BASE
                        ..VIRTIO_VSOCK_MMIO_BASE + VIRTIO_VSOCK_MMIO_SIZE)
                        .contains(&addr)
                        && let Some(vsock) = self.virtio_vsock.as_ref()
                    {
                        let offset = (addr - VIRTIO_VSOCK_MMIO_BASE) as u16;
                        let val = vsock.read(offset, data.len());
                        let bytes = val.to_le_bytes();
                        let n = data.len().min(bytes.len());
                        data[..n].copy_from_slice(&bytes[..n]);
                        None
                    } else if (VIRTIO_NET_MMIO_BASE..VIRTIO_NET_MMIO_BASE + VIRTIO_NET_MMIO_SIZE)
                        .contains(&addr)
                        && let Some(vnet) = self.virtio_net.as_ref()
                    {
                        let offset = (addr - VIRTIO_NET_MMIO_BASE) as u16;
                        let val = vnet.read(offset, data.len());
                        let bytes = val.to_le_bytes();
                        let n = data.len().min(bytes.len());
                        data[..n].copy_from_slice(&bytes[..n]);
                        None
                    } else if (VIRTIO_GPU_MMIO_BASE..VIRTIO_GPU_MMIO_BASE + VIRTIO_GPU_MMIO_SIZE)
                        .contains(&addr)
                        && let Some(gpu) = self.virtio_gpu.as_ref()
                    {
                        let offset = (addr - VIRTIO_GPU_MMIO_BASE) as u16;
                        let val = gpu.read(offset, data.len());
                        let bytes = val.to_le_bytes();
                        let n = data.len().min(bytes.len());
                        data[..n].copy_from_slice(&bytes[..n]);
                        None
                    } else if (VIRTIO_INPUT_PTR_MMIO_BASE
                        ..VIRTIO_INPUT_PTR_MMIO_BASE + VIRTIO_INPUT_PTR_MMIO_SIZE)
                        .contains(&addr)
                        && let Some(ptr) = self.virtio_input_ptr.as_ref()
                    {
                        let offset = (addr - VIRTIO_INPUT_PTR_MMIO_BASE) as u16;
                        let val = ptr.read(offset, data.len());
                        let bytes = val.to_le_bytes();
                        let n = data.len().min(bytes.len());
                        data[..n].copy_from_slice(&bytes[..n]);
                        None
                    } else if (VIRTIO_INPUT_KBD_MMIO_BASE
                        ..VIRTIO_INPUT_KBD_MMIO_BASE + VIRTIO_INPUT_KBD_MMIO_SIZE)
                        .contains(&addr)
                        && let Some(kbd) = self.virtio_input_kbd.as_ref()
                    {
                        let offset = (addr - VIRTIO_INPUT_KBD_MMIO_BASE) as u16;
                        let val = kbd.read(offset, data.len());
                        let bytes = val.to_le_bytes();
                        let n = data.len().min(bytes.len());
                        data[..n].copy_from_slice(&bytes[..n]);
                        None
                    } else if (VIRTIO_BLK_MMIO_BASE..VIRTIO_BLK_MMIO_BASE + VIRTIO_BLK_MMIO_SIZE)
                        .contains(&addr)
                        && let Some(blk) = self.virtio_blk.as_ref()
                    {
                        let val = blk.read_mmio((addr - VIRTIO_BLK_MMIO_BASE) as u16, data.len());
                        let bytes = val.to_le_bytes();
                        let n = data.len().min(bytes.len());
                        data[..n].copy_from_slice(&bytes[..n]);
                        None
                    } else if (VIRTIO_CONSOLE_MMIO_BASE
                        ..VIRTIO_CONSOLE_MMIO_BASE + VIRTIO_CONSOLE_MMIO_SIZE)
                        .contains(&addr)
                        && let Some(con) = self.virtio_console.as_ref()
                    {
                        let val =
                            con.read_mmio((addr - VIRTIO_CONSOLE_MMIO_BASE) as u16, data.len());
                        let bytes = val.to_le_bytes();
                        let n = data.len().min(bytes.len());
                        data[..n].copy_from_slice(&bytes[..n]);
                        None
                    } else if (VIRTIO_RNG_MMIO_BASE..VIRTIO_RNG_MMIO_BASE + VIRTIO_RNG_MMIO_SIZE)
                        .contains(&addr)
                        && let Some(rng) = self.virtio_rng.as_ref()
                    {
                        let val = rng.read_mmio((addr - VIRTIO_RNG_MMIO_BASE) as u16, data.len());
                        let bytes = val.to_le_bytes();
                        let n = data.len().min(bytes.len());
                        data[..n].copy_from_slice(&bytes[..n]);
                        None
                    } else {
                        data.fill(0);
                        self.dev.step += 1;
                        self.dev.drain_io(obs)?;
                        Some(MMIO_PORT)
                    }
                }
                VcpuExit::Debug(dbg) => {
                    let hsr = (u64::from(dbg.hsr_high) << 32) | u64::from(dbg.hsr);
                    let ec = (hsr >> 26) & 0x3f;
                    match ec {
                        EC_HW_BP_LOWER => {
                            let pc = cpu::get_u64(&self.vcpu, cpu::REG_PC)?;
                            return Ok(Outcome::Debug(DebugStop::Breakpoint(pc)));
                        }
                        EC_BRK64 => {
                            let pc = cpu::get_u64(&self.vcpu, cpu::REG_PC)?;
                            let ours = self.translate(pc)?.is_some_and(|(pa, _)| {
                                self.int3s.replaced.contains_key(&pa)
                                    && self.int3s.lifted != Some(pa)
                            });
                            if ours {
                                return Ok(Outcome::Debug(DebugStop::Breakpoint(pc)));
                            }
                            self.reinject_brk_el1(hsr)?;
                            None
                        }
                        EC_WATCHPOINT_LOWER => {
                            let far = dbg.far;
                            let traps = self.debugging.as_ref().map_or(&[][..], |d| &d.traps);
                            let (address, hit_set) = match_watchpoints(far, traps)
                                .unwrap_or_else(|| (far, TrapSet::default()));
                            // ARM64 watchpoints abort before the access commits; step the
                            // watched instruction once so the store lands and PC advances.
                            self.watching_step = Some((address, hit_set));
                            self.apply_guest_debug()?;
                            None
                        }
                        EC_SW_STEP_LOWER => {
                            if self.passing_breakpoint {
                                self.finish_pass_breakpoint()?;
                                if self
                                    .debugging
                                    .as_ref()
                                    .is_some_and(|d| d.stepping == Stepping::Yes)
                                {
                                    return Ok(Outcome::Debug(DebugStop::Step));
                                }
                                None
                            } else if let Some((address, traps)) = self.watching_step.take() {
                                self.apply_guest_debug()?;
                                return Ok(Outcome::Debug(DebugStop::Watchpoint { address, traps }));
                            } else if self
                                .debugging
                                .as_ref()
                                .is_some_and(|d| d.stepping == Stepping::Yes)
                            {
                                return Ok(Outcome::Debug(DebugStop::Step));
                            } else {
                                None
                            }
                        }
                        other => {
                            let pc = cpu::get_u64(&self.vcpu, cpu::REG_PC)?;
                            bail!(
                                "unexpected ARM64 KVM debug exit EC={other:#x} HSR={hsr:#x} \
                                 FAR={:#x} PC={pc:#x} at step {}",
                                dbg.far,
                                self.dev.step
                            );
                        }
                    }
                }
                VcpuExit::SystemEvent(kind, _flags) => {
                    // KVM_SYSTEM_EVENT_SHUTDOWN = 1, KVM_SYSTEM_EVENT_RESET = 2.
                    let guest_exit = if kind == 2 {
                        GuestExit::Restart
                    } else {
                        GuestExit::PowerOff
                    };
                    self.dev.stop = Some(Stop::Guest(guest_exit));
                    None
                }
                other => {
                    bail!("unexpected ARM64 KVM exit {other:?} at step {}", self.dev.step);
                }
            };

            if let Some(stop) = self.dev.stop {
                self.dev.end_trace(stop, obs)?;
                return Ok(Outcome::Stopped(stop));
            }
            if counted.is_some() && self.deadline.is_some() {
                self.last_exit = std::time::Instant::now();
            }
            let Some(port) = counted else {
                if self.interrupt.take() {
                    return Ok(Outcome::Interrupted);
                }
                continue;
            };
            if let Some(profile) = &mut self.profile {
                let pc = cpu::get_u64(&self.vcpu, cpu::REG_PC)?;
                *profile.entry((port, pc)).or_default() += 1;
            }
            self.after_step()?;
            self.dev.write_event(obs);
            if let Some(frame) = self.dev.tx_pending.take() {
                self.dev.tx_queue.push_back((self.dev.clock.now, frame));
            }

            if self.passing_breakpoint {
                self.complete_pending_exit()?;
                self.finish_pass_breakpoint()?;
                if self
                    .debugging
                    .as_ref()
                    .is_some_and(|d| d.stepping == Stepping::Yes)
                {
                    return Ok(Outcome::Debug(DebugStop::Step));
                }
            } else if let Some((address, traps)) = self.watching_step.take() {
                self.complete_pending_exit()?;
                self.apply_guest_debug()?;
                return Ok(Outcome::Debug(DebugStop::Watchpoint { address, traps }));
            } else if self
                .debugging
                .as_ref()
                .is_some_and(|d| d.stepping == Stepping::Yes)
            {
                self.complete_pending_exit()?;
                return Ok(Outcome::Debug(DebugStop::Step));
            }

            if self.dev.cluster_mode && self.dev.idle {
                if allow_idle_skip
                    && let (Some(deadline), Some(horizon)) = (self.dev.clock.deadline, until_ns)
                    && deadline < horizon
                {
                    self.advance_idle_to(deadline)?;
                    if until.is_some_and(|u| self.dev.step >= u) || obs.stop() {
                        return Ok(Outcome::Paused);
                    }
                    continue;
                }
                return Ok(Outcome::Idle);
            }

            if until.is_some_and(|u| self.dev.step >= u)
                || until_ns.is_some_and(|h| self.dev.clock.now >= h)
                || obs.stop()
            {
                return Ok(Outcome::Paused);
            }
        }
    }

    fn after_step(&mut self) -> Result<()> {
        self.dev.clock.tick();
        if let Some(shared) = self.dev.shared {
            let now = self.dev.clock.now.to_le_bytes();
            self.dev.ram_write(shared + pv::SHARED_NOW, &now)?;
        }
        let mut reasons = 0;
        if self.dev.clock.due() {
            reasons |= pv::PENDING_TIMER;
        }
        if self.dev.schedule.preempt_at(self.dev.step) {
            reasons |= pv::PENDING_PREEMPT;
        }
        if let (Some(ns), Some(shared)) =
            (self.dev.schedule.stall_at(self.dev.step), self.dev.shared)
        {
            self.dev
                .ram_write(shared + pv::SHARED_STALL_NS, &(ns as u32).to_le_bytes())?;
            reasons |= pv::PENDING_STALL;
        }
        if let Some(seed) = self.dev.schedule.reseed_at(self.dev.step) {
            let bytes = pv::Schedule::reseed_bytes(seed, self.dev.step);
            if let Some(rng) = self.virtio_rng.as_mut() {
                rng.reseed(&bytes);
            }
            if let Some(shared) = self.dev.shared {
                self.dev.ram_write(shared + pv::SHARED_RESEED, &bytes)?;
                reasons |= pv::PENDING_RESEED;
            }
        }
        if self.dev.inspect {
            reasons |= pv::PENDING_INSPECT;
        }
        if self.dev.input.is_some() && self.deliver_input()? {
            reasons |= pv::PENDING_INPUT;
        }
        if self.dev.net_rx_pending {
            reasons |= pv::PENDING_NET;
        }
        if reasons != 0 && self.inject(reasons)? {
            if reasons & pv::PENDING_TIMER != 0 {
                self.dev.clock.deadline = None;
            }
            if reasons & pv::PENDING_NET != 0 {
                self.dev.net_rx_pending = false;
            }
            self.dev.inspect = false;
            self.dev.input_sent = false;
        }
        Ok(())
    }

    /// Maps `image` into the extras slot.
    pub fn attach_extras(&mut self, image: &std::path::Path) -> Result<()> {
        let slot = self.extras.as_ref().context(
            "this run was recorded without the extras slot; record it again to use --with",
        )?;
        let file =
            std::fs::File::open(image).with_context(|| format!("opening {}", image.display()))?;
        let len = file.metadata()?.len() as usize;
        if len == 0 || len > slot.len() {
            bail!(
                "{} is {len} bytes; the extras slot holds 1 to {} bytes",
                image.display(),
                slot.len()
            );
        }
        // SAFETY: target range lies inside `slot`, owned by this machine.
        let mapped = unsafe {
            libc::mmap(
                slot.host_addr() as *mut libc::c_void,
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE | libc::MAP_FIXED,
                file.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            bail!(
                "mapping {}: {}",
                image.display(),
                std::io::Error::last_os_error()
            );
        }
        Ok(())
    }

    pub fn set_input(&mut self, input: Box<dyn Input>) {
        self.dev.input = Some(input);
    }

    fn deliver_input(&mut self) -> Result<bool> {
        if self.dev.step.is_multiple_of(crate::INPUT_POLL_STEPS)
            && let Some(input) = &mut self.dev.input
        {
            let bytes = input.wait(Some(std::time::Duration::ZERO));
            self.dev.typed.extend(bytes);
        }
        if let Some(con) = self.virtio_console.as_mut() {
            if self.dev.typed.is_empty() {
                return Ok(false);
            }
            let room = crate::virtio_console::MAX_RX_QUEUE_BYTES.saturating_sub(con.rx_buffered());
            if room == 0 {
                return Ok(false);
            }
            let n = self.dev.typed.len().min(room);
            let chunk: Vec<u8> = self.dev.typed.drain(..n).collect();
            let outcome = con.push_input(&chunk, RAM_BASE, &mut self.dev.ram)?;
            if self.dirty_log == DirtyLog::On {
                for &page in &outcome.dirty_pages {
                    self.dev.monitor_dirty_pages.insert(page);
                    self.checkpoints.since.insert(page as u32);
                }
            }
            if outcome.irq_level {
                let spi = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT)
                    | VIRTIO_CONSOLE_SPI_INTID;
                self.vm
                    .set_irq_line(spi, true)
                    .context("setting ARM64 virtio-console SPI")?;
            }
            self.dev.virtio_console_pending = con.irq_pending();
            return Ok(false);
        }
        if self.dev.input_sent {
            return Ok(true);
        }
        let Some(shared) = self.dev.shared else {
            return Ok(false);
        };
        if self.dev.typed.is_empty() {
            return Ok(false);
        }
        let mut len = [0u8; 4];
        self.dev.ram_read(shared + pv::SHARED_INPUT_LEN, &mut len)?;
        if u32::from_le_bytes(len) != 0 {
            return Ok(false);
        }
        let n = self.dev.typed.len().min(pv::INPUT_MAX);
        let chunk: Vec<u8> = self.dev.typed.drain(..n).collect();
        self.dev.ram_write(shared + pv::SHARED_INPUT, &chunk)?;
        self.dev
            .ram_write(shared + pv::SHARED_INPUT_LEN, &(n as u32).to_le_bytes())?;
        self.dev.input_sent = true;
        Ok(true)
    }

    pub fn request_inspection(&mut self, args: &[String]) -> Result<()> {
        let shared = self
            .dev
            .shared
            .context("the VM has not finished booting at this step")?;
        let request = crate::encode_request(args)?;
        self.dev.ram_write(
            shared + pv::SHARED_REQUEST_LEN,
            &(request.len() as u32).to_le_bytes(),
        )?;
        self.dev.ram_write(shared + pv::SHARED_REQUEST, &request)?;
        self.dev.inspect = !self.inject(pv::PENDING_INSPECT)?;
        Ok(())
    }

    fn inject(&mut self, reasons: u32) -> Result<bool> {
        let Some(shared) = self.dev.shared else {
            return Ok(false);
        };
        let at = shared + pv::SHARED_PENDING;
        let mut pending = [0u8; 4];
        self.dev.ram_read(at, &mut pending)?;
        let pending = u32::from_le_bytes(pending) | reasons;
        self.dev.ram_write(at, &pending.to_le_bytes())?;
        self.vm
            .set_irq_line(self.rewind_irq_line(), true)
            .context("asserting ARM64 virtual IRQ")?;
        self.irq_pending = true;
        self.dev.idle = false;
        Ok(true)
    }
}

fn create_gic_v3(vm: &VmFd) -> Result<DeviceFd> {
    let mut create = kvm_create_device {
        type_: kvm_device_type_KVM_DEV_TYPE_ARM_VGIC_V3,
        fd: 0,
        flags: 0,
    };
    let gic = vm
        .create_device(&mut create)
        .context("creating ARM64 KVM GICv3 device")?;
    let dist = GIC_DIST_BASE;
    gic.set_device_attr(&kvm_device_attr {
        group: KVM_DEV_ARM_VGIC_GRP_ADDR,
        attr: u64::from(KVM_VGIC_V3_ADDR_TYPE_DIST),
        addr: (&raw const dist) as u64,
        flags: 0,
    })
    .context("setting GICv3 distributor base")?;
    let redist = GIC_REDIST_BASE;
    gic.set_device_attr(&kvm_device_attr {
        group: KVM_DEV_ARM_VGIC_GRP_ADDR,
        attr: u64::from(KVM_VGIC_V3_ADDR_TYPE_REDIST),
        addr: (&raw const redist) as u64,
        flags: 0,
    })
    .context("setting GICv3 redistributor base")?;
    gic.set_device_attr(&kvm_device_attr {
        group: KVM_DEV_ARM_VGIC_GRP_CTRL,
        attr: u64::from(KVM_DEV_ARM_VGIC_CTRL_INIT),
        addr: 0,
        flags: 0,
    })
    .context("initializing GICv3 device")?;
    Ok(gic)
}

fn read_le_u64(data: &[u8]) -> u64 {
    let mut bytes = [0u8; 8];
    let n = data.len().min(8);
    bytes[..n].copy_from_slice(&data[..n]);
    u64::from_le_bytes(bytes)
}

fn write_le_u64(data: &mut [u8], value: u64) {
    let bytes = value.to_le_bytes();
    let n = data.len().min(8);
    data[..n].copy_from_slice(&bytes[..n]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> Config {
        Config {
            kernel: std::path::PathBuf::new(),
            initrd: Vec::new(),
            image: None,
            layers: Vec::new(),
            mem_bytes: 64 << 20,
            cmdline: String::new(),
            seed: [0; 32],
            epoch: 0,
            quantum: 1,
            schedule: pv::Schedule::default(),
            cpu: crate::CpuModel::Host,
            clock: crate::ClockSource::Exits,
            preemption: crate::Preemption::AtExits,
            extras: crate::Extras::Absent,
            net: None,
            fb: None,
            disk_mib: None,
            disk_image: None,
            disk_image_hash: None,
            disk_dir: None,
            disk_attached: false,
            nested_kvm: false,
            coverage: false,
            virtio_devices: false,
            virtio_devices_v2: false,
            fast_cluster_exits: false,
        }
    }

    #[test]
    fn arm64_kvm_executes_guest_mmio_and_state_roundtrip() {
        if crate::kvm_arm64::kvm::open().is_err() {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        }
        let mut m = Machine::create(&test_config(), DirtyLog::On).unwrap();
        // Tiny ARM64 program at RAM_BASE + 0x20000:
        //   movz x1, #0x4000, lsl #16      ; x1 = 0x4000_0000 (RAM_BASE)
        //   add  x1, x1, #1, lsl #12       ; x1 = 0x4000_1000 (page 1)
        //   movz x2, #0x1234
        //   str  x2, [x1]                  ; dirty page 1
        //   movz x3, #0x0900, lsl #16      ; x3 = REWIND_MMIO_BASE (0x0900_0000)
        //   movz x0, #'A'
        //   str  x0, [x3, #0x38]           ; MMIO_SERIAL (imm12 = 7)
        //   movz x0, #0
        //   str  x0, [x3, #0x20]           ; MMIO_EXIT (imm12 = 4, PowerOff)
        let code: [u32; 9] = [
            0xd2a8_0001,
            0x9140_0421,
            0xd282_4682,
            0xf900_0022,
            0xd2a1_2003,
            0xd280_0820,
            0xf900_1c60,
            0xd280_0000,
            0xf900_1060,
        ];
        let entry_off = 0x20000u64;
        for (i, insn) in code.iter().enumerate() {
            m.dev
                .ram
                .write(entry_off + (i * 4) as u64, &insn.to_le_bytes())
                .unwrap();
        }
        cpu::setup_boot_vcpu(&m.vcpu, RAM_BASE + entry_off, 0).unwrap();
        let _ = m.drain_dirty_log().unwrap();

        struct Capture(Vec<u8>);
        impl Observer for Capture {
            fn serial(&mut self, _step: u64, byte: u8) {
                self.0.push(byte);
            }
        }
        let mut obs = Capture(Vec::new());
        let outcome = m.run(None, &mut obs).unwrap();
        assert_eq!(
            outcome,
            Outcome::Stopped(Stop::Guest(GuestExit::PowerOff))
        );
        assert_eq!(obs.0, b"A");

        let mut written = [0u8; 8];
        m.dev.ram.read(0x1000, &mut written).unwrap();
        assert_eq!(u64::from_le_bytes(written), 0x1234);

        let dirty = m.dirty_pages().unwrap();
        assert!(dirty.contains(&1), "expected page 1 in dirty set: {dirty:?}");

        m.complete_pending_exit().unwrap();
        let (cpu_state, irqchips, devices) = m.state().unwrap();
        m.apply_state(&cpu_state, &irqchips, &devices).unwrap();
    }

    #[test]
    fn arm64_kvm_hardware_and_software_debugging() {
        use crate::debug::{Access, DebugStop, Stepping, Trap};

        if crate::kvm_arm64::kvm::open().is_err() {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        }
        let mut m = Machine::create(&test_config(), DirtyLog::On).unwrap();
        // ARM64 program at RAM_BASE + 0x20000:
        //  +0x00: movz x1, #0x4000, lsl #16   ; x1 = RAM_BASE
        //  +0x04: add  x1, x1, #2, lsl #12    ; x1 = RAM_BASE + 0x2000 (watched addr)
        //  +0x08: movz x2, #0x55              ; <-- HW breakpoint
        //  +0x0c: str  x2, [x1]               ; <-- HW write watchpoint (writes 0x55)
        //  +0x10: movz x3, #0x0900, lsl #16   ; <-- SW BRK #0 breakpoint
        //  +0x14: movz x0, #'K'
        //  +0x18: str  x0, [x3, #0x38]        ; MMIO_SERIAL
        //  +0x1c: movz x0, #0
        //  +0x20: str  x0, [x3, #0x20]        ; MMIO_EXIT (PowerOff)
        let code: [u32; 9] = [
            0xd2a8_0001,
            0x9140_0821,
            0xd280_0aa2,
            0xf900_0022,
            0xd2a1_2003,
            0xd280_0960,
            0xf900_1c60,
            0xd280_0000,
            0xf900_1060,
        ];
        let entry_off = 0x20000u64;
        let entry_pc = RAM_BASE + entry_off;
        for (i, insn) in code.iter().enumerate() {
            m.dev
                .ram
                .write(entry_off + (i * 4) as u64, &insn.to_le_bytes())
                .unwrap();
        }
        cpu::setup_boot_vcpu(&m.vcpu, entry_pc, 0).unwrap();
        let _ = m.drain_dirty_log().unwrap();

        struct Capture(Vec<u8>);
        impl Observer for Capture {
            fn serial(&mut self, _step: u64, byte: u8) {
                self.0.push(byte);
            }
        }
        let mut obs = Capture(Vec::new());

        // 1. Single-step two instructions.
        m.set_debug(Stepping::Yes, &[]).unwrap();
        assert_eq!(m.run(None, &mut obs).unwrap(), Outcome::Debug(DebugStop::Step));
        assert_eq!(m.arm64_registers().unwrap().pc, entry_pc + 4);
        assert_eq!(m.run(None, &mut obs).unwrap(), Outcome::Debug(DebugStop::Step));
        assert_eq!(m.arm64_registers().unwrap().pc, entry_pc + 8);
        assert_eq!(m.arm64_registers().unwrap().x[1], RAM_BASE + 0x2000);

        // 2. HW breakpoint, HW write watchpoint, and SW BRK #0 breakpoint.
        let watch_addr = RAM_BASE + 0x2000;
        let sw_bp_addr = entry_pc + 0x10;
        m.insert_int3(sw_bp_addr).unwrap();
        let mut read_back = [0u8; 4];
        assert_eq!(m.read_virtual(sw_bp_addr, &mut read_back).unwrap(), 4);
        assert_eq!(read_back, code[4].to_le_bytes());

        let traps = [
            Trap::Execute(entry_pc + 8),
            Trap::Watch {
                address: watch_addr,
                len: 8,
                access: Access::Write,
            },
        ];
        m.set_debug(Stepping::No, &traps).unwrap();
        assert_eq!(
            m.run(None, &mut obs).unwrap(),
            Outcome::Debug(DebugStop::Breakpoint(entry_pc + 8))
        );

        m.pass_breakpoint().unwrap();
        match m.run(None, &mut obs).unwrap() {
            Outcome::Debug(DebugStop::Watchpoint { address, traps }) => {
                assert_eq!(address, watch_addr);
                assert!(traps.contains(1));
            }
            other => panic!("expected Watchpoint, got {other:?}"),
        }
        assert_eq!(m.arm64_registers().unwrap().pc, sw_bp_addr);
        let mut mem = [0u8; 8];
        m.read_physical(watch_addr, &mut mem).unwrap();
        assert_eq!(u64::from_le_bytes(mem), 0x55);

        assert_eq!(
            m.run(None, &mut obs).unwrap(),
            Outcome::Debug(DebugStop::Breakpoint(sw_bp_addr))
        );
        m.pass_breakpoint().unwrap();
        assert_eq!(
            m.run(None, &mut obs).unwrap(),
            Outcome::Stopped(Stop::Guest(GuestExit::PowerOff))
        );
        assert_eq!(obs.0, b"K");
    }

    #[test]
    fn kvm_arm64_gicv3_snapshot_preserves_spi_state_across_cold_and_inplace_restore() {
        let mut cfg = test_config();
        cfg.coverage = true; // creates GICv3
        cfg.virtio_devices = true;

        #[derive(Default)]
        struct TestPages(std::collections::HashMap<[u8; 32], Vec<u8>>);
        impl crate::snapshot::Pages for TestPages {
            fn put_all(&mut self, pages: &[&[u8]]) -> Result<Vec<[u8; 32]>> {
                let mut hashes = Vec::with_capacity(pages.len());
                for p in pages {
                    let h: [u8; 32] = blake3::hash(p).into();
                    self.0.entry(h).or_insert_with(|| p.to_vec());
                    hashes.push(h);
                }
                Ok(hashes)
            }
            fn get(&self, hash: &[u8; 32], out: &mut [u8]) -> Result<()> {
                let data = self
                    .0
                    .get(hash)
                    .ok_or_else(|| anyhow::anyhow!("missing test page"))?;
                out.copy_from_slice(data);
                Ok(())
            }
        }

        let read_dist_u32 = |gic: &DeviceFd, off: u64| -> u32 {
            let mut val = 0u32;
            let mut attr = kvm_device_attr {
                group: kvm_bindings::KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
                attr: off,
                addr: (&raw mut val) as u64,
                flags: 0,
            };
            // SAFETY: `val` is a valid aligned `u32` for `KVM_DEV_ARM_VGIC_GRP_DIST_REGS`.
            unsafe { gic.get_device_attr(&mut attr) }.unwrap();
            val
        };
        let write_dist_u32 = |gic: &DeviceFd, off: u64, mut val: u32| {
            let attr = kvm_device_attr {
                group: kvm_bindings::KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
                attr: off,
                addr: (&raw mut val) as u64,
                flags: 0,
            };
            gic.set_device_attr(&attr).unwrap();
        };

        let read_level_u32 = |gic: &DeviceFd, base: u32| -> u32 {
            let mut val = 0u32;
            let mut attr = kvm_device_attr {
                group: kvm_bindings::KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO,
                attr: (u64::from(kvm_bindings::VGIC_LEVEL_INFO_LINE_LEVEL) << 10)
                    | u64::from(base),
                addr: (&raw mut val) as u64,
                flags: 0,
            };
            // SAFETY: `val` is a valid aligned `u32` for `KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO`.
            unsafe { gic.get_device_attr(&mut attr) }.unwrap();
            val
        };

        let vsock_bit = 1u32 << (VIRTIO_VSOCK_SPI_INTID - 32);
        let net_bit = 1u32 << (VIRTIO_NET_SPI_INTID - 32);
        let fs_bit = 1u32 << (VIRTIO_FS_SPI_INTID - 32);

        let mut pages = TestPages::default();
        let mut m = Machine::create(&cfg, DirtyLog::On).unwrap();
        let _ = m.drain_dirty_log().unwrap();
        let gic = m.gic.as_ref().expect("GICv3 must be created");

        // Enable distributor Group 1 NS, configure SPIs 32..47 as level-sensitive
        // (matching `GIC_FDT_IRQ_FLAGS_LEVEL_HI` in the FDT), and verify the
        // input line (`LEVEL_INFO`) and software pending latch (`GICD_ISPENDR1`)
        // independently:
        //   - vsock SPI: level-triggered input line asserted (line_level=1, pending_latch=0)
        //   - fs SPI: software-pended via GICD_ISPENDR1 (line_level=0, pending_latch=1)
        write_dist_u32(gic, 0x0000, 0x3); // GICD_CTLR: EnableGrp0 | EnableGrp1NS
        write_dist_u32(gic, 0x0c08, 0x0); // GICD_ICFGR2: SPIs 32..47 level-sensitive
        write_dist_u32(gic, 0x0104, vsock_bit | fs_bit); // GICD_ISENABLER1
        write_dist_u32(gic, 0x0204, fs_bit); // software pending latch on fs SPI
        let vsock_spi = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT) | VIRTIO_VSOCK_SPI_INTID;
        m.vm.set_irq_line(vsock_spi, true).unwrap();
        assert_eq!(read_dist_u32(gic, 0x0104) & (vsock_bit | fs_bit), vsock_bit | fs_bit);
        assert_eq!(read_dist_u32(gic, 0x0204) & (vsock_bit | fs_bit), fs_bit);
        assert_eq!(read_level_u32(gic, 32) & (vsock_bit | fs_bit), vsock_bit);

        // Capture full keyframe; irqchips must hold GICv3 state!
        let kf = m.keyframe(&mut pages, None).unwrap();
        assert!(
            !kf.irqchips.is_empty(),
            "ARM64 KVM keyframe with GICv3 must capture non-empty irqchips state"
        );

        // Mutate live GIC state as a later timeline would: disable/deassert vsock+fs,
        // enable/pend net instead.
        m.vm.set_irq_line(vsock_spi, false).unwrap();
        let gic = m.gic.as_ref().unwrap();
        write_dist_u32(gic, 0x0184, vsock_bit | fs_bit); // GICD_ICENABLER1
        write_dist_u32(gic, 0x0284, vsock_bit | fs_bit); // GICD_ICPENDR1
        write_dist_u32(gic, 0x0104, net_bit);
        write_dist_u32(gic, 0x0204, net_bit);

        // 1. In-place rewind must restore vsock line_level + fs pending_latch independently!
        m.apply_state(&kf.cpu, &kf.irqchips, &kf.devices).unwrap();
        let gic = m.gic.as_ref().unwrap();
        assert_eq!(
            read_dist_u32(gic, 0x0104) & (vsock_bit | fs_bit | net_bit),
            vsock_bit | fs_bit,
            "in-place rewind must restore GICD_ISENABLER1 and clear later-timeline SPI enables"
        );
        assert_eq!(
            read_dist_u32(gic, 0x0204) & (vsock_bit | fs_bit | net_bit),
            fs_bit,
            "in-place rewind must restore software pending_latch without setting a spurious latch on vsock"
        );
        assert_eq!(
            read_level_u32(gic, 32) & (vsock_bit | fs_bit | net_bit),
            vsock_bit,
            "in-place rewind must restore level-triggered vsock line_level"
        );
        m.vm.set_irq_line(vsock_spi, false).unwrap();
        let gic = m.gic.as_ref().unwrap();
        assert_eq!(read_level_u32(gic, 32) & (vsock_bit | fs_bit), 0);
        assert_eq!(read_dist_u32(gic, 0x0204) & (vsock_bit | fs_bit), fs_bit);

        // 2. Cold restore must also distinguish line_level vs pending_latch!
        let cold = Machine::restore(&cfg, &[kf], &pages, &[], DirtyLog::Off).unwrap();
        let cold_gic = cold.gic.as_ref().unwrap();
        assert_eq!(
            read_dist_u32(cold_gic, 0x0104) & (vsock_bit | fs_bit),
            vsock_bit | fs_bit,
            "cold restore must restore GICD_ISENABLER1"
        );
        assert_eq!(
            read_dist_u32(cold_gic, 0x0204) & (vsock_bit | fs_bit),
            fs_bit,
            "cold restore must restore software pending_latch without spurious latch on vsock"
        );
        assert_eq!(
            read_level_u32(cold_gic, 32) & (vsock_bit | fs_bit),
            vsock_bit,
            "cold restore must restore level-triggered vsock line_level"
        );
        cold.vm.set_irq_line(vsock_spi, false).unwrap();
        assert_eq!(read_level_u32(cold_gic, 32) & (vsock_bit | fs_bit), 0);
        assert_eq!(read_dist_u32(cold_gic, 0x0204) & (vsock_bit | fs_bit), fs_bit);
    }

    /// Rewinding or restoring an ARM64 KVM guest in place reuses the VMID, and
    /// `KVM_SET_ONE_REG` does not issue `TLBI VMALLE1IS`. When the dirty log is
    /// empty at rewind time (for example after an intermediate checkpoint and
    /// pure reads), stale Stage-1 TLB entries must still be flushed before the
    /// guest resumes.
    #[test]
    fn kvm_arm64_in_place_rewind_and_restore_flush_stale_tlb_entries() {
        const L1_OFF: u64 = 0x10_0000;
        const L2_OFF: u64 = 0x10_4000;
        const L3_OFF: u64 = 0x10_8000;
        const CODE_OFF: u64 = 0x02_0000;
        const FRAME_A_OFF: u64 = 0x40_0000;
        const FRAME_B_OFF: u64 = 0x40_4000;
        const VA_GLOBAL: u64 = RAM_BASE + 0x20_0000;
        const VA_NONGLOBAL: u64 = RAM_BASE + 0x20_1000;
        const VAL_A: u64 = 0xaaaa_aaaa_aaaa_aaaa;
        const VAL_B: u64 = 0xbbbb_bbbb_bbbb_bbbb;

        const MAIR_VAL: u64 = 0x0000_0000_0000_ff00;
        const TCR_VAL: u64 = 25 | (1 << 8) | (1 << 10) | (3 << 12) | (1 << 23) | (1 << 32);
        const SCTLR_MMU_ON: u64 = 0x30c5_0830 | (1 << 0) | (1 << 2) | (1 << 12);
        const PTE_GLOBAL_ATTRS: u64 = (1 << 10) | (3 << 8) | (1 << 2) | 0x3;
        const PTE_NONGLOBAL_ATTRS: u64 = (1 << 11) | PTE_GLOBAL_ATTRS;
        const SYS_MAIR_EL1: u64 = cpu::sys_reg(3, 0, 10, 2, 0);
        const fn xreg_id(n: u64) -> u64 {
            cpu::core_reg(n * 2)
        }

        #[derive(Default)]
        struct TestPages(std::collections::HashMap<[u8; 32], Vec<u8>>);
        impl crate::snapshot::Pages for TestPages {
            fn put_all(&mut self, pages: &[&[u8]]) -> Result<Vec<[u8; 32]>> {
                let mut hashes = Vec::with_capacity(pages.len());
                for p in pages {
                    let h: [u8; 32] = blake3::hash(p).into();
                    self.0.entry(h).or_insert_with(|| p.to_vec());
                    hashes.push(h);
                }
                Ok(hashes)
            }
            fn get(&self, hash: &[u8; 32], out: &mut [u8]) -> Result<()> {
                let data = self
                    .0
                    .get(hash)
                    .ok_or_else(|| anyhow::anyhow!("missing test page"))?;
                out.copy_from_slice(data);
                Ok(())
            }
        }
        struct Noop;
        impl Observer for Noop {}

        let read_x = |m: &Machine, n: u64| -> u64 {
            let mut b = [0u8; 8];
            m.vcpu.get_one_reg(xreg_id(n), &mut b).unwrap();
            u64::from_le_bytes(b)
        };
        let write_reg = |m: &Machine, id: u64, val: u64| {
            m.vcpu.set_one_reg(id, &val.to_le_bytes()).unwrap();
        };

        let cfg = test_config();
        let mut m = Machine::create(&cfg, DirtyLog::On).unwrap();

        let l1_gpa = RAM_BASE + L1_OFF;
        let l2_gpa = RAM_BASE + L2_OFF;
        let l3_gpa = RAM_BASE + L3_OFF;
        let frame_a_gpa = RAM_BASE + FRAME_A_OFF;
        let frame_b_gpa = RAM_BASE + FRAME_B_OFF;

        m.dev.ram.write(L1_OFF, &((1u64 << 10) | 0x1).to_le_bytes()).unwrap();
        m.dev.ram.write(L1_OFF + 8, &(l2_gpa | 0x3).to_le_bytes()).unwrap();
        let l2_0 = RAM_BASE | (1 << 10) | (3 << 8) | (1 << 2) | 0x1;
        m.dev.ram.write(L2_OFF, &l2_0.to_le_bytes()).unwrap();
        m.dev.ram.write(L2_OFF + 8, &(l3_gpa | 0x3).to_le_bytes()).unwrap();
        m.dev
            .ram
            .write(L3_OFF, &(frame_a_gpa | PTE_GLOBAL_ATTRS).to_le_bytes())
            .unwrap();
        m.dev
            .ram
            .write(
                L3_OFF + 8,
                &(frame_a_gpa | PTE_NONGLOBAL_ATTRS).to_le_bytes(),
            )
            .unwrap();
        m.dev.ram.write(FRAME_A_OFF, &VAL_A.to_le_bytes()).unwrap();
        m.dev.ram.write(FRAME_B_OFF, &VAL_B.to_le_bytes()).unwrap();

        let code: [u32; 18] = [
            0xf940_0028, // ldr x8, [x1]
            0xf940_0049, // ldr x9, [x2]
            0xf900_089f, // str xzr, [x4, #0x10]
            0xf940_0028, // ldr x8, [x1]
            0xf940_0049, // ldr x9, [x2]
            0xf900_089f, // str xzr, [x4, #0x10]
            0xf900_0065, // str x5, [x3]
            0xf900_0466, // str x6, [x3, #8]
            0xd503_3a9f, // dsb ishst
            0xd508_871f, // tlbi vmalle1
            0xd503_3b9f, // dsb ish
            0xd503_3fdf, // isb
            0xf940_002a, // ldr x10, [x1]
            0xf940_004b, // ldr x11, [x2]
            0xf900_089f, // str xzr, [x4, #0x10]
            0xf940_002c, // ldr x12, [x1]
            0xf940_004d, // ldr x13, [x2]
            0xf900_089f, // str xzr, [x4, #0x10]
        ];
        for (i, insn) in code.iter().enumerate() {
            m.dev
                .ram
                .write(CODE_OFF + (i * 4) as u64, &insn.to_le_bytes())
                .unwrap();
        }

        cpu::setup_boot_vcpu(&m.vcpu, RAM_BASE + CODE_OFF, 0).unwrap();
        write_reg(&m, SYS_MAIR_EL1, MAIR_VAL);
        write_reg(&m, cpu::SYS_TCR_EL1, TCR_VAL);
        write_reg(&m, cpu::SYS_TTBR0_EL1, l1_gpa);
        write_reg(&m, cpu::SYS_TTBR1_EL1, 0);
        write_reg(&m, cpu::SYS_SCTLR_EL1, SCTLR_MMU_ON);
        write_reg(&m, xreg_id(1), VA_GLOBAL);
        write_reg(&m, xreg_id(2), VA_NONGLOBAL);
        write_reg(&m, xreg_id(3), l3_gpa);
        write_reg(&m, xreg_id(4), REWIND_MMIO_BASE);
        write_reg(&m, xreg_id(5), frame_b_gpa | PTE_GLOBAL_ATTRS);
        write_reg(&m, xreg_id(6), frame_b_gpa | PTE_NONGLOBAL_ATTRS);

        let _ = m.drain_dirty_log().unwrap();

        assert_eq!(m.run(Some(1), &mut Noop).unwrap(), Outcome::Paused);
        let mut pages = TestPages::default();
        let kf1 = m.keyframe(&mut pages, None).unwrap();
        drop(m);

        let mut m =
            Machine::restore(&cfg, std::slice::from_ref(&kf1), &pages, &[], DirtyLog::On).unwrap();
        let cp1 = m.checkpoint().unwrap();

        assert_eq!(m.run(Some(2), &mut Noop).unwrap(), Outcome::Paused);
        assert_eq!((read_x(&m, 8), read_x(&m, 9)), (VAL_A, VAL_A));

        assert_eq!(m.run(Some(3), &mut Noop).unwrap(), Outcome::Paused);
        assert_eq!((read_x(&m, 10), read_x(&m, 11)), (VAL_B, VAL_B));
        let _cp_mid = m.checkpoint().unwrap();

        assert_eq!(m.run(Some(4), &mut Noop).unwrap(), Outcome::Paused);
        assert_eq!((read_x(&m, 12), read_x(&m, 13)), (VAL_B, VAL_B));

        // 1. In-place checkpoint rewind from step 4 -> step 1 must flush stale TLB.
        m.rewind(cp1, &pages).unwrap();
        assert_eq!(m.run(Some(2), &mut Noop).unwrap(), Outcome::Paused);
        let (g, ng) = (read_x(&m, 8), read_x(&m, 9));
        assert_eq!(
            (g, ng),
            (VAL_A, VAL_A),
            "ARM64 KVM in-place rewind read stale TLB mapping (global={g:#x}, non-global={ng:#x})"
        );

        assert_eq!(m.run(Some(3), &mut Noop).unwrap(), Outcome::Paused);
        let _cp_mid2 = m.checkpoint().unwrap();
        assert_eq!(m.run(Some(4), &mut Noop).unwrap(), Outcome::Paused);

        // 2. In-place keyframe restore from step 4 -> step 1 must also flush stale TLB.
        m.restore_in_place(&[&kf1], &pages, &[]).unwrap();
        assert_eq!(m.run(Some(2), &mut Noop).unwrap(), Outcome::Paused);
        let (g, ng) = (read_x(&m, 8), read_x(&m, 9));
        assert_eq!(
            (g, ng),
            (VAL_A, VAL_A),
            "ARM64 KVM in-place restore read stale TLB mapping (global={g:#x}, non-global={ng:#x})"
        );
    }
}
