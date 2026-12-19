//! Deterministic ARM64 virtual machine monitor on macOS Hypervisor.framework.

use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, bail};

use crate::arm64::debug::{
    DebugStop, EC_BRK64, EC_HW_BP_LOWER, EC_SW_STEP_LOWER, EC_WATCHPOINT_LOWER, MDSCR_SS,
    PSTATE_SS, Stepping, TrapSet, match_watchpoints,
};
use crate::hvf::boot::{self, BootSpec};
use crate::hvf::dirty::DirtyTracker;
use crate::hvf::layout::*;
use crate::hvf::sys;
use crate::hvf::{HvfVcpu, HvfVm};
use crate::memory::Mapping;
use crate::pv::{self, Clock};
use crate::{
    Config, CpuMode, Devices, DirtyLog, Input, Interrupter, Observer, Origin, Outcome, Stall, Stop,
    checkpoint, interrupt, watchdog,
};

const PMEM_ALIGN: usize = 2 << 20;

/// Exception classes (`ESR_EL2.EC`, bits 31:26).
const EC_WFX: u64 = 0x01;
const EC_HVC64: u64 = 0x16;
const EC_SYS64: u64 = 0x18;
const EC_DATA_ABORT_LOWER: u64 = 0x24;

/// What one HVF exception exit means for `run_loop`.
enum ExitAction {
    Continue,
    Counted(u16),
    Debug(DebugStop),
}

/// Hypercall immediate numbers (`HVC #imm`) matching Rewind's PV ports.
const HVC_EMIT: u16 = pv::PORT_EMIT;
const HVC_CLOCK: u16 = pv::PORT_CLOCK;
const HVC_NET_TX: u16 = pv::PORT_NET_TX;
const HVC_BLK_REQ: u16 = pv::PORT_BLK_REQ;
const HVC_TIMER: u16 = pv::PORT_TIMER;
const HVC_IDLE: u16 = pv::PORT_IDLE;
const HVC_EXIT: u16 = pv::PORT_EXIT;
const HVC_SETUP: u16 = pv::PORT_SETUP;
const HVC_SERIAL: u16 = pv::PORT_COM1;
const HVC_IRQ_ACK: u16 = pv::HVC_IRQ_ACK;

/// Whether a run on this Apple Silicon host reserves the extras slot.
pub fn extras_for(cpu: crate::CpuModel) -> Result<crate::Extras> {
    let bits = crate::hvf::max_ipa_bits()?;
    if bits >= EXTRAS_ADDRESS_BITS {
        return Ok(crate::Extras::Reserved);
    }
    match cpu {
        crate::CpuModel::Host => Ok(crate::Extras::Absent),
        _ => bail!(
            "this Apple Silicon host reaches {bits} IPA bits, where the extras slot needs \
             {EXTRAS_ADDRESS_BITS}"
        ),
    }
}

