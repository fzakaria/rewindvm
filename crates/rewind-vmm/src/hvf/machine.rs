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
    pub(crate) pmem: Option<Mapping>,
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

        let vm = HvfVm::create_with_options(
            config.nested_kvm,
            config.coverage || config.net.is_some() || config.fb.is_some(),
        )?;
        let ram_len = (ram_span(config.mem_bytes) as usize).next_multiple_of(HOST_PAGE_SIZE);
        let ram = Mapping::anonymous(ram_len)?;
        let _advice = ram.prefer_huge_pages();

        let ram_flags = sys::HV_MEMORY_READ | sys::HV_MEMORY_WRITE | sys::HV_MEMORY_EXEC;
        // SAFETY: `ram` outlives `vm` (field drop order), and `ram.host_addr()`,
        // `RAM_BASE`, and `ram.len()` are all 16 KiB aligned.
        unsafe { vm.map(ram.host_addr(), RAM_BASE, ram.len(), ram_flags)? };

        let pmem = match &config.image {
            Some(path) => {
                let image = Mapping::file(path, PMEM_ALIGN)?;
                let start = pmem_start(ram.len() as u64);
                if start + image.len() as u64 > EXTRAS_START {
                    bail!("the image does not fit below the extras slot");
                }
                // SAFETY: `image` outlives `vm`, mapped read-only at 2 MiB alignment.
                unsafe { vm.map(image.host_addr(), start, image.len(), sys::HV_MEMORY_READ)? };
                Some(image)
            }
            None => None,
        };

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

        let top = crate::top_of_ram(RAM_BASE, ram.len() as u64, config.fb, config.coverage)?;
        let virtio_fs = top
            .coverage
            .filter(|_| vm.gic_enabled())
            .map(|(info, _)| crate::virtio_fs::VirtioFs::new(info.addr, u64::from(info.size)));
        let virtio_vsock = vm
            .gic_enabled()
            .then(crate::virtio_vsock::VirtioVsock::default);
        let virtio_net = config
            .net
            .map(|n| crate::virtio_net::VirtioNet::new(n.mac));
        let virtio_gpu = config
            .fb
            .map(|fb| crate::virtio_gpu::VirtioGpu::new(fb.width, fb.height));
        let virtio_input_ptr = config
            .fb
            .map(|_| crate::virtio_input::VirtioInput::new(crate::virtio_input::VirtioInputKind::Pointer));
        let virtio_input_kbd = config
            .fb
            .map(|_| crate::virtio_input::VirtioInput::new(crate::virtio_input::VirtioInputKind::Keyboard));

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
                timer_armed_at: None,
                io: None,
                switches: None,
                record_buffer: Vec::new(),
                event_pending: false,
                event_buffer: Vec::new(),
                net_config: config.net,
                fb_region: top.fb.map(|(info, _, _)| info),
                cov_region: top.coverage.map(|(info, _)| info),
                disk: crate::disk::VirtualDisk::from_config(
                    config.disk_mib,
                    config.disk_image.as_deref(),
                    config.disk_image_hash,
                    config.disk_dir.as_deref(),
                )?
                .map(|d| Arc::new(std::sync::Mutex::new(d))),
                net_rx_ring: None,
                net_rx_slots: 0,
                tx_queue: std::collections::VecDeque::new(),
                tx_pending: None,
                cluster_mode: false,
                net_rx_pending: false,
                dirty_log_enabled: dirty_log == DirtyLog::On,
                monitor_dirty_pages: std::collections::BTreeSet::new(),
            },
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
        )?;
        if m.vm.gic_enabled() && !config.nested_kvm {
            m.vcpu.set_sys_reg(sys::HV_SYS_REG_MPIDR_EL1, 0x8000_0000)?;
            let _ = m.vcpu.set_icc_reg(sys::HV_GIC_ICC_REG_SRE_EL2, 0x9);
            let _ = m.vcpu.set_icc_reg(sys::HV_GIC_ICC_REG_SRE_EL1, 0x1);
        }
        if m.dirty.is_enabled() {
            m.dirty.arm_all(&m.vm)?;
        }
        Ok(m)
    }

    /// What boot loads for a machine of `config` with these memory slots,
    /// `kernel` its kernel's bytes. It takes the machine's fields rather
    /// than the machine, so boot can write into the machine's RAM.
    fn boot_spec<'a>(
        config: &'a Config,
        kernel: &'a [u8],
        pmem: Option<&Mapping>,
        extras: Option<&Mapping>,
        gic: Option<(u64, u64, u64, u64)>,
    ) -> BootSpec<'a> {
        BootSpec {
            kernel,
            initrd: &config.initrd,
            cmdline: &config.cmdline,
            seed: config.seed,
            pmem_len: pmem.map_or(0, |p| p.len() as u64),
            extras_len: extras.map_or(0, |e| e.len() as u64),
            fb: config.fb,
            coverage: config.coverage,
            net: config.net.is_some(),
            gic,
        }
    }

    fn write_boot_ram(&mut self) -> Result<boot::BootAddresses> {
        let kernel = crate::memory::read_file_cached(&self.config.kernel)?;
        let spec = Self::boot_spec(&self.config, &kernel, self.pmem.as_ref(), self.extras.as_ref(), self.vm.gic_layout());
        boot::load_into(&mut self.dev.ram, &spec)
    }

    pub(crate) fn read_boot_page(&self, page: u32, out: &mut [u8; PAGE_SIZE]) -> Result<()> {
        let kernel = crate::memory::read_file_cached(&self.config.kernel)?;
        let spec = Self::boot_spec(&self.config, &kernel, self.pmem.as_ref(), self.extras.as_ref(), self.vm.gic_layout());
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
        self.run_bounded(until, None, false, obs)
    }

    pub fn set_cluster_mode(&mut self, enabled: bool) {
        self.dev.cluster_mode = enabled;
    }

    pub fn set_disk(&mut self, disk: Arc<std::sync::Mutex<crate::disk::VirtualDisk>>) {
        self.dev.disk = Some(disk);
    }

    pub fn clear_disk(&mut self) {
        self.dev.disk = None;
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
                let ptr_evs: Vec<_> = events.iter().filter(|e| ptr.matches_event(e)).cloned().collect();
                let outcome = ptr.push_events(&ptr_evs, RAM_BASE, &mut self.dev.ram)?;
                if self.dev.dirty_log_enabled {
                    self.dev.monitor_dirty_pages.extend(outcome.dirty_pages);
                }
                if outcome.irq_level {
                    self.vm.set_gic_spi(VIRTIO_INPUT_PTR_SPI_INTID, true)?;
                }
            }
            if let Some(kbd) = self.virtio_input_kbd.as_mut() {
                let kbd_evs: Vec<_> = events.iter().filter(|e| kbd.matches_event(e)).cloned().collect();
                let outcome = kbd.push_events(&kbd_evs, RAM_BASE, &mut self.dev.ram)?;
                if self.dev.dirty_log_enabled {
                    self.dev.monitor_dirty_pages.extend(outcome.dirty_pages);
                }
                if outcome.irq_level {
                    self.vm.set_gic_spi(VIRTIO_INPUT_KBD_SPI_INTID, true)?;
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
                if is_write && self.dirty.handle_write_fault(&self.vm, ipa)? {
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
                        let Some(vfs) = self.virtio_fs.as_mut() else {
                            unreachable!()
                        };
                        let outcome = vfs.write(offset, val, RAM_BASE, &mut self.dev.ram)?;
                        if self.dev.dirty_log_enabled {
                            self.dev.monitor_dirty_pages.extend(outcome.dirty_pages);
                        }
                        if let Some(level) = outcome.irq_level {
                            self.vm.set_gic_spi(VIRTIO_FS_SPI_INTID, level)?;
                        }
                        if !outcome.dax_remaps.is_empty()
                            && let Some(cov) = self.dev.cov_region
                        {
                            let cov_off = (cov.addr - RAM_BASE) as usize;
                            let flags = sys::HV_MEMORY_READ
                                | sys::HV_MEMORY_WRITE
                                | sys::HV_MEMORY_EXEC;
                            for remap in outcome.dax_remaps {
                                let ipa_dst = cov.addr + remap.moffset;
                                let len = remap.len as usize;
                                // SAFETY: `dev.ram` outlives `vm`, and `foffset + len <= cov.size`.
                                unsafe {
                                    self.vm.unmap(ipa_dst, len)?;
                                    let host_src = self.dev.ram.host_addr()
                                        + (cov_off as u64)
                                        + remap.foffset;
                                    self.vm.map(host_src, ipa_dst, len, flags)?;
                                }
                            }
                            if self.dirty.is_enabled() {
                                self.dirty.arm_all(&self.vm)?;
                            }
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
                        _ => VIRTIO_INPUT_KBD_MMIO_BASE,
                    };
                    let offset = (ipa - base) as u16;
                    let size = 1usize << ((ex.syndrome >> 22) & 3);
                    self.advance_pc()?;
                    if is_write {
                        let val = if srt < 31 { self.vcpu.get_reg(srt)? } else { 0 };
                        let now_ns = self.dev.clock.now;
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
                            _ => {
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
                        };
                        if self.dev.dirty_log_enabled {
                            self.dev.monitor_dirty_pages.extend(dirty);
                        }
                        self.vm.set_gic_spi(spi, level)?;
                    } else if srt < 31 {
                        let val = match is_hit {
                            0 => self.virtio_net.as_ref().map_or(0, |d| d.read(offset, size)),
                            1 => self.virtio_gpu.as_ref().map_or(0, |d| d.read(offset, size)),
                            2 => self.virtio_input_ptr.as_ref().map_or(0, |d| d.read(offset, size)),
                            _ => self.virtio_input_kbd.as_ref().map_or(0, |d| d.read(offset, size)),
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
        if let (Some(seed), Some(shared)) =
            (self.dev.schedule.reseed_at(self.dev.step), self.dev.shared)
        {
            let bytes = pv::Schedule::reseed_bytes(seed, self.dev.step);
            self.dev.ram_write(shared + pv::SHARED_RESEED, &bytes)?;
            reasons |= pv::PENDING_RESEED;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> Config {
        Config {
            kernel: std::path::PathBuf::new(),
            initrd: Vec::new(),
            image: None,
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
            nested_kvm: false,
            coverage: false,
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
        crate::hvf::cpu::setup_boot_vcpu_with_options(&m.vcpu, RAM_BASE + entry_off, 0, true)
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
}