pub struct Machine {
    // Field order matters: vCPU MUST be dropped before VM, and VM before host
    // memory mappings (`dev.ram`, `pmem`, `extras`).
    pub(crate) vcpu: HvfVcpu,
    pub(crate) vm: HvfVm,
    pub(crate) dev: Devices,
    pub(crate) _tlbi_trampoline: Mapping,
    pub(crate) pmem: Vec<Mapping>,
    pub(crate) extras: Option<Mapping>,
    pub(crate) config: Config,
    pub(crate) dirty_log: DirtyLog,
    pub(crate) dirty: DirtyTracker,
    pub(crate) irq_pending: bool,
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
    pub(crate) virtio_fs: Option<crate::virtio_fs::VirtioFs>,
    pub(crate) virtio_vsock: Option<crate::virtio_vsock::VirtioVsock>,
    pub(crate) virtio_net: Option<crate::virtio_net::VirtioNet>,
    pub(crate) virtio_gpu: Option<crate::virtio_gpu::VirtioGpu>,
    pub(crate) virtio_input_ptr: Option<crate::virtio_input::VirtioInput>,
    pub(crate) virtio_input_kbd: Option<crate::virtio_input::VirtioInput>,
    pub(crate) virtio_blk: Option<crate::virtio_blk::VirtioBlk>,
    pub(crate) virtio_console: Option<crate::virtio_console::VirtioConsole>,
    pub(crate) virtio_rng: Option<crate::virtio_rng::VirtioRng>,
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

impl Machine {
    pub(crate) fn create(config: &Config, dirty_log: DirtyLog) -> Result<Machine> {
        if config.mem_bytes > MEM_MAX || config.mem_bytes < (64 << 20) {
            bail!("VM memory must be between 64 MiB and {} MiB", MEM_MAX >> 20);
        }
        if matches!(config.clock, crate::ClockSource::Branches(_)) {
            bail!(
                "branch-counter virtual time is not supported on macOS Hypervisor.framework; \
                 use `--clock exits`"
            );
        }
        if config.preemption == crate::Preemption::AtBranchCounts {
            bail!("branch-count preemption is not supported on macOS Hypervisor.framework");
        }

        let vm = HvfVm::create_with_options(config.nested_kvm, config.virtio_devices)?;
        let ram_len = (ram_span(config.mem_bytes) as usize).next_multiple_of(HOST_PAGE_SIZE);
        let ram = Mapping::anonymous(ram_len)?;
        let _advice = ram.prefer_huge_pages();

        let ram_flags = sys::HV_MEMORY_READ | sys::HV_MEMORY_WRITE | sys::HV_MEMORY_EXEC;
        // SAFETY: `ram` outlives `vm` (field drop order), and `ram.host_addr()`,
        // `RAM_BASE`, and `ram.len()` are all 16 KiB aligned.
        unsafe { vm.map(ram.host_addr(), RAM_BASE, ram.len(), ram_flags)? };

        let mut tlbi_trampoline = Mapping::anonymous(HOST_PAGE_SIZE)?;
        for (i, word) in TLBI_TRAMPOLINE_WORDS.iter().enumerate() {
            tlbi_trampoline.write((i * 4) as u64, &word.to_le_bytes())?;
        }
        // SAFETY: `_tlbi_trampoline` outlives `vm` (field drop order), and
        // `TLBI_TRAMPOLINE_IPA` and `HOST_PAGE_SIZE` are 16 KiB aligned.
        unsafe {
            vm.map(
                tlbi_trampoline.host_addr(),
                TLBI_TRAMPOLINE_IPA,
                tlbi_trampoline.len(),
                sys::HV_MEMORY_READ | sys::HV_MEMORY_EXEC,
            )?
        };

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
        for (image, &start) in pmem.iter().zip(&starts) {
            if start + image.len() as u64 > EXTRAS_START {
                bail!("the image and its layers do not fit below the extras slot");
            }
            // SAFETY: `image` outlives `vm`, mapped read-only at 2 MiB alignment.
            unsafe { vm.map(image.host_addr(), start, image.len(), sys::HV_MEMORY_READ)? };
        }

        let extras = match config.extras {
            crate::Extras::Absent => None,
            crate::Extras::Reserved => {
                if vm.ipa_bits() < EXTRAS_ADDRESS_BITS {
                    bail!(
                        "this run reserves the extras slot ({EXTRAS_ADDRESS_BITS} IPA bits), \
                         and this host reaches {}",
                        vm.ipa_bits()
                    );
                }
                let slot = Mapping::anonymous(EXTRAS_LEN as usize)?;
                // SAFETY: `slot` outlives `vm`, mapped read-only.
                unsafe {
                    vm.map(
                        slot.host_addr(),
                        EXTRAS_START,
                        slot.len(),
                        sys::HV_MEMORY_READ,
                    )?
                };
                Some(slot)
            }
        };

        let vcpu = HvfVcpu::create()?;
        let interrupt = interrupt::Shared::new(vcpu.id());
        let dirty = DirtyTracker::new(ram.len(), dirty_log == DirtyLog::On);

        let top = crate::top_of_ram(
            RAM_BASE,
            ram.len() as u64,
            config.fb,
            config.coverage,
            config.virtio_devices,
        )?;
        let virtio_fs = (config.virtio_devices && vm.gic_enabled())
            .then_some(())
            .and(top.coverage)
            .map(|(info, _)| crate::virtio_fs::VirtioFs::new(info.addr, u64::from(info.size)));
        let virtio_vsock = (config.virtio_devices && vm.gic_enabled())
            .then(crate::virtio_vsock::VirtioVsock::default);
        let virtio_net = (config.virtio_devices && vm.gic_enabled())
            .then_some(())
            .and(config.net)
            .map(|n| crate::virtio_net::VirtioNet::new(n.mac));
        let virtio_gpu = (config.virtio_devices && vm.gic_enabled())
            .then_some(())
            .and(top.fb)
            .map(|(info, _, _)| crate::virtio_gpu::VirtioGpu::new(info.width, info.height));
        let virtio_input_ptr = (config.virtio_devices && vm.gic_enabled() && config.fb.is_some())
            .then(|| crate::virtio_input::VirtioInput::new(crate::virtio_input::VirtioInputKind::Pointer));
        let virtio_input_kbd = (config.virtio_devices && vm.gic_enabled() && config.fb.is_some())
            .then(|| crate::virtio_input::VirtioInput::new(crate::virtio_input::VirtioInputKind::Keyboard));
        let disk = crate::disk::VirtualDisk::from_config(
            config.disk_mib,
            config.disk_image.as_deref(),
            config.disk_image_hash,
            config.disk_dir.as_deref(),
        )?
        .map(|d| Arc::new(std::sync::Mutex::new(d)));
        let virtio_v2 = config.virtio_devices && config.virtio_devices_v2 && vm.gic_enabled();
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
            dirty,
            irq_pending: false,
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
            virtio_fs,
            virtio_vsock,
            virtio_net,
            virtio_gpu,
            virtio_input_ptr,
            virtio_input_kbd,
            virtio_blk,
            virtio_console,
            virtio_rng,
        })
    }

    /// Boots an ARM64 Linux kernel `Image` on Hypervisor.framework at step 0.
    pub fn boot(config: &Config, dirty_log: DirtyLog) -> Result<Machine> {
        let mut m = Self::create(config, dirty_log)?;
        let addrs = m.write_boot_ram()?;
        m.checkpoints.boot_written = Some(m.dev.ram.clone_written_bitmap());
        crate::hvf::cpu::setup_boot_vcpu_with_options(
            &m.vcpu,
            addrs.kernel_entry,
            addrs.dtb_gpa,
            config.nested_kvm,
            m.vm.gic_enabled(),
        )?;
        if m.vm.gic_enabled() && !config.nested_kvm {
            let _ = m.vcpu.set_icc_reg(sys::HV_GIC_ICC_REG_SRE_EL2, 0x9);
            let _ = m.vcpu.set_icc_reg(sys::HV_GIC_ICC_REG_SRE_EL1, 0x1);
        }
        if m.dirty.is_enabled() {
            m.dirty.arm_all(&m.vm)?;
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
            self.vm.gic_layout(),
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
            self.vm.gic_layout(),
        );
        let mut target = crate::memory::SinglePageTarget::new(self.dev.ram.len(), page, out);
        boot::load_into(&mut target, &spec)?;
        Ok(())
    }

    pub(crate) fn drain_dirty_log(&mut self) -> Result<Vec<usize>> {
        self.dirty.drain(&self.vm, self.dev.ram.len())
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
        let pc = self.vcpu.get_reg(sys::HV_REG_PC)?;
        let cpsr = self.vcpu.get_reg(sys::HV_REG_CPSR)?;
        let mode = if (cpsr & 0xf) == 0 {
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
            self.vm.set_gic_spi(VIRTIO_VSOCK_SPI_INTID, true)?;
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
                self.vm.set_gic_spi(VIRTIO_NET_SPI_INTID, true)?;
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
                self.vm.set_gic_spi(VIRTIO_CONSOLE_SPI_INTID, true)?;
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
                        self.vm.set_gic_spi(VIRTIO_INPUT_PTR_SPI_INTID, true)?;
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
                        self.vm.set_gic_spi(VIRTIO_INPUT_KBD_SPI_INTID, true)?;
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

        let watchdog = self
            .deadline
            .clone()
            .map(|d| watchdog::Watchdog::start_with_interrupter(d, Some(self.interrupter())));
        let expired = watchdog.as_ref().map(|w| w.expired());
        self.last_exit = std::time::Instant::now();

        loop {
            if expired
                .as_ref()
                .is_some_and(|e| e.load(Ordering::Acquire))
            {
                let _ = self.interrupt.take();
                let stop = Stop::TimedOut(self.stall()?);
                self.dev.stop = Some(stop);
                self.dev.end_trace(stop, obs)?;
                return Ok(Outcome::Stopped(stop));
            }
            if let Some(stop) = self.dev.stall_if_idle(obs)? {
                return Ok(Outcome::Stopped(stop));
            }
            if self.interrupt.take() {
                // Classify after consuming the flag: the watchdog stores
                // `expired` with Release before setting `asked`, so an
                // Acquire load here never misclassifies a deadline expiry
                // as an external interrupt.
                if expired
                    .as_ref()
                    .is_some_and(|e| e.load(Ordering::Acquire))
                {
                    let stop = Stop::TimedOut(self.stall()?);
                    self.dev.stop = Some(stop);
                    self.dev.end_trace(stop, obs)?;
                    return Ok(Outcome::Stopped(stop));
                }
                return Ok(Outcome::Interrupted);
            }

            // When GICv3 is disabled, HVF clears the raw pending interrupt level
            // on every `hv_vcpu_run` return, so re-assert it before entry.
            // When GICv3/EL2 is enabled, interrupts are delivered via `hv_gic_set_spi`.
            if !self.vm.gic_enabled() {
                self.vcpu.set_pending_irq(self.irq_pending)?;
            }
            self.arm_single_step_if_needed()?;

            let exit = self.vcpu.run()?;
            let action = match exit.reason {
                sys::HV_EXIT_REASON_CANCELED => ExitAction::Continue,
                sys::HV_EXIT_REASON_VTIMER_ACTIVATED => {
                    self.vcpu.set_vtimer_mask(true)?;
                    ExitAction::Continue
                }
                sys::HV_EXIT_REASON_EXCEPTION => self.handle_exception(exit.exception, obs)?,
                other => bail!("unexpected HVF exit reason {other} at step {}", self.dev.step),
            };

            if let Some(stop) = self.dev.stop {
                self.dev.end_trace(stop, obs)?;
                return Ok(Outcome::Stopped(stop));
            }
            let port = match action {
                ExitAction::Debug(stop) => return Ok(Outcome::Debug(stop)),
                ExitAction::Continue => {
                    if self.interrupt.take() {
                        if expired
                            .as_ref()
                            .is_some_and(|e| e.load(Ordering::Acquire))
                        {
                            let stop = Stop::TimedOut(self.stall()?);
                            self.dev.stop = Some(stop);
                            self.dev.end_trace(stop, obs)?;
                            return Ok(Outcome::Stopped(stop));
                        }
                        return Ok(Outcome::Interrupted);
                    }
                    continue;
                }
                ExitAction::Counted(port) => port,
            };
            if self.deadline.is_some() {
                self.last_exit = std::time::Instant::now();
            }
            if let Some(profile) = &mut self.profile {
                let pc = self.vcpu.get_reg(sys::HV_REG_PC)?;
                *profile.entry((port, pc)).or_default() += 1;
            }
            self.after_step()?;
            self.dev.write_event(obs);
            if let Some(frame) = self.dev.tx_pending.take() {
                self.dev.tx_queue.push_back((self.dev.clock.now, frame));
            }

            if self.passing_breakpoint {
                self.finish_pass_breakpoint()?;
                if self
                    .debugging
                    .as_ref()
                    .is_some_and(|d| d.stepping == Stepping::Yes)
                {
                    return Ok(Outcome::Debug(DebugStop::Step));
                }
            } else if let Some((address, traps)) = self.watching_step.take() {
                self.apply_guest_debug()?;
                return Ok(Outcome::Debug(DebugStop::Watchpoint { address, traps }));
            } else if self
                .debugging
                .as_ref()
                .is_some_and(|d| d.stepping == Stepping::Yes)
            {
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

    fn handle_exception(
        &mut self,
        ex: sys::hv_vcpu_exit_exception_t,
        obs: &mut dyn Observer,
    ) -> Result<ExitAction> {
        const MMIO_PORT: u16 = 0xffff;
        let ec = (ex.syndrome >> 26) & 0x3f;
        match ec {
            EC_HVC64 => {
                // On ARM64, HVC already sets ELR_EL2 (PC) to the instruction after HVC.
                let imm = (ex.syndrome & 0xffff) as u16;
                if imm == HVC_IRQ_ACK {
                    self.irq_pending = false;
                    if self.vm.el2_enabled() {
                        self.vm.set_gic_spi(REWIND_GIC_SPI_INTID, false)?;
                    }
                    return Ok(ExitAction::Continue);
                }
                let arg = self.vcpu.get_reg(sys::HV_REG_X0)?;
                self.dev.step += 1;
                self.dev.drain_io(obs)?;
                match imm {
                    HVC_CLOCK => {
                        let shared = self
                            .dev
                            .shared
                            .context("the VM read the clock before setup")?;
                        let now = self.dev.clock.now;
                        self.dev
                            .ram_write(shared + pv::SHARED_NOW, &now.to_le_bytes())?;
                        self.vcpu.set_reg(sys::HV_REG_X0, now)?;
                    }
                    HVC_SERIAL => {
                        obs.serial(self.dev.step, arg as u8);
                    }
                    HVC_EMIT
                    | HVC_NET_TX
                    | HVC_BLK_REQ
                    | HVC_TIMER
                    | HVC_IDLE
                    | HVC_EXIT
                    | HVC_SETUP => {
                        self.dev.io_out_u64(imm, arg, obs)?;
                    }
                    other => {
                        bail!("unknown Rewind HVC #{other:#x} (x0={arg:#x}) at step {}", self.dev.step);
                    }
                }
                Ok(ExitAction::Counted(imm))
            }
            EC_DATA_ABORT_LOWER => {
                let is_write = (ex.syndrome & (1 << 6)) != 0;
                let ipa = ex.physical_address;
                let backing_ipa = self
                    .virtio_fs
                    .as_ref()
                    .map_or(ipa, |vfs| vfs.translate_dax_ipa(ipa));
                if is_write && self.dirty.handle_write_fault(&self.vm, ipa, backing_ipa)? {
                    // Retry the store with write permissions enabled (do not advance PC).
                    return Ok(ExitAction::Continue);
                }
                let isv = (ex.syndrome & (1 << 24)) != 0;
                let srt = ((ex.syndrome >> 16) & 0x1f) as u32;
                // Rewind paravirtual MMIO register page (shared with Linux ARM64 KVM).
                if (REWIND_MMIO_BASE..REWIND_MMIO_BASE + REWIND_MMIO_SIZE).contains(&ipa) {
                    if !isv {
                        bail!(
                            "Rewind MMIO access at {ipa:#x} without valid syndrome (ESR={:#x})",
                            ex.syndrome
                        );
                    }
                    let offset = (ipa - REWIND_MMIO_BASE) as u16;
                    let Some(port) = mmio_offset_to_port(offset) else {
                        bail!(
                            "unknown Rewind MMIO access +{offset:#x} (write={is_write}) at step {}",
                            self.dev.step
                        );
                    };
                    self.advance_pc()?;
                    if is_write && port == HVC_IRQ_ACK {
                        self.irq_pending = false;
                        if self.vm.gic_enabled() {
                            self.vm.set_gic_spi(REWIND_GIC_SPI_INTID, false)?;
                        }
                        return Ok(ExitAction::Continue);
                    }
                    self.dev.step += 1;
                    self.dev.drain_io(obs)?;
                    if is_write {
                        let arg = if srt < 31 {
                            self.vcpu.get_reg(srt)?
                        } else {
                            0
                        };
                        match port {
                            HVC_SERIAL => obs.serial(self.dev.step, arg as u8),
                            HVC_EMIT
                    | HVC_NET_TX
                    | HVC_BLK_REQ
                    | HVC_TIMER
                    | HVC_IDLE
                    | HVC_EXIT
                    | HVC_SETUP => {
                                self.dev.io_out_u64(port, arg, obs)?;
                            }
                            other => {
                                bail!(
                                    "unexpected Rewind MMIO write port {other:#x} (val={arg:#x}) \
                                     at step {}",
                                    self.dev.step
                                );
                            }
                        }
                    } else if port == HVC_CLOCK {
                        let shared = self
                            .dev
                            .shared
                            .context("the VM read the clock before setup")?;
                        let now = self.dev.clock.now;
                        self.dev
                            .ram_write(shared + pv::SHARED_NOW, &now.to_le_bytes())?;
                        if srt < 31 {
                            self.vcpu.set_reg(srt, now)?;
                        }
                    } else if srt < 31 {
                        self.vcpu.set_reg(srt, 0)?;
                    }
                    return Ok(ExitAction::Counted(port));
                }
                if (VIRTIO_FS_MMIO_BASE..VIRTIO_FS_MMIO_BASE + VIRTIO_FS_MMIO_SIZE).contains(&ipa)
                    && self.virtio_fs.is_some()
                {
                    if !isv {
                        bail!(
                            "VirtIO-FS MMIO access at {ipa:#x} without valid syndrome (ESR={:#x})",
                            ex.syndrome
                        );
                    }
                    let offset = (ipa - VIRTIO_FS_MMIO_BASE) as u16;
                    let size = 1usize << ((ex.syndrome >> 22) & 3);
                    self.advance_pc()?;
                    if is_write {
                        let val = if srt < 31 { self.vcpu.get_reg(srt)? } else { 0 };
                        let cov_region = self.dev.cov_region;
                        let ram_host_addr = self.dev.ram.host_addr();
                        let ram_len = self.dev.ram.len();
                        let vm = &self.vm;
                        let dirty = &mut self.dirty;
                        let Some(vfs) = self.virtio_fs.as_mut() else {
                            unreachable!()
                        };
                        let outcome = vfs.write_with_dax(
                            offset,
                            val,
                            RAM_BASE,
                            &mut self.dev.ram,
                            HOST_PAGE_SIZE as u64,
                            |prev_mappings, staged_mappings| {
                                let Some(cov) = cov_region else {
                                    bail!("virtio-fs DAX remap requested without coverage region");
                                };
                                apply_hvf_dax_mappings(
                                    vm,
                                    dirty,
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
                            self.vm.set_gic_spi(VIRTIO_FS_SPI_INTID, level)?;
                        }
                    } else if srt < 31
                        && let Some(vfs) = self.virtio_fs.as_ref()
                    {
                        let val = vfs.read(offset, size);
                        self.vcpu.set_reg(srt, val)?;
                    }
                    return Ok(ExitAction::Continue);
                }
                if (VIRTIO_VSOCK_MMIO_BASE..VIRTIO_VSOCK_MMIO_BASE + VIRTIO_VSOCK_MMIO_SIZE)
                    .contains(&ipa)
                    && self.virtio_vsock.is_some()
                {
                    if !isv {
                        bail!(
                            "VirtIO-VSOCK MMIO access at {ipa:#x} without valid syndrome (ESR={:#x})",
                            ex.syndrome
                        );
                    }
                    let offset = (ipa - VIRTIO_VSOCK_MMIO_BASE) as u16;
                    let size = 1usize << ((ex.syndrome >> 22) & 3);
                    self.advance_pc()?;
                    if is_write {
                        let val = if srt < 31 { self.vcpu.get_reg(srt)? } else { 0 };
                        let now_ns = self.dev.clock.now;
                        let Some(vsock) = self.virtio_vsock.as_mut() else {
                            unreachable!()
                        };
                        let outcome =
                            vsock.write(offset, val, now_ns, RAM_BASE, &mut self.dev.ram)?;
                        if self.dev.dirty_log_enabled {
                            self.dev.monitor_dirty_pages.extend(outcome.dirty_pages);
                        }
                        self.vm.set_gic_spi(VIRTIO_VSOCK_SPI_INTID, outcome.irq_level)?;
                    } else if srt < 31
                        && let Some(vsock) = self.virtio_vsock.as_ref()
                    {
                        let val = vsock.read(offset, size);
                        self.vcpu.set_reg(srt, val)?;
                    }
                    return Ok(ExitAction::Continue);
                }
                if let Some((spi, is_hit)) = if (VIRTIO_NET_MMIO_BASE
                    ..VIRTIO_NET_MMIO_BASE + VIRTIO_NET_MMIO_SIZE)
                    .contains(&ipa)
                    && self.virtio_net.is_some()
                {
                    Some((VIRTIO_NET_SPI_INTID, 0u8))
                } else if (VIRTIO_GPU_MMIO_BASE..VIRTIO_GPU_MMIO_BASE + VIRTIO_GPU_MMIO_SIZE)
                    .contains(&ipa)
                    && self.virtio_gpu.is_some()
                {
                    Some((VIRTIO_GPU_SPI_INTID, 1u8))
                } else if (VIRTIO_INPUT_PTR_MMIO_BASE
                    ..VIRTIO_INPUT_PTR_MMIO_BASE + VIRTIO_INPUT_PTR_MMIO_SIZE)
                    .contains(&ipa)
                    && self.virtio_input_ptr.is_some()
                {
                    Some((VIRTIO_INPUT_PTR_SPI_INTID, 2u8))
                } else if (VIRTIO_INPUT_KBD_MMIO_BASE
                    ..VIRTIO_INPUT_KBD_MMIO_BASE + VIRTIO_INPUT_KBD_MMIO_SIZE)
                    .contains(&ipa)
                    && self.virtio_input_kbd.is_some()
                {
                    Some((VIRTIO_INPUT_KBD_SPI_INTID, 3u8))
                } else if (VIRTIO_BLK_MMIO_BASE..VIRTIO_BLK_MMIO_BASE + VIRTIO_BLK_MMIO_SIZE)
                    .contains(&ipa)
                    && self.virtio_blk.is_some()
                {
                    Some((VIRTIO_BLK_SPI_INTID, 4u8))
                } else if (VIRTIO_CONSOLE_MMIO_BASE
                    ..VIRTIO_CONSOLE_MMIO_BASE + VIRTIO_CONSOLE_MMIO_SIZE)
                    .contains(&ipa)
                    && self.virtio_console.is_some()
                {
                    Some((VIRTIO_CONSOLE_SPI_INTID, 5u8))
                } else if (VIRTIO_RNG_MMIO_BASE..VIRTIO_RNG_MMIO_BASE + VIRTIO_RNG_MMIO_SIZE)
                    .contains(&ipa)
                    && self.virtio_rng.is_some()
                {
                    Some((VIRTIO_RNG_SPI_INTID, 6u8))
                } else {
                    None
                } {
                    if !isv {
                        bail!(
                            "VirtIO MMIO access at {ipa:#x} without valid syndrome (ESR={:#x})",
                            ex.syndrome
                        );
                    }
                    let base = match is_hit {
                        0 => VIRTIO_NET_MMIO_BASE,
                        1 => VIRTIO_GPU_MMIO_BASE,
                        2 => VIRTIO_INPUT_PTR_MMIO_BASE,
                        3 => VIRTIO_INPUT_KBD_MMIO_BASE,
                        4 => VIRTIO_BLK_MMIO_BASE,
                        5 => VIRTIO_CONSOLE_MMIO_BASE,
                        _ => VIRTIO_RNG_MMIO_BASE,
                    };
                    let offset = (ipa - base) as u16;
                    let size = 1usize << ((ex.syndrome >> 22) & 3);
                    self.advance_pc()?;
                    if is_write {
                        let val = if srt < 31 { self.vcpu.get_reg(srt)? } else { 0 };
                        let now_ns = self.dev.clock.now;
                        let mut blk_delay_ns = 0u64;
                        let (level, dirty) = match is_hit {
                            0 => {
                                if let Some(net) = self.virtio_net.as_mut() {
                                    let o = net.write(
                                        offset,
                                        val,
                                        now_ns,
                                        RAM_BASE,
                                        &mut self.dev.ram,
                                    )?;
                                    (o.irq_level, o.dirty_pages)
                                } else {
                                    (false, Vec::new())
                                }
                            }
                            1 => {
                                if let Some(gpu) = self.virtio_gpu.as_mut() {
                                    let o = gpu.write(
                                        offset,
                                        val,
                                        RAM_BASE,
                                        &mut self.dev.ram,
                                    )?;
                                    (o.irq_level, o.dirty_pages)
                                } else {
                                    (false, Vec::new())
                                }
                            }
                            2 => {
                                if let Some(ptr) = self.virtio_input_ptr.as_mut() {
                                    let o = ptr.write(
                                        offset,
                                        val,
                                        RAM_BASE,
                                        &mut self.dev.ram,
                                    )?;
                                    (o.irq_level, o.dirty_pages)
                                } else {
                                    (false, Vec::new())
                                }
                            }
                            3 => {
                                if let Some(kbd) = self.virtio_input_kbd.as_mut() {
                                    let o = kbd.write(
                                        offset,
                                        val,
                                        RAM_BASE,
                                        &mut self.dev.ram,
                                    )?;
                                    (o.irq_level, o.dirty_pages)
                                } else {
                                    (false, Vec::new())
                                }
                            }
                            4 => {
                                if let Some(blk) = self.virtio_blk.as_mut() {
                                    let o = blk.write_mmio(
                                        offset,
                                        val as u32,
                                        self.dev.disk.as_ref(),
                                        RAM_BASE,
                                        &mut self.dev.ram,
                                    )?;
                                    blk_delay_ns = o.delay_ns;
                                    (o.irq_level, o.dirty_pages)
                                } else {
                                    (false, Vec::new())
                                }
                            }
                            5 => {
                                if let Some(con) = self.virtio_console.as_mut() {
                                    let o = con.write_mmio(
                                        offset,
                                        val as u32,
                                        RAM_BASE,
                                        &mut self.dev.ram,
                                    )?;
                                    for chunk in &o.tx_chunks {
                                        crate::virtio_console::emit_console_output(
                                            self.dev.step,
                                            self.dev.clock.now,
                                            chunk,
                                            obs,
                                        );
                                    }
                                    self.dev.virtio_console_pending = con.irq_pending();
                                    (o.irq_level, o.dirty_pages)
                                } else {
                                    (false, Vec::new())
                                }
                            }
                            _ => {
                                if let Some(rng) = self.virtio_rng.as_mut() {
                                    let o = rng.write_mmio(
                                        offset,
                                        val as u32,
                                        RAM_BASE,
                                        &mut self.dev.ram,
                                    )?;
                                    (o.irq_level, o.dirty_pages)
                                } else {
                                    (false, Vec::new())
                                }
                            }
                        };
                        if self.dev.dirty_log_enabled {
                            self.dev.monitor_dirty_pages.extend(dirty);
                        }
                        self.vm.set_gic_spi(spi, level)?;
                        if blk_delay_ns > 0 {
                            self.dev.clock.now =
                                self.dev.clock.now.saturating_add(blk_delay_ns);
                            self.dev.step += 1;
                            self.dev.drain_io(obs)?;
                            return Ok(ExitAction::Counted(pv::PORT_BLK_REQ));
                        }
                    } else if srt < 31 {
                        let val = match is_hit {
                            0 => self.virtio_net.as_ref().map_or(0, |d| d.read(offset, size)),
                            1 => self.virtio_gpu.as_ref().map_or(0, |d| d.read(offset, size)),
                            2 => self.virtio_input_ptr.as_ref().map_or(0, |d| d.read(offset, size)),
                            3 => self.virtio_input_kbd.as_ref().map_or(0, |d| d.read(offset, size)),
                            4 => self
                                .virtio_blk
                                .as_ref()
                                .map_or(0, |d| d.read_mmio(offset, size)),
                            5 => self
                                .virtio_console
                                .as_ref()
                                .map_or(0, |d| d.read_mmio(offset, size)),
                            _ => self
                                .virtio_rng
                                .as_ref()
                                .map_or(0, |d| d.read_mmio(offset, size)),
                        };
                        self.vcpu.set_reg(srt, val)?;
                    }
                    return Ok(ExitAction::Continue);
                }
                // Unmapped MMIO or write to read-only pmem/extras: emulate RAZ/WI and advance PC.
                if !is_write && isv && srt < 31 {
                    self.vcpu.set_reg(srt, 0)?;
                }
                self.advance_pc()?;
                self.dev.step += 1;
                self.dev.drain_io(obs)?;
                Ok(ExitAction::Counted(MMIO_PORT))
            }
            EC_SYS64 => {
                // Trapped MSR/MRS: forward architectural EL2/debug sysregs that HVF
                // traps to userspace (`CNTHCTL_EL2`, `MDCCINT_EL1`), and emulate other
                // untrapped/unimplemented regs (OSLSR_EL1, OSLAR_EL1, LORC_EL1, PMU)
                // deterministically as RAZ/WI so no host counter leaks.
                let is_read = (ex.syndrome & 1) != 0;
                let rt = ((ex.syndrome >> 5) & 0x1f) as u32;
                // Mask out Rt (bits 9:5) and Direction (bit 0).
                let sysreg = ex.syndrome & 0x003f_fc1e;
                const SYSREG_OSLSR_EL1: u64 = (2 << 20) | (4 << 17) | (1 << 10) | (1 << 1);
                const SYSREG_CNTHCTL_EL2: u64 = (3 << 20) | (4 << 14) | (14 << 10) | (1 << 1);
                const SYSREG_MDCR_EL2: u64 = (3 << 20) | (1 << 17) | (4 << 14) | (1 << 10) | (1 << 1);
                const SYSREG_MDCCINT_EL1: u64 = (2 << 20) | (2 << 1);
                if sysreg == SYSREG_CNTHCTL_EL2 && self.vm.el2_enabled() {
                    if is_read {
                        let val = self.vcpu.get_sys_reg(sys::HV_SYS_REG_CNTHCTL_EL2)?;
                        if rt < 31 {
                            self.vcpu.set_reg(rt, val)?;
                        }
                    } else {
                        let val = if rt < 31 { self.vcpu.get_reg(rt)? } else { 0 };
                        self.vcpu.set_sys_reg(sys::HV_SYS_REG_CNTHCTL_EL2, val)?;
                    }
                } else if sysreg == SYSREG_MDCR_EL2 && self.vm.el2_enabled() {
                    if is_read {
                        let val = self.vcpu.get_sys_reg(sys::HV_SYS_REG_MDCR_EL2)?;
                        if rt < 31 {
                            self.vcpu.set_reg(rt, val)?;
                        }
                    } else {
                        let val = if rt < 31 { self.vcpu.get_reg(rt)? } else { 0 };
                        let _ = self.vcpu.set_sys_reg(sys::HV_SYS_REG_MDCR_EL2, val);
                    }
                } else if sysreg == SYSREG_MDCCINT_EL1 {
                    if is_read {
                        let val = self.vcpu.get_sys_reg(sys::HV_SYS_REG_MDCCINT_EL1)?;
                        if rt < 31 {
                            self.vcpu.set_reg(rt, val)?;
                        }
                    } else {
                        let val = if rt < 31 { self.vcpu.get_reg(rt)? } else { 0 };
                        self.vcpu.set_sys_reg(sys::HV_SYS_REG_MDCCINT_EL1, val)?;
                    }
                } else if is_read && rt < 31 {
                    let val = if sysreg == SYSREG_OSLSR_EL1 { 0x8 } else { 0 };
                    self.vcpu.set_reg(rt, val)?;
                }
                self.advance_pc()?;
                Ok(ExitAction::Continue)
            }
            EC_WFX => {
                self.advance_pc()?;
                Ok(ExitAction::Continue)
            }
            EC_HW_BP_LOWER => {
                let pc = self.vcpu.get_reg(sys::HV_REG_PC)?;
                Ok(ExitAction::Debug(DebugStop::Breakpoint(pc)))
            }
            EC_BRK64 => {
                let pc = self.vcpu.get_reg(sys::HV_REG_PC)?;
                let ours = self.translate_active(pc)?.is_some_and(|(pa, _)| {
                    self.int3s.replaced.contains_key(&pa) && self.int3s.lifted != Some(pa)
                });
                if ours {
                    Ok(ExitAction::Debug(DebugStop::Breakpoint(pc)))
                } else {
                    self.reinject_brk_el1(ex.syndrome)?;
                    Ok(ExitAction::Continue)
                }
            }
            EC_WATCHPOINT_LOWER => {
                let far = ex.virtual_address;
                let traps = self.debugging.as_ref().map_or(&[][..], |d| &d.traps);
                let (address, hit_set) = match_watchpoints(far, traps)
                    .unwrap_or_else(|| (far, TrapSet::default()));
                // ARM64 watchpoints abort *before* the access commits; step the
                // watched instruction once with watchpoints suppressed so the
                // write lands in RAM and PC advances, matching x86 semantics.
                self.watching_step = Some((address, hit_set));
                self.apply_guest_debug()?;
                Ok(ExitAction::Continue)
            }
            EC_SW_STEP_LOWER => {
                if self.passing_breakpoint {
                    self.finish_pass_breakpoint()?;
                    if self
                        .debugging
                        .as_ref()
                        .is_some_and(|d| d.stepping == Stepping::Yes)
                    {
                        return Ok(ExitAction::Debug(DebugStop::Step));
                    }
                    return Ok(ExitAction::Continue);
                }
                if let Some((address, traps)) = self.watching_step.take() {
                    self.apply_guest_debug()?;
                    return Ok(ExitAction::Debug(DebugStop::Watchpoint { address, traps }));
                }
                if self
                    .debugging
                    .as_ref()
                    .is_some_and(|d| d.stepping == Stepping::Yes)
                {
                    return Ok(ExitAction::Debug(DebugStop::Step));
                }
                // Stray single-step: clear SS bits and continue.
                let mdscr = self.vcpu.get_sys_reg(sys::HV_SYS_REG_MDSCR_EL1)?;
                self.vcpu
                    .set_sys_reg(sys::HV_SYS_REG_MDSCR_EL1, mdscr & !MDSCR_SS)?;
                let cpsr = self.vcpu.get_reg(sys::HV_REG_CPSR)?;
                self.vcpu.set_reg(sys::HV_REG_CPSR, cpsr & !PSTATE_SS)?;
                Ok(ExitAction::Continue)
            }
            other => {
                let pc = self.vcpu.get_reg(sys::HV_REG_PC)?;
                bail!(
                    "unexpected ARM64 exception EC={other:#x} ESR={:#x} FAR={:#x} IPA={:#x} \
                     PC={pc:#x} at step {}",
                    ex.syndrome,
                    ex.virtual_address,
                    ex.physical_address,
                    self.dev.step
                );
            }
        }
    }

    fn advance_pc(&self) -> Result<()> {
        let pc = self.vcpu.get_reg(sys::HV_REG_PC)?;
        self.vcpu.set_reg(sys::HV_REG_PC, pc.wrapping_add(4))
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

    /// Maps `image` into the extras slot and refreshes the HVF stage-2 mapping.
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
        self.vm.unmap(EXTRAS_START, slot.len())?;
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
            let err = std::io::Error::last_os_error();
            // SAFETY: re-mapping the still-owned slot range.
            let _ = unsafe {
                self.vm.map(
                    slot.host_addr(),
                    EXTRAS_START,
                    slot.len(),
                    sys::HV_MEMORY_READ,
                )
            };
            bail!("mapping {}: {err}", image.display());
        }
        // SAFETY: `slot` outlives `self.vm` and is 16 KiB aligned.
        unsafe {
            self.vm.map(
                slot.host_addr(),
                EXTRAS_START,
                slot.len(),
                sys::HV_MEMORY_READ,
            )?;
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
                self.vm.set_gic_spi(VIRTIO_CONSOLE_SPI_INTID, true)?;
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
        self.irq_pending = true;
        if self.vm.gic_enabled() {
            self.vm.set_gic_spi(REWIND_GIC_SPI_INTID, true)?;
        }
        self.dev.idle = false;
        Ok(true)
    }
}

/// Validates and applies a complete set of `virtio-fs` DAX window mappings to
/// the HVF stage-2 page tables without clearing accumulated dirty bits. On any
/// mid-update failure, rolls back the coverage window to `prev_mappings`.
pub(crate) fn apply_hvf_dax_mappings(
    vm: &HvfVm,
    dirty: &mut DirtyTracker,
    cov: crate::coverage::CoverageInfo,
    ram_host_addr: u64,
    ram_len: usize,
    prev_mappings: &std::collections::BTreeMap<u64, crate::virtio_fs::DaxMapping>,
    mappings: &std::collections::BTreeMap<u64, crate::virtio_fs::DaxMapping>,
) -> Result<()> {
    let cov_size = u64::from(cov.size);
    let align = HOST_PAGE_SIZE as u64;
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

    let flags = if dirty.is_enabled() {
        sys::HV_MEMORY_READ | sys::HV_MEMORY_EXEC
    } else {
        sys::HV_MEMORY_READ | sys::HV_MEMORY_WRITE | sys::HV_MEMORY_EXEC
    };
    let new_segs = crate::virtio_fs::dax_segments_for(cov_size, mappings);

    let install = |segs: &[crate::virtio_fs::DaxSegment]| -> Result<()> {
        for seg in segs {
            let ipa_dst = cov
                .addr
                .checked_add(seg.moffset)
                .ok_or_else(|| anyhow::anyhow!("DAX IPA overflow"))?;
            let host_off = cov_off
                .checked_add(seg.foffset)
                .ok_or_else(|| anyhow::anyhow!("DAX host offset overflow"))?;
            let host_end = host_off
                .checked_add(seg.len)
                .ok_or_else(|| anyhow::anyhow!("DAX host end overflow"))?;
            if host_end > ram_len as u64 {
                bail!("DAX segment backing offset {host_off:#x}+{:#x} exceeds RAM", seg.len);
            }
            let host_src = ram_host_addr
                .checked_add(host_off)
                .ok_or_else(|| anyhow::anyhow!("DAX host pointer overflow"))?;
            let len = seg.len as usize;
            // SAFETY: `dev.ram` outlives `vm`, and `host_off + len <= ram_len`
            // was verified above against the live allocation.
            unsafe {
                vm.unmap(ipa_dst, len)?;
                vm.map(host_src, ipa_dst, len, flags)?;
            }
        }
        Ok(())
    };

    if let Err(err) = install(&new_segs) {
        // Roll back the entire coverage window to `prev_mappings` so a failed
        // unmap/map never leaves the guest with missing stage-2 translations.
        let prev_segs = crate::virtio_fs::dax_segments_for(cov_size, prev_mappings);
        // SAFETY: `cov` lies inside `dev.ram`, and `prev_mappings` was validated above.
        unsafe {
            let _ = vm.unmap(cov.addr, cov_size as usize);
            for seg in &prev_segs {
                let ipa_dst = cov.addr + seg.moffset;
                let host_src = ram_host_addr + cov_off + seg.foffset;
                let _ = vm.map(host_src, ipa_dst, seg.len as usize, flags);
            }
        }
        if dirty.is_enabled() {
            dirty.mark_ipa_protected(cov.addr, cov_size as usize);
        }
        return Err(err);
    }

    if dirty.is_enabled() {
        dirty.mark_ipa_protected(cov.addr, cov_size as usize);
    }
    Ok(())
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
    fn hvf_machine_dirty_log_and_state_roundtrip() {
        if crate::hvf::kvm::open().is_err() {
            eprintln!("skipped: Hypervisor.framework entitlement not present on test binary");
            return;
        }
        {
            let mut off = Machine::create(&test_config(), DirtyLog::Off).unwrap();
            let err = off.dirty_pages().unwrap_err();
            assert!(err.to_string().contains("without a dirty log"), "{err}");
            let (cpu, irqchips, devices) = off.state().unwrap();
            off.apply_state(&cpu, &irqchips, &devices).unwrap();
        }
        {
            let mut on = Machine::create(&test_config(), DirtyLog::On).unwrap();
            assert!(on.dirty_pages().unwrap().is_empty());
        }
    }

    #[test]
    fn hvf_executes_arm64_guest_dirty_fault_and_hypercalls() {
        if crate::hvf::kvm::open().is_err() {
            eprintln!("skipped: Hypervisor.framework entitlement not present on test binary");
            return;
        }
        let mut m = Machine::create(&test_config(), DirtyLog::On).unwrap();
        // Tiny ARM64 program at RAM_BASE + 0x20000 (128 KiB):
        //   movz x1, #0x4000, lsl #16      ; x1 = 0x4000_0000 (RAM_BASE)
        //   add  x1, x1, #1, lsl #12       ; x1 = 0x4000_1000 (page 1)
        //   movz x2, #0x1234
        //   str  x2, [x1]                  ; triggers stage-2 dirty write fault
        //   movz x0, #'A'
        //   hvc  #0x3f8                    ; HVC_SERIAL
        //   movz x0, #0
        //   hvc  #0x5f4                    ; HVC_EXIT (PowerOff)
        let code: [u32; 8] = [
            0xd2a8_0001,
            0x9140_0421,
            0xd282_4682,
            0xf900_0022,
            0xd280_0820,
            0xd400_0002 | (u32::from(HVC_SERIAL) << 5),
            0xd280_0000,
            0xd400_0002 | (u32::from(HVC_EXIT) << 5),
        ];
        let entry_off = 0x20000u64;
        for (i, insn) in code.iter().enumerate() {
            m.dev
                .ram
                .write(entry_off + (i * 4) as u64, &insn.to_le_bytes())
                .unwrap();
        }
        crate::hvf::cpu::setup_boot_vcpu(&m.vcpu, RAM_BASE + entry_off, 0).unwrap();
        m.dirty.arm_all(&m.vm).unwrap();

        struct Capture(Vec<u8>);
        impl Observer for Capture {
            fn serial(&mut self, _step: u64, byte: u8) {
                self.0.push(byte);
            }
        }
        let mut obs = Capture(Vec::new());
        let outcome = m.run(None, &mut obs).unwrap();
        assert_eq!(outcome, Outcome::Stopped(Stop::Guest(pv::GuestExit::PowerOff)));
        assert_eq!(obs.0, b"A");

        let mut written = [0u8; 8];
        m.dev.ram.read(0x1000, &mut written).unwrap();
        assert_eq!(u64::from_le_bytes(written), 0x1234);

        let dirty = m.dirty_pages().unwrap();
        assert!(dirty.contains(&1), "expected page 1 in dirty set: {dirty:?}");
    }

    #[test]
    fn hvf_executes_arm64_guest_mmio_transport() {
        if crate::hvf::kvm::open().is_err() {
            eprintln!("skipped: Hypervisor.framework entitlement not present on test binary");
            return;
        }
        let mut m = Machine::create(&test_config(), DirtyLog::Off).unwrap();
        // Same MMIO guest program as arm64 KVM test:
        //   movz x3, #0x0900, lsl #16      ; x3 = REWIND_MMIO_BASE
        //   movz x0, #'M'
        //   str  x0, [x3, #0x38]           ; MMIO_SERIAL (imm12 = 7)
        //   movz x0, #0
        //   str  x0, [x3, #0x20]           ; MMIO_EXIT (imm12 = 4, PowerOff)
        let code: [u32; 5] = [
            0xd2a1_2003,
            0xd280_09a0,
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
        crate::hvf::cpu::setup_boot_vcpu(&m.vcpu, RAM_BASE + entry_off, 0).unwrap();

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
            Outcome::Stopped(Stop::Guest(pv::GuestExit::PowerOff))
        );
        assert_eq!(obs.0, b"M");
    }

    #[test]
    fn hvf_hardware_and_software_debugging() {
        use crate::debug::{Access, DebugStop, Stepping, Trap};

        if crate::hvf::kvm::open().is_err() {
            eprintln!("skipped: Hypervisor.framework entitlement not present on test binary");
            return;
        }
        let mut m = Machine::create(&test_config(), DirtyLog::On).unwrap();
        // ARM64 program at RAM_BASE + 0x20000:
        //  +0x00: movz x1, #0x4000, lsl #16   ; x1 = RAM_BASE
        //  +0x04: add  x1, x1, #2, lsl #12    ; x1 = RAM_BASE + 0x2000 (watched addr)
        //  +0x08: movz x2, #0x55              ; <-- HW breakpoint
        //  +0x0c: str  x2, [x1]               ; <-- HW write watchpoint (writes 0x55)
        //  +0x10: movz x0, #'D'               ; <-- SW BRK #0 breakpoint
        //  +0x14: hvc  #0x3f8                 ; HVC_SERIAL
        //  +0x18: movz x0, #0
        //  +0x1c: hvc  #0x5f4                 ; HVC_EXIT (PowerOff)
        let code: [u32; 8] = [
            0xd2a8_0001,
            0x9140_0821,
            0xd280_0aa2,
            0xf900_0022,
            0xd280_0880,
            0xd400_0002 | (u32::from(HVC_SERIAL) << 5),
            0xd280_0000,
            0xd400_0002 | (u32::from(HVC_EXIT) << 5),
        ];
        let entry_off = 0x20000u64;
        let entry_pc = RAM_BASE + entry_off;
        for (i, insn) in code.iter().enumerate() {
            m.dev
                .ram
                .write(entry_off + (i * 4) as u64, &insn.to_le_bytes())
                .unwrap();
        }
        crate::hvf::cpu::setup_boot_vcpu(&m.vcpu, entry_pc, 0).unwrap();
        m.dirty.arm_all(&m.vm).unwrap();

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

        // 2. Hardware breakpoint at +0x08, hardware write watchpoint at RAM_BASE + 0x2000,
        //    and software BRK #0 breakpoint at +0x10.
        let watch_addr = RAM_BASE + 0x2000;
        let sw_bp_addr = entry_pc + 0x10;
        m.insert_int3(sw_bp_addr).unwrap();
        // Memory read must shadow BRK #0 and return original instruction bytes.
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

        // Pass the HW breakpoint and hit the HW write watchpoint (with write already committed!).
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

        // 3. Continue into software BRK #0 breakpoint at +0x10, then pass it and run to PowerOff.
        assert_eq!(
            m.run(None, &mut obs).unwrap(),
            Outcome::Debug(DebugStop::Breakpoint(sw_bp_addr))
        );
        m.pass_breakpoint().unwrap();
        assert_eq!(
            m.run(None, &mut obs).unwrap(),
            Outcome::Stopped(Stop::Guest(pv::GuestExit::PowerOff))
        );
        assert_eq!(obs.0, b"D");
    }

    #[test]
    fn hvf_nested_el2_and_gicv3_smoke_and_snapshot() {
        if crate::hvf::kvm::open().is_err() {
            eprintln!("skipped: Hypervisor.framework entitlement not present on test binary");
            return;
        }
        if !crate::hvf::el2_supported().unwrap_or(false) {
            eprintln!("skipped: Apple Silicon host does not support EL2 nested virtualization");
            return;
        }
        let mut cfg = test_config();
        cfg.nested_kvm = true;
        let mut m = Machine::create(&cfg, DirtyLog::Off).unwrap();
        assert!(m.vm.el2_enabled());
        assert!(m.vm.gic_layout().is_some());

        // Tiny EL2h guest program at RAM_BASE + 0x20000:
        //   mrs  x0, CurrentEL             ; 0xd5384240 -> expects 0x8 (EL2)
        //   lsr  x0, x0, #2                ; 0xd342fc00 -> x0 = 2
        //   add  x0, x0, #'0'              ; 0x9100c000 -> x0 = '2'
        //   movz x3, #0x0900, lsl #16      ; 0xd2a12003 -> REWIND_MMIO_BASE
        //   str  x0, [x3, #0x38]           ; 0xf9001c60 -> MMIO_SERIAL ('2')
        //   mrs  x1, id_aa64mmfr0_el1      ; 0xd5380701 -> check FEAT_ECV
        //   movz x0, #0                    ; 0xd2800000
        //   str  x0, [x3, #0x20]           ; 0xf9001060 -> MMIO_EXIT (PowerOff)
        let code: [u32; 8] = [
            0xd538_4240,
            0xd342_fc00,
            0x9100_c000,
            0xd2a1_2003,
            0xf900_1c60,
            0xd538_0701,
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
        crate::hvf::cpu::setup_boot_vcpu_with_options(
            &m.vcpu,
            RAM_BASE + entry_off,
            0,
            true,
            true,
        )
        .unwrap();

        // Verify full EL2 + GICv3 state capture & restore round-trip before running.
        let (cpu, irqchips, devices) = m.state().unwrap();
        assert!(!irqchips.is_empty(), "expected opaque HVF GICv3 state blob");
        assert!(!cpu.gic_icc_regs.is_empty(), "expected GIC ICC regs");
        assert!(!cpu.gic_ich_regs.is_empty(), "expected GIC ICH regs");
        m.apply_state(&cpu, &irqchips, &devices).unwrap();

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
            Outcome::Stopped(Stop::Guest(pv::GuestExit::PowerOff))
        );
        assert_eq!(obs.0, b"2", "guest must execute at CurrentEL == EL2");
        let mmfr0 = m.vcpu.get_reg(1).unwrap();
        let ecv = (mmfr0 >> 60) & 0xf;
        let can_set_ecv = m
            .vcpu
            .set_sys_reg(sys::HV_SYS_REG_ID_AA64MMFR0_EL1, mmfr0 | (2 << 60))
            .is_ok();
        let cnthctl_before = m.vcpu.get_sys_reg(sys::HV_SYS_REG_CNTHCTL_EL2).unwrap();
        let can_set_el1tvct = m
            .vcpu
            .set_sys_reg(
                sys::HV_SYS_REG_CNTHCTL_EL2,
                cnthctl_before | (1 << 13) | (1 << 14),
            )
            .is_ok();
        let cnthctl_after = m.vcpu.get_sys_reg(sys::HV_SYS_REG_CNTHCTL_EL2).unwrap();
        eprintln!(
            "HVF EL2+GICv3 verified! CurrentEL=EL2, ID_AA64MMFR0_EL1={mmfr0:#x} (ECV={ecv}, \
             can_set_ecv={can_set_ecv}), CNTHCTL_EL2={cnthctl_before:#x}->{cnthctl_after:#x} \
             (can_set_el1tvct={can_set_el1tvct}), GIC state blob={} bytes, GIC layout={:?}",
            irqchips[0].len(),
            m.vm.gic_layout()
        );

        // Hardware probe 2: test BOTH `mrs x0, cntpct_el0` (EL1PCTEN=0) and
        // `mrs x0, cntvct_el0` (EL1TVCT=1) after EL2 writes `cnthctl_el2` itself.
        let vbar_off = 0x22000u64;
        // EL2 sync handler at VBAR_EL2 + 0x400: print 'T', advance ELR_EL2 by 4, eret!
        let el2_handler: [u32; 9] = [
            0xd2a1_2003, // movz x3, #0x0900, lsl #16
            0xd280_0a80, // movz x0, #'T' (0x54)
            0xf900_1c60, // str  x0, [x3, #0x38] (MMIO_SERIAL)
            0xd53c_4024, // mrs  x4, elr_el2
            0x9100_1084, // add  x4, x4, #4
            0xd51c_4024, // msr  elr_el2, x4
            0xd280_0000, // movz x0, #0
            0xd69f_03e0, // eret
            0xd503_201f, // nop
        ];
        for (i, insn) in el2_handler.iter().enumerate() {
            m.dev
                .ram
                .write(vbar_off + 0x400 + (i * 4) as u64, &insn.to_le_bytes())
                .unwrap();
        }
        // EL1 code at RAM_BASE + 0x23000:
        //   print CurrentEL digit ('1' or '2'),
        //   print 'P', execute `mrs x10, cntpct_el0`,
        //   print 'V', execute `mrs x11, cntvct_el0`,
        //   print 'C', execute `mrs x12, cntv_ctl_el0`,
        //   exit!
        let el1_off = 0x23000u64;
        let el1_code: [u32; 16] = [
            0xd2a1_2003, // movz x3, #0x0900, lsl #16
            0xd538_4240, // mrs  x0, CurrentEL
            0xd342_fc00, // lsr  x0, x0, #2
            0x9100_c000, // add  x0, x0, #'0'
            0xf900_1c60, // str  x0, [x3, #0x38]
            0xd280_0a00, // movz x0, #'P'
            0xf900_1c60, // str  x0, [x3, #0x38]
            0xd53b_e02a, // mrs  x10, cntpct_el0
            0xd280_0ac0, // movz x0, #'V'
            0xf900_1c60, // str  x0, [x3, #0x38]
            0xd53b_e04b, // mrs  x11, cntvct_el0
            0xd280_0860, // movz x0, #'C'
            0xf900_1c60, // str  x0, [x3, #0x38]
            0xd53b_e32c, // mrs  x12, cntv_ctl_el0
            0xd280_0000, // movz x0, #0
            0xf900_1060, // str  x0, [x3, #0x20]
        ];
        for (i, insn) in el1_code.iter().enumerate() {
            m.dev
                .ram
                .write(el1_off + (i * 4) as u64, &insn.to_le_bytes())
                .unwrap();
        }
        // EL2 trampoline at RAM_BASE + 0x24000:
        //   set HCR_EL2 = (1<<31) | (1<<34) (RW | E2H) from inside EL2,
        //   write CNTHCTL_EL2 = (1<<13)|(1<<14), isb, eret.
        let tramp_off = 0x24000u64;
        let tramp_code: [u32; 8] = [
            0xd2b0_0000, // movz x0, #0x8000, lsl #16 (bit 31 = RW)
            0xf2c0_0080, // movk x0, #0x0004, lsl #32 (bit 34 = E2H)
            0xd51c_1100, // msr  hcr_el2, x0
            0xd503_3fdf, // isb
            0xd28c_0000, // movz x0, #0x6000 (EL1TVCT | EL1TVT; EL1PCTEN=0, EL1PCEN=0)
            0xd51c_e100, // msr  cnthctl_el2, x0
            0xd53c_e10d, // mrs  x13, cnthctl_el2
            0xd69f_03e0, // eret
        ];
        for (i, insn) in tramp_code.iter().enumerate() {
            m.dev
                .ram
                .write(tramp_off + (i * 4) as u64, &insn.to_le_bytes())
                .unwrap();
        }

        m.dev.stop = None;
        m.vcpu
            .set_sys_reg(sys::HV_SYS_REG_VBAR_EL2, RAM_BASE + vbar_off)
            .unwrap();
        // HCR_EL2: RW (bit 31) | E2H (bit 34)
        m.vcpu
            .set_sys_reg(sys::HV_SYS_REG_HCR_EL2, (1 << 31) | (1 << 34))
            .unwrap();
        m.vcpu
            .set_sys_reg(sys::HV_SYS_REG_ELR_EL2, RAM_BASE + el1_off)
            .unwrap();
        m.vcpu.set_sys_reg(sys::HV_SYS_REG_SPSR_EL2, 0x3c5).unwrap();
        m.vcpu.set_reg(sys::HV_REG_PC, RAM_BASE + tramp_off).unwrap();
        m.vcpu.set_reg(sys::HV_REG_CPSR, 0x3c9).unwrap();

        let mut obs2 = Capture(Vec::new());
        let outcome2 = m.run(None, &mut obs2).unwrap();
        let esr_el2 = m.vcpu.get_sys_reg(sys::HV_SYS_REG_ESR_EL2).unwrap();
        let hcr_el2 = m.vcpu.get_sys_reg(sys::HV_SYS_REG_HCR_EL2).unwrap();
        let cnthctl_in_el2 = m.vcpu.get_reg(13).unwrap();
        let x10 = m.vcpu.get_reg(10).unwrap();
        let x11 = m.vcpu.get_reg(11).unwrap();
        eprintln!(
            "Timer trap probe: outcome={outcome2:?}, serial={:?}, HCR_EL2={hcr_el2:#x}, \
             CNTHCTL_EL2(in-EL2)={cnthctl_in_el2:#x}, ESR_EL2={esr_el2:#x}, cntpct={x10:#x}, cntvct={x11:#x}",
            String::from_utf8_lossy(&obs2.0)
        );
        assert_eq!(
            outcome2,
            Outcome::Stopped(Stop::Guest(pv::GuestExit::PowerOff))
        );
        assert_eq!(
            obs2.0, b"1PTVC",
            "expected EL1 execution and hardware trap of CNTPCT_EL0 to EL2"
        );
        assert_eq!(cnthctl_in_el2, 0x6000);
        assert_eq!(x10, 0);
    }

    #[test]
    fn hvf_deliver_vsock_response_wakes_idle_machine() {
        if crate::hvf::kvm::open().is_err() {
            eprintln!("skipped: Hypervisor.framework entitlement not present on test binary");
            return;
        }
        let mut cfg = test_config();
        cfg.coverage = true;
        cfg.virtio_devices = true;
        let mut m = Machine::create(&cfg, DirtyLog::Off).unwrap();
        let vsock = m.virtio_vsock.as_mut().expect("GICv3 machine has virtio-vsock");

        // Configure RX (0) and TX (1) queues in guest RAM and open a connection.
        let desc = RAM_BASE + 0x10_0000;
        let avail = RAM_BASE + 0x11_0000;
        let used = RAM_BASE + 0x12_0000;
        let tx_desc = RAM_BASE + 0x13_0000;
        let tx_avail = RAM_BASE + 0x14_0000;
        let tx_used = RAM_BASE + 0x15_0000;
        let rx_buf = RAM_BASE + 0x16_0000;
        let tx_buf = RAM_BASE + 0x17_0000;

        for (qsel, d, a, u) in [(0u64, desc, avail, used), (1u64, tx_desc, tx_avail, tx_used)] {
            vsock.write(0x030, qsel, 0, RAM_BASE, &mut m.dev.ram).unwrap();
            vsock.write(0x038, 8, 0, RAM_BASE, &mut m.dev.ram).unwrap();
            vsock.write(0x080, d & 0xffff_ffff, 0, RAM_BASE, &mut m.dev.ram).unwrap();
            vsock.write(0x084, d >> 32, 0, RAM_BASE, &mut m.dev.ram).unwrap();
            vsock.write(0x090, a & 0xffff_ffff, 0, RAM_BASE, &mut m.dev.ram).unwrap();
            vsock.write(0x094, a >> 32, 0, RAM_BASE, &mut m.dev.ram).unwrap();
            vsock.write(0x0a0, u & 0xffff_ffff, 0, RAM_BASE, &mut m.dev.ram).unwrap();
            vsock.write(0x0a4, u >> 32, 0, RAM_BASE, &mut m.dev.ram).unwrap();
            vsock.write(0x044, 1, 0, RAM_BASE, &mut m.dev.ram).unwrap();
        }
        // Post 4 RX descriptors so RESPONSE + RW + SHUTDOWN fit.
        for i in 0u64..4 {
            let mut d = [0u8; 16];
            d[0..8].copy_from_slice(&(rx_buf + i * 4096).to_le_bytes());
            d[8..12].copy_from_slice(&4096u32.to_le_bytes());
            d[12..14].copy_from_slice(&2u16.to_le_bytes()); // WRITE
            m.dev.ram.write((desc - RAM_BASE) + i * 16, &d).unwrap();
            m.dev.ram.write((avail - RAM_BASE) + 4 + i * 2, &(i as u16).to_le_bytes()).unwrap();
        }
        m.dev.ram.write((avail - RAM_BASE) + 2, &4u16.to_le_bytes()).unwrap();

        // Send VSOCK_OP_REQUEST + HTTP GET on TX queue.
        let mut req_pkt = [0u8; 44];
        req_pkt[0..8].copy_from_slice(&3u64.to_le_bytes()); // src_cid
        req_pkt[8..16].copy_from_slice(&2u64.to_le_bytes()); // dst_cid
        req_pkt[16..20].copy_from_slice(&1234u32.to_le_bytes()); // src_port
        req_pkt[20..24].copy_from_slice(&80u32.to_le_bytes()); // dst_port
        req_pkt[28..30].copy_from_slice(&1u16.to_le_bytes()); // STREAM
        req_pkt[30..32].copy_from_slice(&1u16.to_le_bytes()); // OP_REQUEST
        req_pkt[36..40].copy_from_slice(&65536u32.to_le_bytes()); // buf_alloc
        m.dev.ram.write(tx_buf - RAM_BASE, &req_pkt).unwrap();
        let mut d0 = [0u8; 16];
        d0[0..8].copy_from_slice(&tx_buf.to_le_bytes());
        d0[8..12].copy_from_slice(&44u32.to_le_bytes());
        m.dev.ram.write(tx_desc - RAM_BASE, &d0).unwrap();
        m.dev.ram.write((tx_avail - RAM_BASE) + 4, &0u16.to_le_bytes()).unwrap();
        m.dev.ram.write((tx_avail - RAM_BASE) + 2, &1u16.to_le_bytes()).unwrap();
        vsock.write(0x050, 1, 100, RAM_BASE, &mut m.dev.ram).unwrap();

        let http = b"GET /barrier/go HTTP/1.1\r\nHost: rewind\r\n\r\n";
        let mut rw_pkt = vec![0u8; 44 + http.len()];
        rw_pkt[0..8].copy_from_slice(&3u64.to_le_bytes());
        rw_pkt[8..16].copy_from_slice(&2u64.to_le_bytes());
        rw_pkt[16..20].copy_from_slice(&1234u32.to_le_bytes());
        rw_pkt[20..24].copy_from_slice(&80u32.to_le_bytes());
        rw_pkt[24..28].copy_from_slice(&(http.len() as u32).to_le_bytes());
        rw_pkt[28..30].copy_from_slice(&1u16.to_le_bytes());
        rw_pkt[30..32].copy_from_slice(&5u16.to_le_bytes()); // OP_RW
        rw_pkt[36..40].copy_from_slice(&65536u32.to_le_bytes());
        rw_pkt[44..].copy_from_slice(http);
        m.dev.ram.write(tx_buf - RAM_BASE + 0x1000, &rw_pkt).unwrap();
        let mut d1 = [0u8; 16];
        d1[0..8].copy_from_slice(&(tx_buf + 0x1000).to_le_bytes());
        d1[8..12].copy_from_slice(&(rw_pkt.len() as u32).to_le_bytes());
        m.dev.ram.write(tx_desc - RAM_BASE + 16, &d1).unwrap();
        m.dev.ram.write((tx_avail - RAM_BASE) + 6, &1u16.to_le_bytes()).unwrap();
        m.dev.ram.write((tx_avail - RAM_BASE) + 2, &2u16.to_le_bytes()).unwrap();
        vsock.write(0x050, 1, 200, RAM_BASE, &mut m.dev.ram).unwrap();

        let reqs = m.take_vsock_requests();
        assert_eq!(reqs.len(), 1);
        let conn_id = reqs[0].1;

        // Guest goes idle waiting for the barrier reply with no armed timer.
        m.dev.idle = true;
        m.deliver_vsock_response(conn_id, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec())
            .unwrap();
        assert!(
            !m.is_idle(),
            "deliver_vsock_response must clear dev.idle to wake a barrier-waiting node"
        );
    }

    #[test]
    fn hvf_dax_remap_preserves_dirty_pages_tracks_canonical_backing_and_restores() {
        if crate::hvf::kvm::open().is_err() {
            eprintln!("skipped: Hypervisor.framework entitlement not present on test binary");
            return;
        }
        let mut cfg = test_config();
        cfg.coverage = true;
        cfg.virtio_devices = true;
        let mut m = Machine::create(&cfg, DirtyLog::On).unwrap();
        let cov = m.dev.cov_region.expect("coverage region present");
        let cov_off = (cov.addr - RAM_BASE) as usize;
        let unrelated_off = 0x18_0000usize; // 16 KiB aligned
        let unrelated_gpa = RAM_BASE + unrelated_off as u64;

        // Pre-configure VirtIO-FS queue 1 with a FUSE_SETUPMAPPING request that
        // maps foffset=2 MiB, len=2 MiB -> moffset=0.
        let desc = RAM_BASE + 0x10_0000;
        let avail = RAM_BASE + 0x11_0000;
        let used = RAM_BASE + 0x12_0000;
        let req_gpa = RAM_BASE + 0x13_0000;
        let resp_gpa = RAM_BASE + 0x14_0000;
        {
            let vfs = m.virtio_fs.as_mut().unwrap();
            vfs.write(0x030, 1, RAM_BASE, &mut m.dev.ram).unwrap();
            vfs.write(0x038, 16, RAM_BASE, &mut m.dev.ram).unwrap();
            vfs.write(0x080, desc & 0xffff_ffff, RAM_BASE, &mut m.dev.ram).unwrap();
            vfs.write(0x084, desc >> 32, RAM_BASE, &mut m.dev.ram).unwrap();
            vfs.write(0x090, avail & 0xffff_ffff, RAM_BASE, &mut m.dev.ram).unwrap();
            vfs.write(0x094, avail >> 32, RAM_BASE, &mut m.dev.ram).unwrap();
            vfs.write(0x0a0, used & 0xffff_ffff, RAM_BASE, &mut m.dev.ram).unwrap();
            vfs.write(0x0a4, used >> 32, RAM_BASE, &mut m.dev.ram).unwrap();
            vfs.write(0x044, 1, RAM_BASE, &mut m.dev.ram).unwrap();
        }
        let mut req = vec![0u8; 80];
        req[0..4].copy_from_slice(&80u32.to_le_bytes());
        req[4..8].copy_from_slice(&48u32.to_le_bytes()); // FUSE_SETUPMAPPING
        req[8..16].copy_from_slice(&1u64.to_le_bytes());
        req[16..24].copy_from_slice(&2u64.to_le_bytes()); // FUSE_COV_ID
        req[48..56].copy_from_slice(&(2u64 << 20).to_le_bytes()); // foffset = 2 MiB
        req[56..64].copy_from_slice(&(2u64 << 20).to_le_bytes()); // len = 2 MiB
        req[72..80].copy_from_slice(&0u64.to_le_bytes()); // moffset = 0
        m.dev.ram.write(req_gpa - RAM_BASE, &req).unwrap();
        let mut d0 = [0u8; 16];
        d0[0..8].copy_from_slice(&req_gpa.to_le_bytes());
        d0[8..12].copy_from_slice(&80u32.to_le_bytes());
        d0[12..14].copy_from_slice(&1u16.to_le_bytes()); // NEXT
        d0[14..16].copy_from_slice(&1u16.to_le_bytes());
        m.dev.ram.write(desc - RAM_BASE, &d0).unwrap();
        let mut d1 = [0u8; 16];
        d1[0..8].copy_from_slice(&resp_gpa.to_le_bytes());
        d1[8..12].copy_from_slice(&64u32.to_le_bytes());
        d1[12..14].copy_from_slice(&2u16.to_le_bytes()); // WRITE
        m.dev.ram.write(desc - RAM_BASE + 16, &d1).unwrap();
        m.dev.ram.write(avail - RAM_BASE + 4, &0u16.to_le_bytes()).unwrap();
        m.dev.ram.write(avail - RAM_BASE + 2, &1u16.to_le_bytes()).unwrap();

        // Guest program:
        //  1) str x10, [x1]       (dirty unrelated_gpa)
        //  2) str w11, [x2, #0x50] (kick VirtIO-FS queue 1 -> DAX remap 2MiB -> 0)
        //  3) str x12, [x3]       (write through alias at cov_addr + 0 -> backing 2MiB)
        //  4) str xzr, [x4, #0x20] (MMIO_EXIT PowerOff)
        let entry_off = 0x20000u64;
        let code: [u32; 4] = [
            0xf900_002a, // str x10, [x1]
            0xb900_504b, // str w11, [x2, #0x50]
            0xf900_006c, // str x12, [x3]
            0xf900_109f, // str xzr, [x4, #0x20]
        ];
        for (i, insn) in code.iter().enumerate() {
            m.dev.ram.write(entry_off + (i * 4) as u64, &insn.to_le_bytes()).unwrap();
        }
        crate::hvf::cpu::setup_boot_vcpu(&m.vcpu, RAM_BASE + entry_off, 0).unwrap();
        m.vcpu.set_reg(1, unrelated_gpa).unwrap();
        m.vcpu.set_reg(2, VIRTIO_FS_MMIO_BASE).unwrap();
        m.vcpu.set_reg(3, cov.addr).unwrap();
        m.vcpu.set_reg(4, REWIND_MMIO_BASE).unwrap();
        m.vcpu.set_reg(10, 0x1122_3344_5566_7788).unwrap();
        m.vcpu.set_reg(11, 1).unwrap(); // queue 1
        m.vcpu.set_reg(12, 0xCAFE_BABE_DEAD_BEEF).unwrap();

        // Capture pre-remap state for restore test below.
        let (pre_cpu, pre_irqchips, pre_dev) = m.state().unwrap();

        // Arm dirty tracking before running.
        m.dirty.arm_all(&m.vm).unwrap();

        struct Noop;
        impl Observer for Noop {}
        let outcome = m.run(None, &mut Noop).unwrap();
        assert_eq!(outcome, Outcome::Stopped(Stop::Guest(pv::GuestExit::PowerOff)));

        // Alias write must have landed in backing offset `cov_off + 2 MiB`, NOT `cov_off + 0`.
        let backing_val = u64::from_le_bytes(
            m.dev.ram.as_slice()[cov_off + (2 << 20)..cov_off + (2 << 20) + 8]
                .try_into()
                .unwrap(),
        );
        assert_eq!(backing_val, 0xCAFE_BABE_DEAD_BEEF);

        let dirty_pages = m.dirty.drain(&m.vm, m.dev.ram.len()).unwrap();
        let unrelated_page = unrelated_off / PAGE_SIZE;
        let canonical_backing_page = (cov_off + (2 << 20)) / PAGE_SIZE;
        assert!(
            dirty_pages.contains(&unrelated_page),
            "DAX remap must NOT clear unrelated dirty page {unrelated_page}"
        );
        assert!(
            dirty_pages.contains(&canonical_backing_page),
            "alias write at cov_addr+0 must mark canonical backing page {canonical_backing_page} dirty"
        );

        // Restoring pre-remap state must tear down the alias so guest loads from
        // cov_addr+0 read backing offset 0 (0) instead of backing offset 2 MiB.
        m.apply_state(&pre_cpu, &pre_irqchips, &pre_dev).unwrap();
        let read_entry = 0x24000u64;
        let read_code: [u32; 2] = [
            0xf940_0065, // ldr x5, [x3]
            0xf900_109f, // str xzr, [x4, #0x20]
        ];
        for (i, insn) in read_code.iter().enumerate() {
            m.dev.ram.write(read_entry + (i * 4) as u64, &insn.to_le_bytes()).unwrap();
        }
        m.vcpu.set_reg(sys::HV_REG_PC, RAM_BASE + read_entry).unwrap();
        m.vcpu.set_reg(3, cov.addr).unwrap();
        m.vcpu.set_reg(4, REWIND_MMIO_BASE).unwrap();
        m.vcpu.set_reg(5, 0xFFFF).unwrap();
        m.dev.stop = None;
        let out2 = m.run(None, &mut Noop).unwrap();
        assert_eq!(out2, Outcome::Stopped(Stop::Guest(pv::GuestExit::PowerOff)));
        assert_eq!(
            m.vcpu.get_reg(5).unwrap(),
            0,
            "restoring pre-remap snapshot must uninstall the non-identity DAX alias"
        );
    }

    #[test]
    fn hvf_cold_restore_gicv3_sets_mpidr_and_none_virtio_resets_live() {
        if crate::hvf::kvm::open().is_err() {
            eprintln!("skipped: Hypervisor.framework entitlement not present on test binary");
            return;
        }
        let mut cfg = test_config();
        cfg.coverage = true; // enables GICv3 without nested_kvm
        cfg.virtio_devices = true;

        // Boot-like create & capture a full keyframe.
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
        let mut pages = TestPages::default();
        let kf = {
            let mut m = Machine::create(&cfg, DirtyLog::On).unwrap();
            assert!(m.vm.gic_enabled() && !m.vm.el2_enabled());
            crate::hvf::cpu::setup_boot_vcpu(&m.vcpu, RAM_BASE + 0x20000, 0).unwrap();
            m.vcpu.set_sys_reg(sys::HV_SYS_REG_MPIDR_EL1, 0x8000_0000).unwrap();
            m.dirty.arm_all(&m.vm).unwrap();
            m.keyframe(&mut pages, None).unwrap()
        };

        // Cold restore must configure MPIDR_EL1 and ID_AA64PFR0_EL1.GIC for GICv3.
        let mut restored = Machine::restore(&cfg, std::slice::from_ref(&kf), &pages, &[], DirtyLog::Off).unwrap();
        let mpidr = restored.vcpu.get_sys_reg(sys::HV_SYS_REG_MPIDR_EL1).unwrap();
        let pfr0 = restored.vcpu.get_sys_reg(sys::HV_SYS_REG_ID_AA64PFR0_EL1).unwrap();
        assert_eq!(mpidr, 0x8000_0000, "cold restore with GICv3 must set MPIDR_EL1");
        assert!(
            ((pfr0 >> 24) & 0xf) >= 1,
            "cold restore with GICv3 must advertise ID_AA64PFR0_EL1.GIC (got {pfr0:#x})"
        );

        // Mutate live virtio_fs status, then apply_state with virtio_fs = None:
        // live virtio_fs must be reset, not retain stale status.
        restored
            .virtio_fs
            .as_mut()
            .unwrap()
            .write(0x070, 0x0f, RAM_BASE, &mut restored.dev.ram)
            .unwrap();
        assert_eq!(restored.virtio_fs.as_ref().unwrap().read(0x070, 4), 0x0f);
        let mut dev_none = kf.devices.clone();
        dev_none.virtio.fs = None;
        restored.apply_state(&kf.cpu, &kf.irqchips, &dev_none).unwrap();
        assert_eq!(
            restored.virtio_fs.as_ref().unwrap().read(0x070, 4),
            0,
            "apply_state with virtio_fs=None must reset live VirtioFs instead of leaving stale state"
        );

        // Corrupt VirtioFs snapshot (mismatched cov_addr / out-of-bounds DAX)
        // must fail closed BEFORE calling hv_vm_map and leave live VM intact.
        let mut dev_bad = kf.devices.clone();
        dev_bad.virtio.fs = Some(crate::virtio_fs::VirtioFs::new(
            restored.dev.cov_region.unwrap().addr + 0x1_0000,
            u64::from(restored.dev.cov_region.unwrap().size),
        ));
        assert!(
            restored.apply_state(&kf.cpu, &kf.irqchips, &dev_bad).is_err(),
            "apply_state must reject VirtioFs with mismatched cov_addr"
        );
        // Live VM remains usable after rejected restore.
        let _ = restored.vcpu.get_sys_reg(sys::HV_SYS_REG_MPIDR_EL1).unwrap();
    }

    #[test]
    fn hvf_determinism_masks_id_regs_and_keeps_cntkctl_zero_after_exec() {
        if crate::hvf::kvm::open().is_err() {
            eprintln!("skipped: Hypervisor.framework entitlement not present on test binary");
            return;
        }
        let mut cfg = test_config();
        cfg.virtio_devices = true;
        {
            let m = Machine::create(&cfg, DirtyLog::Off).unwrap();
            crate::hvf::cpu::setup_boot_vcpu(&m.vcpu, RAM_BASE + 0x20000, 0).unwrap();
            let dfr0 = m.vcpu.get_sys_reg(sys::HV_SYS_REG_ID_AA64DFR0_EL1).unwrap();
            let isar0 = m.vcpu.get_sys_reg(sys::HV_SYS_REG_ID_AA64ISAR0_EL1).unwrap();
            assert_eq!((dfr0 >> 8) & 0xf, 0, "ID_AA64DFR0_EL1.PMUVer must be masked");
            assert_eq!((isar0 >> 60) & 0xf, 0, "ID_AA64ISAR0_EL1.RNDR must be masked");
            if let Ok(isar2) = m.vcpu.get_sys_reg(sys::HV_SYS_REG_ID_AA64ISAR2_EL1) {
                assert_eq!(isar2 & 0xf, 0, "ID_AA64ISAR2_EL1.WFxT must be masked");
            }
        }

        // Verify that booting Linux and exec'ing /init never re-enables
        // CNTKCTL_EL1.EL0VCTEN (0x2), so EL0 CNTVCT_EL0 / CNTVCTSS_EL0 reads
        // always trap into EL1 and return Rewind's deterministic virtual clock.
        let kernel = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/hvf-test-artifacts/Image");
        let initrd = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/hvf-test-artifacts/initrd");
        if kernel.exists() && initrd.exists() {
            struct InitExecObs {
                saw_init_exec: bool,
                saw_user_mark: bool,
            }
            impl Observer for InitExecObs {
                fn record(&mut self, step: u64, record: &[u8]) {
                    if let Ok(ev) = rewind_trace::Event::decode(step, record) {
                        match ev.kind {
                            rewind_trace::EventKind::Exec { filename, .. }
                                if filename == "/init" =>
                            {
                                self.saw_init_exec = true;
                            }
                            rewind_trace::EventKind::Mark { .. } => {
                                self.saw_user_mark = true;
                            }
                            _ => {}
                        }
                    }
                }
            }
            let mut kcfg = test_config();
            kcfg.mem_bytes = 256 << 20;
            kcfg.virtio_devices = true;
            kcfg.kernel = kernel;
            kcfg.initrd = std::fs::read(&initrd).unwrap();
            kcfg.cmdline = "nolapic_timer lpj=1000000 panic=-1 rdinit=/init loglevel=3 mitigations=off rewind.cpus=1".into();
            let mut m = Machine::boot(&kcfg, DirtyLog::Off).unwrap();
            let mut obs = InitExecObs {
                saw_init_exec: false,
                saw_user_mark: false,
            };
            let outcome = m.run(Some(2000), &mut obs).unwrap();
            assert!(
                obs.saw_init_exec || obs.saw_user_mark,
                "expected Linux guest to emit an /init exec or userspace mark before checking CNTKCTL_EL1 (step={}, outcome={outcome:?})",
                m.dev.step
            );
            let cntkctl = m.vcpu.get_sys_reg(sys::HV_SYS_REG_CNTKCTL_EL1).unwrap();
            assert_eq!(
                cntkctl, 0,
                "CNTKCTL_EL1 must remain 0 after Linux execve(/init) so EL0 CNTVCT_EL0 traps (got {cntkctl:#x})"
            );
        }
    }

    #[test]
    fn hvf_interrupter_and_deadline_break_exit_free_guest_loop() {
        if crate::hvf::kvm::open().is_err() {
            eprintln!("skipped: Hypervisor.framework entitlement not present on test binary");
            return;
        }
        struct NullObs;
        impl Observer for NullObs {}

        let mut cfg = test_config();
        cfg.virtio_devices = true;
        // Raw AArch64 tight infinite loop: `b .` (0x1400_0000), zero VM exits.
        let loop_gpa = RAM_BASE + 0x2_0000;
        let loop_insn = 0x1400_0000u32.to_le_bytes();

        // 1. Deadline watchdog breaks out of hv_vcpu_run with Stop::TimedOut.
        {
            let mut m = Machine::create(&cfg, DirtyLog::Off).unwrap();
            m.dev.ram.write(loop_gpa - RAM_BASE, &loop_insn).unwrap();
            crate::hvf::cpu::setup_boot_vcpu(&m.vcpu, loop_gpa, 0).unwrap();
            let started = std::time::Instant::now();
            m.set_deadline(Some(started + std::time::Duration::from_millis(60)));
            let mut obs = NullObs;
            let outcome = m.run(None, &mut obs).unwrap();
            let elapsed = started.elapsed();
            assert!(
                matches!(outcome, Outcome::Stopped(Stop::TimedOut(_))),
                "expected deadline to break exit-free HVF loop with Stop::TimedOut, got {outcome:?}"
            );
            assert!(
                elapsed < std::time::Duration::from_secs(2),
                "deadline took too long to exit HVF loop: {elapsed:?}"
            );
        }

        // 2. External Interrupter::interrupt() breaks out of hv_vcpu_run with Outcome::Interrupted.
        {
            let mut m = Machine::create(&cfg, DirtyLog::Off).unwrap();
            m.dev.ram.write(loop_gpa - RAM_BASE, &loop_insn).unwrap();
            crate::hvf::cpu::setup_boot_vcpu(&m.vcpu, loop_gpa, 0).unwrap();
            let intr = m.interrupter();
            let started = std::time::Instant::now();
            let kicker = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                for _ in 0..20 {
                    intr.interrupt();
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            });
            let mut obs = NullObs;
            let outcome = m.run(None, &mut obs).unwrap();
            let elapsed = started.elapsed();
            let _ = kicker.join();
            assert_eq!(
                outcome,
                Outcome::Interrupted,
                "expected Interrupter to break exit-free HVF loop with Outcome::Interrupted"
            );
            assert!(
                elapsed < std::time::Duration::from_secs(2),
                "Interrupter took too long to exit HVF loop: {elapsed:?}"
            );
        }
    }

    /// Rewinding or restoring an ARM64 HVF guest in place reuses the same VMID
    /// and vCPU. If the guest remaps a virtual page to a second frame, drains
    /// dirty tracking, repopulates the Stage-1 TLB with pure reads, and is
    /// then rewound or restored in place, it must observe the original frame
    /// rather than stale Stage-1 TLB entries.
    #[test]
    fn hvf_in_place_rewind_and_restore_flush_stale_tlb_entries() {
        if crate::hvf::kvm::open().is_err() {
            eprintln!("skipped: Hypervisor.framework entitlement not present on test binary");
            return;
        }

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

        // 4 KiB granule, 39-bit VA (T0SZ=25 -> 3 levels L1..L3), 36-bit IPS.
        const MAIR_VAL: u64 = 0x0000_0000_0000_ff00; // Attr0=Device-nGnRnE, Attr1=Normal WBWA
        const TCR_VAL: u64 = 25 | (1 << 8) | (1 << 10) | (3 << 12) | (1 << 23) | (1 << 32);
        const SCTLR_MMU_ON: u64 = 0x30c5_0830 | (1 << 0) | (1 << 2) | (1 << 12);
        const PTE_GLOBAL_ATTRS: u64 = (1 << 10) | (3 << 8) | (1 << 2) | 0x3;
        const PTE_NONGLOBAL_ATTRS: u64 = (1 << 11) | PTE_GLOBAL_ATTRS;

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

        let cfg = test_config();
        let mut m = Machine::create(&cfg, DirtyLog::On).unwrap();

        let l1_gpa = RAM_BASE + L1_OFF;
        let l2_gpa = RAM_BASE + L2_OFF;
        let l3_gpa = RAM_BASE + L3_OFF;
        let frame_a_gpa = RAM_BASE + FRAME_A_OFF;
        let frame_b_gpa = RAM_BASE + FRAME_B_OFF;

        // L1[0]: 1 GiB Device block covering REWIND_MMIO_BASE (0x0900_0000).
        // L1[1]: table -> L2 covering RAM_BASE (0x4000_0000..0x8000_0000).
        m.dev.ram.write(L1_OFF, &((1u64 << 10) | 0x1).to_le_bytes()).unwrap();
        m.dev.ram.write(L1_OFF + 8, &(l2_gpa | 0x3).to_le_bytes()).unwrap();
        // L2[0]: 2 MiB Normal WBWA identity block covering code + page tables.
        // L2[1]: table -> L3 covering VA_GLOBAL & VA_NONGLOBAL.
        let l2_0 = RAM_BASE | (1 << 10) | (3 << 8) | (1 << 2) | 0x1;
        m.dev.ram.write(L2_OFF, &l2_0.to_le_bytes()).unwrap();
        m.dev.ram.write(L2_OFF + 8, &(l3_gpa | 0x3).to_le_bytes()).unwrap();
        // L3[0] & L3[1]: map VA_GLOBAL (nG=0) and VA_NONGLOBAL (nG=1) -> FRAME_A.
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
            // Phase 1 (step 1): prime TLB with FRAME_A, write MMIO_TIMER.
            0xf940_0028, // ldr x8, [x1]
            0xf940_0049, // ldr x9, [x2]
            0xf900_089f, // str xzr, [x4, #0x10]
            // Phase 2 (step 2): probe read right after cp1/kf1.
            0xf940_0028, // ldr x8, [x1]
            0xf940_0049, // ldr x9, [x2]
            0xf900_089f, // str xzr, [x4, #0x10]
            // Phase 3 (step 3): remap L3[0..2] -> FRAME_B, tlbi vmalle1, read -> x10/x11.
            0xf900_0065, // str x5, [x3]
            0xf900_0466, // str x6, [x3, #8]
            0xd503_3a9f, // dsb ishst
            0xd508_871f, // tlbi vmalle1
            0xd503_3b9f, // dsb ish
            0xd503_3fdf, // isb
            0xf940_002a, // ldr x10, [x1]
            0xf940_004b, // ldr x11, [x2]
            0xf900_089f, // str xzr, [x4, #0x10]
            // Phase 4 (step 4): pure reads refill TLB with FRAME_B (0 dirty writes).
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

        crate::hvf::cpu::setup_boot_vcpu(&m.vcpu, RAM_BASE + CODE_OFF, 0).unwrap();
        m.vcpu.set_sys_reg(sys::HV_SYS_REG_MAIR_EL1, MAIR_VAL).unwrap();
        m.vcpu.set_sys_reg(sys::HV_SYS_REG_TCR_EL1, TCR_VAL).unwrap();
        m.vcpu.set_sys_reg(sys::HV_SYS_REG_TTBR0_EL1, l1_gpa).unwrap();
        m.vcpu.set_sys_reg(sys::HV_SYS_REG_TTBR1_EL1, 0).unwrap();
        m.vcpu
            .set_sys_reg(sys::HV_SYS_REG_SCTLR_EL1, SCTLR_MMU_ON)
            .unwrap();
        m.vcpu.set_reg(1, VA_GLOBAL).unwrap();
        m.vcpu.set_reg(2, VA_NONGLOBAL).unwrap();
        m.vcpu.set_reg(3, l3_gpa).unwrap();
        m.vcpu.set_reg(4, REWIND_MMIO_BASE).unwrap();
        m.vcpu.set_reg(5, frame_b_gpa | PTE_GLOBAL_ATTRS).unwrap();
        m.vcpu.set_reg(6, frame_b_gpa | PTE_NONGLOBAL_ATTRS).unwrap();

        m.dirty.arm_all(&m.vm).unwrap();

        // Step 1: capture full keyframe kf1 while mapped to FRAME_A, then
        // restore a fresh VM from kf1 so both in-place checkpoint rewind and
        // in-place keyframe restore can be exercised on Origin::Restored.
        assert_eq!(m.run(Some(1), &mut Noop).unwrap(), Outcome::Paused);
        let mut pages = TestPages::default();
        let kf1 = m.keyframe(&mut pages, None).unwrap();
        drop(m);

        let mut m =
            Machine::restore(&cfg, std::slice::from_ref(&kf1), &pages, &[], DirtyLog::On).unwrap();
        let cp1 = m.checkpoint().unwrap();

        // Step 2 baseline: reads FRAME_A.
        assert_eq!(m.run(Some(2), &mut Noop).unwrap(), Outcome::Paused);
        assert_eq!(
            (m.vcpu.get_reg(8).unwrap(), m.vcpu.get_reg(9).unwrap()),
            (VAL_A, VAL_A)
        );

        // Step 3: remap to FRAME_B; take cp_mid to drain dirty tracking.
        assert_eq!(m.run(Some(3), &mut Noop).unwrap(), Outcome::Paused);
        assert_eq!(
            (m.vcpu.get_reg(10).unwrap(), m.vcpu.get_reg(11).unwrap()),
            (VAL_B, VAL_B)
        );
        let _cp_mid = m.checkpoint().unwrap();

        // Step 4: pure reads refill Stage-1 TLB with FRAME_B with 0 dirty writes.
        assert_eq!(m.run(Some(4), &mut Noop).unwrap(), Outcome::Paused);
        assert_eq!(
            (m.vcpu.get_reg(12).unwrap(), m.vcpu.get_reg(13).unwrap()),
            (VAL_B, VAL_B)
        );

        // 1. In-place checkpoint rewind from step 4 -> step 1 must flush stale TLB.
        m.rewind(cp1, &pages).unwrap();
        assert_eq!(m.run(Some(2), &mut Noop).unwrap(), Outcome::Paused);
        let (g, ng) = (m.vcpu.get_reg(8).unwrap(), m.vcpu.get_reg(9).unwrap());
        assert_eq!(
            (g, ng),
            (VAL_A, VAL_A),
            "HVF in-place rewind read stale TLB mapping (global={g:#x}, non-global={ng:#x})"
        );

        // Advance back through step 3 and step 4 to repopulate stale TLB with FRAME_B.
        assert_eq!(m.run(Some(3), &mut Noop).unwrap(), Outcome::Paused);
        let _cp_mid2 = m.checkpoint().unwrap();
        assert_eq!(m.run(Some(4), &mut Noop).unwrap(), Outcome::Paused);

        // 2. In-place keyframe restore from step 4 -> step 1 must also flush stale TLB.
        m.restore_in_place(&[&kf1], &pages, &[]).unwrap();
        assert_eq!(m.run(Some(2), &mut Noop).unwrap(), Outcome::Paused);
        let (g, ng) = (m.vcpu.get_reg(8).unwrap(), m.vcpu.get_reg(9).unwrap());
        assert_eq!(
            (g, ng),
            (VAL_A, VAL_A),
            "HVF in-place restore read stale TLB mapping (global={g:#x}, non-global={ng:#x})"
        );
    }
}
