//! A deterministic virtual machine monitor on KVM.
//!
//! One vCPU runs a Linux guest built with the Rewind platform patch.
//! Each port or MMIO exit is a step. With preemption, an interrupt in
//! user space is also a step. The monitor computes the interrupt position
//! from the branch count and guest deadline on every run.
//! [`Machine::run`] reports each guest record to an [`Observer`] with
//! the step the record arrived on.

pub mod boot;
pub mod checkpoint;
pub mod cluster;
pub mod cpu;
pub mod debug;
pub mod interrupt;
pub mod kvm;
pub mod layout;
pub mod memory;
pub mod net;
pub mod pmu;
mod preempt;
pub use preempt::Skid;
pub mod pv;
pub mod snapshot;
pub mod state;
mod watchdog;

#[cfg(test)]
mod test_alloc;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use kvm_bindings::{
    KVM_MEM_LOG_DIRTY_PAGES, KVM_MEM_READONLY, kvm_msi, kvm_userspace_memory_region,
};
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};

pub use interrupt::Interrupter;
use layout::*;
use memory::Mapping;
use pv::{Clock, GuestExit, Schedule};
pub use rewind_trace::machine::{ClockSource, CounterEvent, CpuModel, Extras, Preemption};
pub use watchdog::{Deadline, LateLimit};

/// The memory slots of guest RAM below and above the MMIO hole, and of the
/// input image.
const SLOT_RAM: u32 = 0;
const SLOT_PMEM: u32 = 1;
const SLOT_EXTRAS: u32 = 2;
const SLOT_RAM_HIGH: u32 = 3;
/// The slot of the first store layer; layer `i` is in slot `SLOT_LAYERS + i`.
const SLOT_LAYERS: u32 = 4;

/// The KVM slots of guest RAM of span `span` ([`ram_span`]), as (slot,
/// (start, length)) pairs, without the high slot when it is empty.
fn ram_slots(span: usize) -> impl Iterator<Item = (u32, (u64, u64))> {
    [SLOT_RAM, SLOT_RAM_HIGH]
        .into_iter()
        .zip(ram_parts(span as u64))
        .filter(|&(_, (_, len))| len > 0)
}

/// Reads, and so clears, the dirty log of guest RAM of span `span`: the
/// written pages, as page numbers from guest physical address 0.
pub(crate) fn read_dirty_log(vm: &VmFd, span: usize) -> Result<Vec<usize>> {
    let mut pages = Vec::new();
    for (slot, (start, len)) in ram_slots(span) {
        let dirty = vm
            .get_dirty_log(slot, len as usize)
            .context("reading the dirty log")?;
        let first = (start / PAGE_SIZE as u64) as usize;
        pages.extend(
            (0..len as usize / PAGE_SIZE)
                .filter(|&i| dirty[i / 64] & (1 << (i % 64)) != 0)
                .map(|i| first + i),
        );
    }
    Ok(pages)
}

/// Where KVM places the TSS the vCPU needs for real-mode emulation. Any
/// three pages the guest never uses; this is the address other monitors use.
const TSS_ADDRESS: usize = 0xfffb_d000;

/// The persistent memory region is sized in 2 MiB steps, which is what the
/// kernel's memory hotplug code expects of it.
const PMEM_ALIGN: usize = 2 << 20;

/// Whether a run on this host reserves the extras slot. The slot ends past
/// what a CPU with 36 physical address bits reaches, such as an Ivy Bridge
/// or a VM shown 36 bits, and KVM refuses a memory slot there.
pub fn extras_for(cpu: CpuModel) -> Result<Extras> {
    let kvm = kvm::open()?;
    extras_for_bits(cpu, cpu::address_bits(&kvm)?)
}

/// The extras slot for `cpu` on a host whose CPU reaches `bits` physical
/// address bits. The host model goes without the slot where the host
/// cannot reach the slot. The fixed models, v3 and v3-compat, promise the
/// guest the same machine on every host, slot included, so a narrower host
/// refuses them.
fn extras_for_bits(cpu: CpuModel, bits: u32) -> Result<Extras> {
    if bits >= EXTRAS_ADDRESS_BITS {
        return Ok(Extras::Reserved);
    }
    match cpu {
        CpuModel::Host => Ok(Extras::Absent),
        CpuModel::V3 | CpuModel::V3Compat => bail!(
            "this CPU reaches {bits} physical address bits, where the x86-64-v3 model needs \
             {EXTRAS_ADDRESS_BITS}; run with --cpu host"
        ),
    }
}

/// Fails, saying where the run replays, when a recorded run reserves the
/// extras slot and this host's CPU reaches only `bits` physical address
/// bits, short of the slot.
fn recorded_slot_fits(bits: u32) -> Result<()> {
    if bits >= EXTRAS_ADDRESS_BITS {
        return Ok(());
    }
    bail!(
        "this run reserves the extras slot, which needs {EXTRAS_ADDRESS_BITS} physical address \
         bits, and this CPU reaches {bits}; replay it on a host whose CPU reaches \
         {EXTRAS_ADDRESS_BITS}. Recording it again here with --cpu host makes a different run, \
         without the slot"
    )
}

/// Everything that determines a run. Two machines built from equal configs
/// run identically.
#[derive(Clone, Debug)]
pub struct Config {
    pub kernel: PathBuf,
    pub initrd: Vec<u8>,
    pub image: Option<PathBuf>,
    /// Images of more store paths, which the guest sees as persistent
    /// memory after the image, one device each, in order. Only with an
    /// image.
    pub layers: Vec<PathBuf>,
    pub mem_bytes: u64,
    pub cmdline: String,
    pub seed: [u8; 32],
    /// The guest's wall clock at boot, in seconds since the Unix epoch.
    pub epoch: u64,
    /// Nanoseconds of virtual time per exit.
    pub quantum: u64,
    /// Where to ask the guest to reschedule; see [`pv::Schedule`].
    pub schedule: Schedule,
    /// The CPU the guest is shown.
    pub cpu: CpuModel,
    /// What moves virtual time besides exits and idling.
    pub clock: ClockSource,
    /// Where a guest that computes without exits can be interrupted.
    pub preemption: Preemption,
    /// Whether the machine reserves the extras slot (layout::EXTRAS_START).
    pub extras: Extras,
}

/// Whether KVM logs the pages the guest writes, which keyframes and
/// checkpoints read to list the pages that changed. Logging makes KVM map
/// the guest's RAM in 4 KiB pages, so a run that takes neither keyframes
/// nor checkpoints runs faster without the log, in 2 MiB pages. Fixed
/// preemption always enables the log for rollback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirtyLog {
    On,
    Off,
}

impl DirtyLog {
    /// The RAM slot's KVM flags.
    fn slot_flags(self) -> u32 {
        match self {
            DirtyLog::On => KVM_MEM_LOG_DIRTY_PAGES,
            DirtyLog::Off => 0,
        }
    }
}

/// Where boot's writes go: the machine's RAM, or memory of their own.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BootInto {
    Ram,
    Scratch,
}

/// Whether a step adds the per-exit quantum: an exit does, a step the
/// monitor forced at the timer's branch count does not.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Quantum {
    Add,
    Skip,
}

/// Virtual time per retired conditional branch: about one nanosecond, what
/// current cores average.
pub const PS_PER_BRANCH: u64 = 1000;

/// The guest's work so far, when virtual time follows it.
pub(crate) struct Work {
    counter: pmu::Counter,
    overflow: pmu::Overflow,
    /// Branches counted before the counter was opened, from a keyframe.
    base: u64,
    /// The branch count at the last step.
    pub(crate) total: u64,
}

impl Work {
    fn open(event: CounterEvent, base: u64) -> Result<Work> {
        Ok(Work {
            counter: pmu::Counter::open(event, pmu::Modes::UserOnly)?,
            overflow: pmu::Overflow::open(event, pmu::Modes::UserOnly)?,
            base,
            total: base,
        })
    }

    fn count(&self) -> Result<u64> {
        Ok(self.base + self.counter.read()?)
    }

    /// Branches since the last step.
    fn advance(&mut self) -> Result<u64> {
        let now = self.count()?;
        let delta = now - self.total;
        self.total = now;
        Ok(delta)
    }
}

/// Why a run stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// The guest stopped the machine itself.
    Guest(GuestExit),
    /// The vCPU triple faulted.
    TripleFault,
    /// The guest went idle with no timer armed: nothing will ever wake it.
    Stalled,
    /// The wall-clock deadline passed first, and where the guest was then.
    /// Unlike the others this depends on the host, not the guest: a faster
    /// one may have finished.
    TimedOut(Stall),
}

/// Where a guest was when its run reached its time limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stall {
    /// The instruction the vCPU was at.
    pub rip: u64,
    /// Whether that was user code or the kernel's.
    pub mode: CpuMode,
    /// How long the guest had gone without an exit: long for a guest
    /// computing without system calls, short for one still making them.
    pub since_exit: std::time::Duration,
}

/// The privilege the vCPU was running at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuMode {
    User,
    Kernel,
}

/// The privilege level of user code, in the code segment's DPL.
const USER_DPL: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The requested step was reached; the machine can run on from here.
    Paused,
    /// An [`Interrupter`] stopped the machine between two instructions,
    /// short of any exit: no step was taken and nothing recorded, and the
    /// guest runs on from exactly there.
    Interrupted,
    Stopped(Stop),
    /// A debugged machine hit a breakpoint or finished a single step
    /// (debug.rs); it can run on from here.
    Debug(debug::DebugStop),
}

/// Receives what the guest reports, with the step it arrived on.
pub trait Observer {
    /// One record written to the event port, header included.
    fn record(&mut self, _step: u64, _record: &[u8]) {}
    /// One byte written to the early serial console.
    fn serial(&mut self, _step: u64, _byte: u8) {}
    /// Whether to stop at the step just taken, short of the step the run
    /// was asked to reach: the observer has seen enough, as a replay that
    /// went another way has. The machine pauses there and can run on.
    fn stop(&self) -> bool {
        false
    }
    /// The start of a cluster turn at `step`: the horizon of the turn and
    /// the frames that wait for the machine, as [`TurnRecord`] holds them.
    /// A turn that ends at once, at the step it started on, is followed by
    /// another turn at that step, and the later one is the one that ran.
    fn turn(&mut self, _step: u64, _horizon: Option<u64>, _frames: &[cluster::Frame]) {}
    /// A machine in a cluster paused inside its turn, since [`stop`]
    /// asked for it. The observer can use the machine here, and then
    /// must put it back as it was. The turn then goes on, if [`stop`]
    /// no longer asks to stop. Thus the pause is not a part of the
    /// turn, and a replay of the turns does not need it.
    ///
    /// [`stop`]: Observer::stop
    fn paused(&mut self, _machine: &mut Machine) -> Result<()> {
        Ok(())
    }
}

impl<O: Observer + ?Sized> Observer for &mut O {
    fn record(&mut self, step: u64, record: &[u8]) {
        (**self).record(step, record)
    }
    fn serial(&mut self, step: u64, byte: u8) {
        (**self).serial(step, byte)
    }
    fn stop(&self) -> bool {
        (**self).stop()
    }
    fn turn(&mut self, step: u64, horizon: Option<u64>, frames: &[cluster::Frame]) {
        (**self).turn(step, horizon, frames)
    }
    fn paused(&mut self, machine: &mut Machine) -> Result<()> {
        (**self).paused(machine)
    }
}

/// No observer, or one: a cluster can give an observer to some of its
/// machines only, and keep the type of its members the same.
impl<O: Observer> Observer for Option<O> {
    fn record(&mut self, step: u64, record: &[u8]) {
        if let Some(o) = self {
            o.record(step, record)
        }
    }
    fn serial(&mut self, step: u64, byte: u8) {
        if let Some(o) = self {
            o.serial(step, byte)
        }
    }
    fn stop(&self) -> bool {
        self.as_ref().is_some_and(|o| o.stop())
    }
    fn turn(&mut self, step: u64, horizon: Option<u64>, frames: &[cluster::Frame]) {
        if let Some(o) = self {
            o.turn(step, horizon, frames)
        }
    }
    fn paused(&mut self, machine: &mut Machine) -> Result<()> {
        match self {
            Some(o) => o.paused(machine),
            None => Ok(()),
        }
    }
}

/// The start of one cluster turn of a machine, as the machine's run needs
/// it to run the same without its peers: the step the turn starts on, the
/// horizon the turn runs to, and the frames that wait for the machine.
/// The horizon changes where a turn pauses, and thus the steps after it,
/// as the counters pause between two turns.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TurnRecord {
    pub step: u64,
    pub horizon: Option<u64>,
    pub frames: Vec<cluster::Frame>,
}

/// A machine in a cluster, with the observer of its run.
#[derive(Debug)]
pub struct Member<O: Observer> {
    pub machine: Machine,
    pub observer: O,
    /// Why the machine stopped, once it has.
    pub stop: Option<Stop>,
}

impl<O: Observer> Member<O> {
    pub fn new(machine: Machine, observer: O) -> Member<O> {
        Member {
            machine,
            observer,
            stop: None,
        }
    }
}

impl<O: Observer> cluster::Node for Member<O> {
    fn now(&self) -> u64 {
        self.machine.dev.clock.now
    }

    /// Runs the machine to its horizon. A machine with no live peer has
    /// no horizon: it runs until it stops, and stops as stalled when it
    /// idles with nothing to wake it.
    fn turn(&mut self, horizon: u64, port: &mut cluster::Port) -> Result<cluster::Turn> {
        let dev = &mut self.machine.dev;
        let horizon = (horizon != u64::MAX).then_some(horizon);
        // The frames move into the machine for its turn: no peer runs
        // during it, so none can change. A machine with no NIC gets none.
        let frames = match &dev.net {
            Some(_) => port.take_queue(),
            None => {
                port.drop_queue();
                Vec::new()
            }
        };
        self.observer.turn(dev.step, horizon, &frames);
        dev.start_turn(horizon, frames);
        if let Some(net) = &mut dev.net {
            net.linked = true;
        }
        let mut outcome = self.machine.run(None, &mut self.observer);

        // A pause the observer asked for, short of the horizon, is not
        // the end of the turn: the observer uses the machine, and then
        // the machine runs on. The frames sent while the observer used
        // the machine are not sent to the peers.
        while matches!(outcome, Ok(Outcome::Paused))
            && !self.machine.dev.parked
            && !self.machine.dev.clock.at_horizon()
            && self.observer.stop()
        {
            let sent = self.machine.dev.net.as_ref().map_or(0, |net| net.tx.len());
            self.observer.paused(&mut self.machine)?;
            // A checkpoint does not hold these: the turn put them where
            // they were at the pause.
            self.machine.dev.parked = false;
            if let Some(net) = &mut self.machine.dev.net {
                net.tx.truncate(sent);
            }
            if self.observer.stop() {
                break;
            }
            outcome = self.machine.run(None, &mut self.observer);
        }
        let dev = &mut self.machine.dev;
        if let Some(net) = &mut dev.net {
            port.requeue(std::mem::take(&mut net.rx));
            for sent in std::mem::take(&mut net.tx) {
                port.send(sent.vlan, sent.now, &sent.data);
            }
        }
        let outcome = outcome?;
        Ok(match outcome {
            Outcome::Stopped(stop) => {
                self.stop = Some(stop);
                cluster::Turn::Stopped
            }
            Outcome::Paused if dev.parked => cluster::Turn::Idle {
                deadline: dev.clock.deadline,
            },
            Outcome::Paused => cluster::Turn::Busy,
            other => bail!("machine {} ended its turn as {other:?}", port.index()),
        })
    }
}

/// A cluster between turns: the cluster's state and a keyframe of each
/// machine, in the order of the cluster's machines.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ClusterKeyframe {
    pub cluster: cluster::ClusterState,
    pub machines: Vec<snapshot::Keyframe>,
}

impl<O: Observer> cluster::Cluster<Member<O>> {
    /// A keyframe of the cluster, between two turns. `parents` holds the
    /// parent step of each machine's keyframe, as
    /// [`Machine::keyframe`] takes it.
    ///
    /// To continue from it, restore each machine with [`Machine::restore`],
    /// give it its NICs with [`Machine::set_network`], and give the
    /// machines to [`cluster::Cluster::resume`] with the cluster state.
    pub fn keyframe(
        &mut self,
        pages: &mut dyn snapshot::Pages,
        parents: &[Option<u64>],
    ) -> Result<ClusterKeyframe> {
        if parents.len() != self.nodes.len() {
            bail!(
                "{} parents for a cluster of {} machines",
                parents.len(),
                self.nodes.len()
            );
        }
        let mut machines = Vec::with_capacity(self.nodes.len());
        for (member, parent) in self.nodes.iter_mut().zip(parents) {
            machines.push(member.machine.keyframe(pages, *parent)?);
        }
        Ok(ClusterKeyframe {
            cluster: self.state(),
            machines,
        })
    }
}

/// An observer that ignores everything.
#[derive(Debug)]
pub struct Ignore;
impl Observer for Ignore {}

/// Where a forked machine's console input comes from: a person at a
/// terminal, typing into a shell inside the VM. A machine with an input
/// waits for it in real time whenever the VM goes idle, up to the next
/// timer, so the VM's clock keeps pace with the person rather than racing
/// ahead to the next timer. Recordings have no input.
pub trait Input: Send {
    /// Bytes to type into the VM, waiting at most `timeout` for them, or
    /// for as long as it takes when None. Empty when none came, and, with
    /// no timeout, when none ever will.
    fn wait(&mut self, timeout: Option<std::time::Duration>) -> Vec<u8>;
}

/// How often, in steps, a busy VM's input is checked without waiting, so
/// that typing reaches a shell that is running something.
const INPUT_POLL_STEPS: u64 = 4096;

/// Device state: everything the monitor keeps besides KVM's own.
pub(crate) struct Devices {
    pub ram: Mapping,
    pub clock: Clock,
    pub schedule: Schedule,
    pub shared: Option<u64>,
    pub epoch: u64,
    pub step: u64,
    pub stop: Option<Stop>,
    /// An inspection request waiting for the VM's APIC to take it.
    pub inspect: bool,
    /// The guest said nothing is runnable with no timer armed, so nothing
    /// wakes it unless an interrupt is sent before it runs again. Decided
    /// on the way back into the guest, since a fork paused at the idle
    /// exit may still get a request.
    pub idle: bool,
    /// The guest's last idle exit stopped at the machine's horizon, short
    /// of its next event: it waits for its peers.
    pub parked: bool,
    /// The console's input, when a person is typing into the VM.
    pub input: Option<Box<dyn Input>>,
    /// Typed bytes not yet given to the VM.
    pub typed: std::collections::VecDeque<u8>,
    /// Input placed in the shared page whose interrupt the VM's APIC has
    /// not yet taken.
    pub input_sent: bool,
    /// The machine's NICs, when it is on a network.
    pub net: Option<net::Net>,
    /// The step of the exit that last armed the timer, since this machine
    /// was booted or restored: a schedule's late timer at a step changes
    /// the run only if that step armed one.
    pub timer_armed_at: Option<u64>,
    /// What turns the guest's read and write records into trace records,
    /// once a guest kernel that buffers them has set up.
    pub io: Option<rewind_trace::io_records::Encoder>,
    /// What turns the guest's switch records into batches in the trace,
    /// once a guest kernel that makes them has set up.
    pub switches: Option<rewind_trace::switches::Encoder>,
    /// Scratch space reused for guest records emitted through the port.
    record_buffer: Vec<u8>,
    /// Whether the record buffer holds an event the guest emitted on
    /// this step, which is written once the step has moved the clock.
    event_pending: bool,
    /// Scratch space reused for an event's record with the clock stamped
    /// in, as the trace holds it.
    event_buffer: Vec<u8>,
}

pub struct Machine {
    pub(crate) kvm: Kvm,
    pub(crate) vm: VmFd,
    pub(crate) vcpu: VcpuFd,
    pub(crate) dev: Devices,
    /// The image, then each layer, as persistent memory.
    pub(crate) pmem: Vec<Mapping>,
    /// The extras slot's memory, when the machine reserves one.
    pub(crate) extras: Option<Mapping>,
    pub(crate) config: Config,
    /// Whether KVM logs the guest's writes; see [`DirtyLog`].
    pub(crate) dirty_log: DirtyLog,
    /// Exits counted by port and guest instruction pointer, when profiling.
    pub profile: Option<std::collections::HashMap<(u16, u64), u64>>,
    /// An experiment: a guest-mode performance counter read at every exit,
    /// and a hash of every value read.
    pub pmu: Option<(pmu::Counter, u64)>,
    /// The guest's work, when virtual time follows it. Opened lazily on the
    /// thread that runs the vCPU, which is the thread a counter counts.
    pub(crate) work: Option<Work>,
    preempt: preempt::State,
    /// The branch count to resume from, set by a restore.
    pub(crate) work_base: u64,
    /// What a debugger has asked for, while one is attached (debug.rs).
    pub(crate) debugging: Option<debug::Debugging>,
    /// int3 the debugger had written into memory (debug.rs).
    pub(crate) int3s: debug::Int3s,
    /// When to stop the machine, however far it has got.
    pub(crate) deadline: Option<Deadline>,
    /// When the guest last exited, while a deadline is watched: how long it
    /// has gone without one says whether it is stuck computing.
    pub(crate) last_exit: std::time::Instant,
    /// Where the machine's memory started: boot, or the keyframes it was
    /// restored from, for rewinding to a checkpoint (checkpoint.rs).
    pub(crate) origin: Origin,
    /// The checkpoints a debugger keeps to rewind to (checkpoint.rs).
    pub(crate) checkpoints: checkpoint::Checkpoints,
    /// The branch count a debugger asked the machine to stop at, and how
    /// close the machine is to it (debug.rs).
    pub(crate) branch_stop: Option<debug::BranchStop>,
    /// Where a single step across the kernel's boundary ends, into it at a
    /// `syscall` or out of it at its return to user space, trapped in a
    /// debug register (debug.rs).
    pub(crate) crossing: Option<debug::Crossing>,
    /// The kernel's exception entry, trapped in a free debug register for
    /// a single step whose instruction may fault or meet an interrupt
    /// (debug.rs).
    pub(crate) exception_trap: Option<debug::Crossing>,
    /// The pc the last single step began at (debug.rs).
    pub(crate) stepped_from: u64,
    /// The stub instructions the last single step ran unstepped
    /// (debug.rs).
    pub(crate) skipped: Vec<u64>,
    /// The turns of a cluster run that this machine replays without its
    /// peers, in the order of their steps; see [`Machine::set_turns`].
    pub(crate) turns: Vec<TurnRecord>,
    /// What an [`Interrupter`] of this machine shares with it
    /// (interrupt.rs).
    pub(crate) interrupt: std::sync::Arc<interrupt::Shared>,
}

impl Drop for Machine {
    /// Forgets the vCPU's kvm_run page before the vCPU, and the page with
    /// it, goes, so an interrupter that outlives the machine writes
    /// nothing there, and the machine among the process's.
    fn drop(&mut self) {
        self.interrupt.forget();
    }
}

/// Where a machine's memory started.
pub(crate) enum Origin {
    /// Boot wrote the kernel, its command line and page tables into it:
    /// the number of each page boot wrote, in page order. Every other
    /// page was zero.
    Boot(Vec<u32>),
    /// Keyframes held its pages: each non-zero page's number and the hash
    /// of its contents, in page order.
    Restored(Vec<(u32, [u8; 32])>),
}

/// The machine's configuration and how far it has run; its devices and
/// memory are the guest's whole state.
impl std::fmt::Debug for Machine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Machine")
            .field("config", &self.config)
            .field("step", &self.dev.step)
            .finish_non_exhaustive()
    }
}

impl Machine {
    /// Creates the VM with its memory and devices, but no guest state:
    /// either [`Machine::boot`] or a snapshot restore supplies that.
    fn create(config: &Config, dirty_log: DirtyLog) -> Result<Machine> {
        preempt::validate(config)?;
        // A live preemption retry must be able to undo guest writes.
        let dirty_log = match config.preemption {
            Preemption::FixedV1 => DirtyLog::On,
            Preemption::AtExits => dirty_log,
        };
        if config.mem_bytes > MEM_MAX || config.mem_bytes < (64 << 20) {
            bail!("VM memory must be between 64 MiB and {} MiB", MEM_MAX >> 20);
        }

        let kvm = kvm::open()?;
        let vm = kvm.create_vm().context("creating the VM")?;
        vm.set_tss_address(TSS_ADDRESS)?;
        vm.create_irq_chip()
            .context("creating the in-kernel interrupt controller")?;
        kvm::turn_off_counters(&vm)?;

        // The mapping is indexed by guest physical address, so it spans the
        // MMIO hole too when the RAM goes above it (`ram_span`). The guest
        // never touches the hole, so it costs no host memory.
        let ram = Mapping::anonymous(ram_span(config.mem_bytes) as usize)?;
        // Huge pages make restores faster where the host has them; RAM
        // works the same without, so a refusal is no error.
        let _advice = ram.prefer_huge_pages();
        for (slot, (start, len)) in ram_slots(ram.len()) {
            // SAFETY: the mapping outlives the VM (both live in Machine, and
            // the VM is dropped first), nothing else maps this range, and
            // `start + len` is inside the mapping.
            unsafe {
                vm.set_user_memory_region(kvm_userspace_memory_region {
                    slot,
                    flags: dirty_log.slot_flags(),
                    guest_phys_addr: start,
                    memory_size: len,
                    userspace_addr: ram.host_addr() + start,
                })?;
            }
        }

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
            // SAFETY: as above; the slot is read-only, so guest writes
            // arrive as MMIO exits instead of reaching the file.
            unsafe {
                vm.set_user_memory_region(kvm_userspace_memory_region {
                    slot,
                    flags: KVM_MEM_READONLY,
                    guest_phys_addr: start,
                    memory_size: image.len() as u64,
                    userspace_addr: image.host_addr(),
                })?;
            }
        }

        // The extras slot, empty: anonymous memory reads as zeros and costs
        // nothing until a fork maps an image over it.
        let extras = match config.extras {
            Extras::Absent => None,
            Extras::Reserved => {
                // A run recorded where the CPU reaches the slot, replayed
                // where the CPU does not: name the address bits, where KVM
                // would fail with a bare EINVAL.
                recorded_slot_fits(cpu::address_bits(&kvm)?)?;
                let slot = Mapping::anonymous(EXTRAS_LEN as usize)?;
                // SAFETY: the mapping outlives the VM; the slot is read-only.
                unsafe {
                    vm.set_user_memory_region(kvm_userspace_memory_region {
                        slot: SLOT_EXTRAS,
                        flags: KVM_MEM_READONLY,
                        guest_phys_addr: EXTRAS_START,
                        memory_size: slot.len() as u64,
                        userspace_addr: slot.host_addr(),
                    })?;
                }
                Some(slot)
            }
        };

        let mut vcpu = vm.create_vcpu(0).context("creating the vCPU")?;
        let cpuid = cpu::cpuid(&kvm, config.cpu)?;
        vcpu.set_cpuid2(&cpuid)?;
        cpu::setup_capability_msrs(&kvm, &vcpu, cpuid.as_slice())?;
        let immediate_exit = std::ptr::addr_of_mut!(vcpu.get_kvm_run().immediate_exit);

        Ok(Machine {
            kvm,
            vm,
            vcpu,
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
                parked: false,
                input: None,
                typed: std::collections::VecDeque::new(),
                input_sent: false,
                net: None,
                timer_armed_at: None,
                io: None,
                switches: None,
                record_buffer: Vec::new(),
                event_pending: false,
                event_buffer: Vec::new(),
            },
            pmem,
            extras,
            config: config.clone(),
            dirty_log,
            profile: None,
            pmu: None,
            work: None,
            preempt: preempt::State::default(),
            work_base: 0,
            debugging: None,
            int3s: debug::Int3s::default(),
            deadline: None,
            last_exit: std::time::Instant::now(),
            origin: Origin::Boot(Vec::new()),
            checkpoints: checkpoint::Checkpoints::default(),
            branch_stop: None,
            crossing: None,
            exception_trap: None,
            stepped_from: 0,
            skipped: Vec::new(),
            turns: Vec::new(),
            interrupt: interrupt::Shared::new(immediate_exit),
        })
    }

    /// A machine at step 0: the kernel loaded, the vCPU at its entry point.
    /// A machine that takes neither keyframes nor checkpoints boots with
    /// `DirtyLog::Off`; see [`DirtyLog`].
    pub fn boot(config: &Config, dirty_log: DirtyLog) -> Result<Machine> {
        let mut m = Self::create(config, dirty_log)?;
        let entry = m.write_boot(BootInto::Ram)?;

        // Boot's writes are the only ones the new memory has, so the pages
        // written so far are the pages boot wrote.
        let wrote = m.dev.ram.written_pages();
        m.origin = Origin::Boot(wrote.into_iter().map(|page| page as u32).collect());

        cpu::setup_msrs(&m.vcpu)?;
        cpu::setup_sregs(&m.vcpu)?;
        cpu::setup_regs(&m.vcpu, entry)?;
        cpu::setup_fpu(&m.vcpu)?;
        cpu::setup_lapic(&m.vcpu)?;
        Ok(m)
    }

    /// Writes what boot puts in memory, the kernel, its command line and
    /// page tables, into the machine's RAM, or into memory of its own that
    /// a rewind reads the boot's pages from, which it returns. Returns the
    /// kernel's entry point.
    pub(crate) fn write_boot(&mut self, into: BootInto) -> Result<u64> {
        let kernel = std::fs::read(&self.config.kernel)
            .with_context(|| format!("reading {}", self.config.kernel.display()))?;
        self.fixed_kernel(&kernel)?;
        let lens: Vec<u64> = self.pmem.iter().map(|p| p.len() as u64).collect();
        let pmem: Vec<(u64, u64)> = pmem_starts(self.dev.ram.len() as u64, &lens)
            .into_iter()
            .zip(lens)
            .collect();
        let spec = boot::BootSpec {
            kernel: &kernel,
            initrd: &self.config.initrd,
            cmdline: &self.config.cmdline,
            seed: self.config.seed,
            pmem: &pmem,
            extras_len: self.extras.as_ref().map_or(0, |e| e.len() as u64),
        };
        let write = |ram: &mut Mapping| -> Result<u64> {
            let entry = boot::load(ram, &spec)?;
            boot::write_tables(ram)?;
            Ok(entry)
        };
        match into {
            BootInto::Ram => write(&mut self.dev.ram),
            BootInto::Scratch => {
                let mut ram = Mapping::anonymous(self.dev.ram.len())?;
                let entry = write(&mut ram)?;
                self.checkpoints.booted = Some(ram);
                Ok(entry)
            }
        }
    }

    /// The number of exits so far.
    pub fn step(&self) -> u64 {
        self.dev.step
    }

    /// The step of the exit that last armed the timer since this machine
    /// was booted or restored, which only the monitor sees.
    pub fn timer_armed_at(&self) -> Option<u64> {
        self.dev.timer_armed_at
    }

    /// Guest branches counted so far, when virtual time follows them.
    pub fn branches(&self) -> u64 {
        self.work.as_ref().map_or(self.work_base, |w| w.total)
    }

    /// Lets go of the counters the thread that ran the machine opened,
    /// which count that thread's guest alone, so the machine can run on
    /// another thread, where its next run opens counters of its own with
    /// the branches counted so far as their base. Between runs only, at
    /// a step's start, where the count is settled.
    pub fn release_counters(&mut self) {
        self.work_base = self.branches();
        self.work = None;
    }

    /// Virtual nanoseconds since boot.
    pub fn now(&self) -> u64 {
        self.dev.clock.now
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The number of pages in the VM's allocated RAM.
    pub fn ram_pages(&self) -> usize {
        self.dev.ram.len() / PAGE_SIZE
    }

    /// Stops the machine at `deadline` with [`Stop::TimedOut`], wherever
    /// the guest is then, even computing without exits. The thread that
    /// calls [`Machine::run`] is the one stopped.
    pub fn set_deadline(&mut self, deadline: Option<std::time::Instant>) {
        self.deadline = deadline.map(Deadline::At);
    }

    /// Stops the machine with [`Stop::TimedOut`] `limit` after `from`, as
    /// [`Machine::set_deadline`] does, once another thread sets the limit.
    /// Until then the machine runs with no deadline.
    pub fn set_late_deadline(&mut self, from: std::time::Instant, limit: LateLimit) {
        self.deadline = Some(Deadline::Late { from, limit });
    }

    /// Writes the switches still pending as a batch at the machine's
    /// step, as a machine that stops there writes them. For a replay
    /// paused at the step where the host's time limit stopped its
    /// recording: the replay's guest has not stopped, and the recording's
    /// trace ends with that batch. Nothing when no switch is pending.
    pub fn finish_switches(&mut self, obs: &mut dyn Observer) {
        self.dev.finish_switches(obs);
    }

    /// Where the vCPU is now, and how long since the guest last exited.
    fn stall(&self) -> Result<Stall> {
        let rip = self.vcpu.get_regs()?.rip;
        let mode = if self.vcpu.get_sregs()?.cs.dpl == USER_DPL {
            CpuMode::User
        } else {
            CpuMode::Kernel
        };
        Ok(Stall {
            rip,
            mode,
            since_exit: self.last_exit.elapsed(),
        })
    }

    /// Runs until the guest stops, or until step `until` if given.
    ///
    /// The machine's counters count only in here. A counter counts its
    /// thread's guest, whichever machine's that is, and a thread can run
    /// another machine between two calls, as `rewind gdb` runs the forks
    /// it inspects the process with before the fork it debugs goes on.
    ///
    /// A machine that replays the turns of a cluster run (see
    /// [`Machine::set_turns`]) starts each turn at its step as the cluster
    /// did: it pauses the counters at the end of the turn before, and
    /// takes the horizon and the frames of the turn.
    pub fn run(&mut self, until: Option<u64>, obs: &mut dyn Observer) -> Result<Outcome> {
        if self.config.preemption == Preemption::FixedV1
            && !self.single_stepping()
            && self.dev.stop.is_none()
            && until.is_none_or(|n| n > self.step())
        {
            return self.run_live(until, obs);
        }
        self.run_once(until, obs)
    }

    /// Run one attempt when the caller owns a restart point and handles
    /// [`Skid`]. Live machines should use [`Machine::run`].
    pub fn run_once(&mut self, until: Option<u64>, obs: &mut dyn Observer) -> Result<Outcome> {
        self.run_attempt(until, obs, None)
    }

    fn run_attempt(
        &mut self,
        until: Option<u64>,
        obs: &mut dyn Observer,
        refresh: Option<u64>,
    ) -> Result<Outcome> {
        let mut started = None;
        loop {
            if started != Some(self.dev.step)
                && let Some(turn) = self.turn_at(self.dev.step)
            {
                let turn = turn.clone();
                self.dev.start_turn(turn.horizon, turn.frames);
                started = Some(self.dev.step);
            }
            self.resume_counting()?;
            self.interrupt.entered();
            let outcome = self.run_counted(until, obs, refresh);
            self.interrupt.left();
            let paused = self.pause_counting();
            let outcome = outcome?;
            paused?;
            // A turn that did not move the machine on ends the run: the
            // turn after it would start at the same step.
            let next_turn = matches!(outcome, Outcome::Paused)
                && until.is_none_or(|until| self.dev.step < until)
                && !obs.stop()
                && started != Some(self.dev.step)
                && self.turn_at(self.dev.step).is_some();
            if !next_turn {
                return Ok(outcome);
            }
        }
    }

    /// Gives the machine the turns of a cluster run to replay without its
    /// peers, in the order of their steps: at the step of each turn, the
    /// machine takes the turn's horizon and frames, as it did in the
    /// cluster. The frames it sends go nowhere.
    pub fn set_turns(&mut self, turns: Vec<TurnRecord>) -> Result<()> {
        if let Some(pair) = turns.windows(2).find(|pair| pair[0].step >= pair[1].step) {
            bail!(
                "a turn at step {} after a turn at step {}",
                pair[1].step,
                pair[0].step
            );
        }
        self.turns = turns;
        Ok(())
    }

    /// Stops the replay of a cluster run's turns: the machine runs on
    /// alone, with no horizon, as a fork of the run does.
    pub fn end_replay(&mut self) {
        self.turns.clear();
        self.dev.clock.horizon = None;
    }

    /// The turn that starts at step `step`, if any.
    fn turn_at(&self, step: u64) -> Option<&TurnRecord> {
        self.turns
            .binary_search_by_key(&step, |turn| turn.step)
            .ok()
            .map(|at| &self.turns[at])
    }

    /// A way for another thread to stop this machine's run between two
    /// instructions: `run` then returns [`Outcome::Interrupted`].
    pub fn interrupter(&self) -> Interrupter {
        Interrupter(self.interrupt.clone())
    }

    /// Resume counting on the vCPU thread. The run loop arms the overflow.
    fn resume_counting(&mut self) -> Result<()> {
        if let Some((counter, _)) = &self.pmu {
            counter.resume()?;
        }
        if let Some(work) = &self.work {
            work.counter.resume()?;
        }
        Ok(())
    }

    /// Stops the counters until the machine runs again, the overflow
    /// with them, so neither counts another machine's guest.
    fn pause_counting(&mut self) -> Result<()> {
        if let Some((counter, _)) = &self.pmu {
            counter.pause()?;
        }
        if let Some(work) = &mut self.work {
            work.counter.pause()?;
            work.overflow.disarm()?;
        }
        self.branch_interrupt_disarmed();
        self.fixed_disarmed();
        self.release_walk()
    }

    fn run_counted(
        &mut self,
        until: Option<u64>,
        obs: &mut dyn Observer,
        refresh: Option<u64>,
    ) -> Result<Outcome> {
        self.skipped.clear();
        if let Some(stop) = self.dev.stop {
            return Ok(Outcome::Stopped(stop));
        }
        if until.is_some_and(|u| u <= self.dev.step) || self.dev.clock.at_horizon() {
            return Ok(Outcome::Paused);
        }

        // A deadline is watched only while this thread is in here, so no
        // signal reaches it once it has left.
        let watchdog = self.deadline.clone().map(watchdog::Watchdog::start);
        let expired = watchdog.as_ref().map(|w| w.expired());
        self.last_exit = std::time::Instant::now();

        if let (ClockSource::Branches(event), None) = (self.config.clock, &self.work) {
            self.work = Some(Work::open(event, self.work_base)?);
        }

        loop {
            if expired
                .as_ref()
                .is_some_and(|e| e.load(std::sync::atomic::Ordering::Relaxed))
            {
                let stop = Stop::TimedOut(self.stall()?);
                self.dev.stop = Some(stop);
                self.dev.end_trace(stop, obs)?;
                return Ok(Outcome::Stopped(stop));
            }
            if let Some(stop) = self.dev.stall_if_idle(obs)? {
                return Ok(Outcome::Stopped(stop));
            }
            let target = self.aim_preemption()?;
            if let Some(stop) = self.close_in_on_branches()? {
                return Ok(Outcome::Debug(stop));
            }
            // An interruption asked for before the guest runs, or while
            // the machine was between runs.
            if self.interrupt.take() {
                return Ok(Outcome::Interrupted);
            }
            self.step_across_the_boundary()?;

            // The port of a counted exit; MMIO exits count under MMIO_PORT.
            const MMIO_PORT: u16 = 0xffff;
            let mut debug_stop = None;
            let exit = self.vcpu.run();
            // A retry resumes with the same observer. Check a missed
            // interrupt before a port access can write to the trace.
            if let (Some(target), Some(work)) = (target, &self.work)
                && matches!(
                    exit,
                    Ok(VcpuExit::IoOut(..)
                        | VcpuExit::IoIn(..)
                        | VcpuExit::MmioRead(..)
                        | VcpuExit::MmioWrite(..))
                )
            {
                let count = work.count()?;
                if count >= target {
                    return Err(Skid {
                        step: self.dev.step + 1,
                        past: count - target,
                    }
                    .into());
                }
            }
            let counted = match exit {
                // Each step takes the read and write records the guest
                // buffered before it, ahead of what the step itself
                // records.
                Ok(exit) => match exit {
                    VcpuExit::IoOut(port, data) => {
                        self.dev.step += 1;
                        self.dev.drain_io(obs)?;
                        self.dev.io_out(port, data, obs)?;
                        Some(port)
                    }
                    VcpuExit::IoIn(port, data) => {
                        self.dev.step += 1;
                        self.dev.drain_io(obs)?;
                        self.dev.io_in(port, data)?;
                        Some(port)
                    }
                    VcpuExit::MmioRead(_, data) => {
                        self.dev.step += 1;
                        self.dev.drain_io(obs)?;
                        data.fill(0xff);
                        Some(MMIO_PORT)
                    }
                    VcpuExit::MmioWrite(..) => {
                        self.dev.step += 1;
                        self.dev.drain_io(obs)?;
                        Some(MMIO_PORT)
                    }
                    VcpuExit::Shutdown => {
                        self.dev.stop = Some(Stop::TripleFault);
                        None
                    }
                    // A signal to the monitor thread, a counter overflow
                    // among them, or a debug exit: not the guest's doing,
                    // so not a step of its own. A debugger's trap ends the
                    // run for the debugger once the timer has had its say.
                    VcpuExit::Debug(arch) => {
                        debug_stop = self.debug_exit(arch.exception, arch.pc, arch.dr6)?;
                        None
                    }
                    VcpuExit::Intr => None,
                    VcpuExit::Hlt => bail!("the VM executed HLT; is its kernel built for Rewind?"),
                    other => bail!("unexpected exit at step {}: {other:?}", self.dev.step),
                },
                Err(e) if e.errno() == libc::EINTR || e.errno() == libc::EAGAIN => None,
                Err(e) => return Err(e).context("KVM_RUN"),
            };

            // A machine that stopped ends its trace here, whether a step
            // stopped it, as an exit or a stall does, or no step did, as a
            // triple fault.
            if let Some(stop) = self.dev.stop {
                self.dev.end_trace(stop, obs)?;
                return Ok(Outcome::Stopped(stop));
            }
            if counted.is_some() && self.deadline.is_some() {
                self.last_exit = std::time::Instant::now();
            }
            let Some(port) = counted else {
                // Deliver a timer before reporting a simultaneous debugger stop.
                let preempted = match target {
                    Some(count) => self.reached_preemption(count, &mut debug_stop)?,
                    None => false,
                };
                if preempted {
                    self.dev.step += 1;
                    self.dev.drain_io(obs)?;
                    self.after_step(Quantum::Skip)?;
                }
                if let Some(stop) = debug_stop {
                    return Ok(Outcome::Debug(stop));
                }
                if preempted
                    && (until.is_some_and(|u| self.dev.step >= u)
                        || obs.stop()
                        || self.refresh_due(refresh, None)
                        || self.dev.clock.at_horizon())
                {
                    return Ok(Outcome::Paused);
                }
                // A signal pulled the vCPU out of the guest: an
                // interrupter's, which stops the run here, between two
                // instructions, or the watchdog's or the counter's, which
                // the next round of the loop looks at.
                if self.interrupt.take() {
                    return Ok(Outcome::Interrupted);
                }
                continue;
            };
            if self.config.preemption == Preemption::FixedV1 {
                self.reset_preemption()?;
            }
            if let Some(profile) = &mut self.profile {
                // Keyed by the caller, read off the top of the guest stack,
                // for exits made from a small leaf like the clock read.
                let regs = self.vcpu.get_regs()?;
                let mut at = regs.rip;
                if let Ok(t) = self.vcpu.translate_gva(regs.rsp) {
                    let mut ret = [0u8; 8];
                    if t.valid != 0 && self.dev.ram.read(t.physical_address, &mut ret).is_ok() {
                        at = u64::from_le_bytes(ret);
                    }
                }
                *profile.entry((port, at)).or_default() += 1;
            }
            if let Some((counter, hash)) = &mut self.pmu {
                let count = counter.read()?;
                *hash = (*hash ^ count).wrapping_mul(0x100_0000_01b3);
            }
            self.after_step(Quantum::Add)?;
            self.dev.write_event(obs);

            // A machine in a cluster stops at its horizon, for its peers
            // to catch up. The step that reached it may end past it.
            if until.is_some_and(|u| self.dev.step >= u)
                || obs.stop()
                || self.refresh_due(refresh, Some(port))
                || self.dev.clock.at_horizon()
            {
                return Ok(Outcome::Paused);
            }
        }
    }

    // Never replay through a console poll. The input stream may have
    // consumed bytes even when the poll returned an empty buffer.
    fn refresh_due(&self, refresh: Option<u64>, port: Option<u16>) -> bool {
        refresh.is_some_and(|limit| {
            self.branches() >= limit
                || (self.dev.input.is_some()
                    && (port == Some(pv::PORT_IDLE)
                        || self.step().is_multiple_of(INPUT_POLL_STEPS)))
        })
    }

    /// Moves time for the step just taken, and sends the interrupt if the
    /// timer is due or the schedule asks for a reschedule here.
    fn after_step(&mut self, quantum: Quantum) -> Result<()> {
        if quantum == Quantum::Add {
            self.dev.clock.tick();
        }
        if let Some(work) = &mut self.work {
            self.dev.clock.now += work.advance()? * PS_PER_BRANCH / 1000;
            work.overflow.disarm()?;
            self.branch_interrupt_disarmed();
        }
        // The guest's scheduler clock reads this without an exit, so it is
        // refreshed at every step.
        if let Some(shared) = self.dev.shared {
            let now = self.dev.clock.now.to_le_bytes();
            self.dev.ram.write(shared + pv::SHARED_NOW, &now)?;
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
                .ram
                .write(shared + pv::SHARED_STALL_NS, &(ns as u32).to_le_bytes())?;
            reasons |= pv::PENDING_STALL;
        }
        if let (Some(seed), Some(shared)) =
            (self.dev.schedule.reseed_at(self.dev.step), self.dev.shared)
        {
            let bytes = Schedule::reseed_bytes(seed, self.dev.step);
            self.dev.ram.write(shared + pv::SHARED_RESEED, &bytes)?;
            reasons |= pv::PENDING_RESEED;
        }
        if self.dev.inspect {
            reasons |= pv::PENDING_INSPECT;
        }
        if self.dev.input.is_some() && self.deliver_input()? {
            reasons |= pv::PENDING_INPUT;
        }
        if self.dev.net.is_some() && self.dev.deliver_frames()? {
            reasons |= pv::PENDING_NET;
        }
        if reasons != 0 && self.inject(reasons)? {
            // A timer or a request counts as delivered once the APIC takes
            // it; until then it stays pending and goes again at the next
            // exit.
            if reasons & pv::PENDING_TIMER != 0 {
                self.dev.clock.deadline = None;
            }
            self.dev.inspect = false;
            self.dev.input_sent = false;
            if let Some(net) = &mut self.dev.net {
                net.sent = false;
            }
        }
        Ok(())
    }

    /// Maps `image` into the extras slot, for a fork: the VM sees it as the
    /// slot's persistent memory from the next access on. The host mapping
    /// is replaced in place, and KVM follows host mappings, so the slot
    /// itself does not change.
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
        // SAFETY: the target range lies inside the slot's own mapping, which
        // this machine owns; MAP_FIXED replaces those pages with the file's.
        let mapped = unsafe {
            libc::mmap(
                slot.host_addr() as *mut libc::c_void,
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE | libc::MAP_FIXED,
                std::os::fd::AsRawFd::as_raw_fd(&file),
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

    /// Gives the VM console input from now on, typed through `input`.
    pub fn set_input(&mut self, input: Box<dyn Input>) {
        self.dev.input = Some(input);
    }

    /// Gives the machine the NICs `nics`. The guest kernel finds them at
    /// setup. A restored machine keeps the sent flag and the waiting
    /// frames of its keyframe.
    pub fn set_network(&mut self, nics: Vec<net::Nic>) -> Result<()> {
        let old = self.dev.net.take().unwrap_or_default();
        self.dev.net = Some(net::Net {
            sent: old.sent,
            rx: old.rx,
            ..net::Net::new(nics)?
        });
        Ok(())
    }

    /// Moves typed bytes into the shared page when the VM has taken the
    /// last ones, checking for new typing every so often while the VM is
    /// busy. True when there is input whose interrupt is still to send.
    fn deliver_input(&mut self) -> Result<bool> {
        if self.dev.step.is_multiple_of(INPUT_POLL_STEPS)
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

        // The kernel zeroes the length when it has taken the last bytes.
        let mut len = [0u8; 4];
        self.dev.ram.read(shared + pv::SHARED_INPUT_LEN, &mut len)?;
        if u32::from_le_bytes(len) != 0 {
            return Ok(false);
        }
        let n = self.dev.typed.len().min(pv::INPUT_MAX);
        let chunk: Vec<u8> = self.dev.typed.drain(..n).collect();
        self.dev.ram.write(shared + pv::SHARED_INPUT, &chunk)?;
        self.dev
            .ram
            .write(shared + pv::SHARED_INPUT_LEN, &(n as u32).to_le_bytes())?;
        self.dev.input_sent = true;
        Ok(true)
    }

    /// Asks the VM to start an inspection: `/init --inspect` with `args`,
    /// whose answer arrives as records like any process's output. The
    /// interrupt goes out now, so the VM takes it on resuming from this
    /// step, in the task that made this step's exit: the kernel names that
    /// task as the one running, where the next exit may be another task's
    /// or the idle task's. An interrupt the APIC does not accept goes again
    /// at the next exit. Only for machines forked from a run, since the
    /// request is not part of any recording.
    pub fn request_inspection(&mut self, args: &[String]) -> Result<()> {
        let shared = self
            .dev
            .shared
            .context("the VM has not finished booting at this step")?;
        let request = encode_request(args)?;
        self.dev.ram.write(
            shared + pv::SHARED_REQUEST_LEN,
            &(request.len() as u32).to_le_bytes(),
        )?;
        self.dev.ram.write(shared + pv::SHARED_REQUEST, &request)?;
        self.dev.inspect = !self.inject(pv::PENDING_INSPECT)?;
        Ok(())
    }

    /// Records why in the shared page and sends the monitor's interrupt as
    /// an MSI to the one local APIC. False when the guest has no shared page
    /// yet or its APIC is not accepting interrupts.
    fn inject(&mut self, reasons: u32) -> Result<bool> {
        let Some(shared) = self.dev.shared else {
            return Ok(false);
        };
        let at = shared + pv::SHARED_PENDING;
        let mut pending = [0u8; 4];
        self.dev.ram.read(at, &mut pending)?;
        let pending = u32::from_le_bytes(pending) | reasons;
        self.dev.ram.write(at, &pending.to_le_bytes())?;

        let msi = kvm_msi {
            address_lo: APIC_BASE as u32,
            address_hi: 0,
            data: CALLBACK_VECTOR,
            ..Default::default()
        };
        let taken = self.vm.signal_msi(msi)? > 0;
        if taken {
            // An interrupt the APIC holds wakes a guest that said it was
            // idle: it is taken right after the idle exit's port write.
            self.dev.idle = false;
            // The same holds for a guest parked at its horizon. The exit
            // that parks the guest can also take its timer, which clears
            // the deadline. A parked machine with no deadline and no frame
            // never runs again, thus the cluster stalls while the guest
            // has an interrupt to take.
            self.dev.parked = false;
        }
        Ok(taken)
    }
}

impl Devices {
    /// Starts a cluster turn that runs to `horizon`, with `frames`
    /// waiting for the machine. A machine with no NIC drops them.
    fn start_turn(&mut self, horizon: Option<u64>, frames: Vec<cluster::Frame>) {
        self.clock.horizon = horizon;
        self.parked = false;
        match &mut self.net {
            Some(net) => {
                net.rx = frames.into();
                self.clock.rx_at = net.rx_at();
            }
            None => self.clock.rx_at = None,
        }
    }

    /// Stops the machine as stalled when the guest's last exit said
    /// nothing is runnable with no timer armed and nothing has been sent
    /// to wake it since: a request still waiting for the APIC goes again
    /// at the exit the guest makes, and one the APIC took is taken right
    /// after that exit. None when the guest can run on.
    fn stall_if_idle(&mut self, obs: &mut dyn Observer) -> Result<Option<Stop>> {
        if !self.idle {
            return Ok(None);
        }
        self.idle = false;
        if self.inspect {
            return Ok(None);
        }
        let stop = Stop::Stalled;
        self.stop = Some(stop);
        self.end_trace(stop, obs)?;
        Ok(Some(stop))
    }

    fn io_out(&mut self, port: u16, data: &[u8], obs: &mut dyn Observer) -> Result<()> {
        let value = port_value(data);
        match port {
            pv::PORT_EMIT => {
                let mut len = [0u8; 4];
                self.ram.read(value as u64, &mut len)?;
                let len = u32::from_le_bytes(len) as usize;
                if !(pv::RECORD_HEADER..=pv::RECORD_MAX).contains(&len) {
                    bail!("VM record at step {} has length {len}", self.step);
                }
                self.record_buffer.resize(len, 0);
                self.ram.read(value as u64, &mut self.record_buffer)?;
                let record = &self.record_buffer;
                // A switch joins the pending batch, which is written first
                // when it had no room for the switch.
                if rewind_trace::switches::is_switch(record)
                    && let Some(encoder) = self.switches.as_mut()
                {
                    if let Some(batch) = encoder.add(self.step, record)? {
                        obs.record(self.step, &batch);
                    }
                    return Ok(());
                }

                // Any other record is an event, which waits in the record
                // buffer for the clock of its step (write_event). Emitting
                // a record is all this step does, so nothing else is
                // written in between and nothing stops the machine.
                self.event_pending = true;
            }
            pv::PORT_TIMER => {
                let delta = value as u64;
                let slack = if delta == 0 {
                    0
                } else {
                    self.timer_armed_at = Some(self.step);
                    self.schedule.slack_at(self.step)
                };
                self.clock.arm(delta + slack);
            }
            pv::PORT_IDLE => {
                // With a person typing, idle time passes in real time: wait
                // for input until the next timer is due, and only jump to
                // the timer when none came.
                if let Some(input) = &mut self.input {
                    if !self.typed.is_empty() || self.input_sent {
                        return Ok(());
                    }
                    let timeout = self.clock.deadline.map(|deadline| {
                        std::time::Duration::from_nanos(deadline.saturating_sub(self.clock.now))
                    });
                    let bytes = input.wait(timeout);
                    if !bytes.is_empty() {
                        self.typed.extend(bytes);
                        return Ok(());
                    }
                }
                // A pending request wakes the VM like a timer would.
                // With neither, the guest is idle for good unless an
                // interrupt is sent before it runs again (stall_if_idle).
                // A machine parked at its horizon is not idle for good:
                // a peer can still send it a frame.
                self.clock.rx_at = self.net_rx_at()?;
                match self.clock.idle() {
                    pv::Idle::Never if !self.inspect => self.idle = true,
                    pv::Idle::Parked => self.parked = true,
                    _ => {}
                }
            }
            pv::PORT_NET => self.take_sent()?,
            pv::PORT_EXIT => {
                self.stop = Some(Stop::Guest(GuestExit::from_port(value)));
            }
            pv::PORT_SETUP => {
                let shared = value as u64;
                pv::check_interface(self.guest_interface(shared)?)?;
                self.ram
                    .write(shared + pv::SHARED_EPOCH, &self.epoch.to_le_bytes())?;
                self.shared = Some(shared);
                if let Some(net) = &self.net {
                    self.ram
                        .write(shared + pv::SHARED_NET_NICS, &net.setup_bytes())?;
                }
                self.io = Some(rewind_trace::io_records::Encoder::new());
                self.switches = Some(rewind_trace::switches::Encoder::new());
            }
            pv::PORT_COM1 => obs.serial(self.step, data[0]),
            _ => {}
        }
        Ok(())
    }

    /// Writes the event the guest emitted on this step, if it emitted
    /// one, stamped with the clock. The run calls this once the step has
    /// moved the clock, so the stamp is the clock as the step left it:
    /// what the guest computed since the step before is counted in the
    /// time of the event that ended it.
    fn write_event(&mut self, obs: &mut dyn Observer) {
        if !std::mem::take(&mut self.event_pending) {
            return;
        }
        rewind_trace::stamp_into(&self.record_buffer, self.clock.now, &mut self.event_buffer);
        obs.record(self.step, &self.event_buffer);
    }

    /// Writes the switches pending from an earlier window of steps as a
    /// batch at this step, ahead of anything else the step records.
    fn flush_switches(&mut self, obs: &mut dyn Observer) {
        // The clock is still as the step before left it, which is the time
        // of that step's switch.
        if let Some(encoder) = self.switches.as_mut() {
            for batch in encoder.at_step(self.step, self.clock.now) {
                obs.record(self.step, &batch);
            }
        }
    }

    /// Writes the switches still pending at the run's end as a batch at
    /// this step.
    fn finish_switches(&mut self, obs: &mut dyn Observer) {
        if let Some(encoder) = self.switches.as_mut() {
            for batch in encoder.finish(self.clock.now) {
                obs.record(self.step, &batch);
            }
        }
    }

    /// Ends the trace of a machine that stopped as `stop`, whichever way
    /// a machine stops. The trace holds what the inputs decide up to the
    /// last step, so a replay that pauses at that step and finishes its
    /// switches ([`Machine::finish_switches`]) makes the same trace.
    fn end_trace(&mut self, stop: Stop, obs: &mut dyn Observer) -> Result<()> {
        // A guest that stopped by itself did so at the same instruction in
        // every execution, so the trace takes what the guest buffered since
        // the last step. The time limit lands wherever the host's signal
        // finds the guest between two exits. How many records the guest
        // had buffered by then is the host's doing, so the trace leaves
        // them out.
        if !matches!(stop, Stop::TimedOut(_)) {
            self.drain_io(obs)?;
        }

        // Every pending switch was a step at or before the last one,
        // whatever stopped the machine.
        self.finish_switches(obs);
        Ok(())
    }

    /// Takes the read and write records the guest buffered since the step
    /// before, with how many it had no room for, into the trace at this
    /// step, and sets both back to 0 for the guest to go on from, after
    /// the switches an earlier window left pending. Nothing for a guest
    /// kernel that buffers none.
    fn drain_io(&mut self, obs: &mut dyn Observer) -> Result<()> {
        self.flush_switches(obs);
        let (Some(shared), Some(encoder)) = (self.shared, self.io.as_mut()) else {
            return Ok(());
        };
        let read_u32 = |ram: &Mapping, at: u64| -> Result<u32> {
            let mut bytes = [0u8; 4];
            ram.read(shared + at, &mut bytes)?;
            Ok(u32::from_le_bytes(bytes))
        };
        let head = read_u32(&self.ram, pv::SHARED_IO_HEAD)?;
        let lost = read_u32(&self.ram, pv::SHARED_IO_LOST)?;
        if head == 0 && lost == 0 {
            return Ok(());
        }

        // The buffer, up to its fill, which the guest never sets past its
        // size.
        let size = read_u32(&self.ram, pv::SHARED_IO_SIZE)?;
        let mut at = [0u8; 8];
        self.ram.read(shared + pv::SHARED_IO_BUF, &mut at)?;
        let len = head.min(size) as usize;
        let mut buffered = vec![0u8; len.min(pv::IO_BUF_MAX)];
        self.ram.read(u64::from_le_bytes(at), &mut buffered)?;
        self.ram
            .write(shared + pv::SHARED_IO_HEAD, &0u32.to_le_bytes())?;
        self.ram
            .write(shared + pv::SHARED_IO_LOST, &0u32.to_le_bytes())?;

        let mut wakes = Vec::new();
        for record in encoder.encode(self.step, &buffered, lost, &mut wakes) {
            obs.record(self.step, &record);
        }

        // The wakes join the switches' pending batch, which is written
        // first when it had no room for one.
        if let Some(switches) = self.switches.as_mut() {
            for wake in &mut wakes {
                wake.ns = self.clock.now;
                if let Some(batch) = switches.add_wake(wake) {
                    obs.record(self.step, &batch);
                }
            }
        }
        Ok(())
    }

    /// The interface the guest kernel named in its shared page at
    /// `shared`.
    fn read_shared_u32(&self, shared: u64, at: u64) -> Result<u32> {
        let mut bytes = [0u8; 4];
        self.ram.read(shared + at, &mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn read_shared_u64(&self, shared: u64, at: u64) -> Result<u64> {
        let mut bytes = [0u8; 8];
        self.ram.read(shared + at, &mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    /// Takes the frames in the guest's send buffer at a write to
    /// [`pv::PORT_NET`], stamped with the clock, and sets the buffer's fill
    /// back to 0.
    fn take_sent(&mut self) -> Result<()> {
        let Some(shared) = self.shared else {
            bail!("a write to the network port before setup");
        };
        if self.net.is_none() {
            bail!("a write to the network port, but the machine has no NIC");
        }
        let at = self.read_shared_u64(shared, pv::SHARED_NET_TX)?;
        let size = self.read_shared_u32(shared, pv::SHARED_NET_TX_SIZE)?;
        let head = self.read_shared_u32(shared, pv::SHARED_NET_TX_HEAD)?;
        let mut buf = vec![0u8; (head.min(size) as usize).min(pv::NET_BUF_MAX)];
        self.ram.read(at, &mut buf)?;
        self.ram
            .write(shared + pv::SHARED_NET_TX_HEAD, &0u32.to_le_bytes())?;
        let now = self.clock.now;
        self.net
            .as_mut()
            .unwrap_or_else(|| unreachable!())
            .take_sent(&buf, now)
    }

    /// When the next frame can go into the guest's receive buffer: the
    /// arrival of the next frame, but None while the guest still has
    /// frames in the buffer, as only the guest can empty it. Thus an idle
    /// guest wakes for a frame only when it can take it.
    fn net_rx_at(&self) -> Result<Option<u64>> {
        let (Some(shared), Some(net)) = (self.shared, &self.net) else {
            return Ok(None);
        };
        if net.sent || self.read_shared_u32(shared, pv::SHARED_NET_RX_HEAD)? != 0 {
            return Ok(None);
        }
        Ok(net.rx_at())
    }

    /// Moves the frames that have arrived into the guest's receive buffer
    /// when the guest has taken the last ones, and sets the clock's next
    /// arrival. True when there are frames whose interrupt is still to
    /// send. A guest kernel with no receive buffer gets no frames: they
    /// drop when they arrive.
    fn deliver_frames(&mut self) -> Result<bool> {
        let (Some(shared), Some(net)) = (self.shared, &self.net) else {
            return Ok(false);
        };
        if net.sent {
            return Ok(true);
        }
        let now = self.clock.now;
        let rx = self.read_shared_u64(shared, pv::SHARED_NET_RX)?;
        let head = self.read_shared_u32(shared, pv::SHARED_NET_RX_HEAD)?;
        let size = self.read_shared_u32(shared, pv::SHARED_NET_RX_SIZE)? as usize;
        let net = self.net.as_mut().unwrap_or_else(|| unreachable!());
        if rx == 0 {
            while net.rx_at().is_some_and(|at| at <= now) {
                net.rx.pop_front();
            }
            self.clock.rx_at = net.rx_at();
            return Ok(false);
        }
        if head != 0 {
            self.clock.rx_at = None;
            return Ok(false);
        }
        let buf = net.fill_rx(now, size);
        if buf.is_empty() {
            if net.rx_at().is_some_and(|at| at <= now) {
                bail!("the guest's receive buffer of {size} bytes has no room for a frame");
            }
            self.clock.rx_at = net.rx_at();
            return Ok(false);
        }
        net.sent = true;
        self.clock.rx_at = None;
        self.ram.write(rx, &buf)?;
        self.ram.write(
            shared + pv::SHARED_NET_RX_HEAD,
            &(buf.len() as u32).to_le_bytes(),
        )?;
        Ok(true)
    }

    pub(crate) fn guest_interface(&self, shared: u64) -> Result<u32> {
        let mut version = [0u8; 4];
        self.ram.read(shared + pv::SHARED_INTERFACE, &mut version)?;
        Ok(u32::from_le_bytes(version))
    }

    fn io_in(&mut self, port: u16, data: &mut [u8]) -> Result<()> {
        match port {
            pv::PORT_CLOCK => {
                let shared = self.shared.context("the VM read the clock before setup")?;
                let now = self.clock.now;
                self.ram
                    .write(shared + pv::SHARED_NOW, &now.to_le_bytes())?;

                // A string read (`rep insl`) asks for several reads in one
                // exit, and each gets the clock's low 32 bits.
                let bytes = (now as u32).to_le_bytes();
                for (i, b) in data.iter_mut().enumerate() {
                    *b = bytes[i % bytes.len()];
                }
            }
            pv::PORT_COM1_LSR => data.fill(pv::LSR_IDLE),
            _ => data.fill(0xff),
        }
        Ok(())
    }
}

/// An inspection request as the shared page holds it: each of `args` and
/// a NUL. Refused when the guest kernel would not pass all of it on: more
/// bytes than it reads, or more arguments than it hands init, the rest of
/// which it drops without a word.
fn encode_request(args: &[String]) -> Result<Vec<u8>> {
    if args.len() > pv::REQUEST_ARGS_MAX {
        bail!(
            "the inspection request has {} arguments; the guest kernel passes on {}",
            args.len(),
            pv::REQUEST_ARGS_MAX
        );
    }
    let mut request = Vec::new();
    for arg in args {
        if arg.contains('\0') {
            bail!("an inspection argument contains NUL: {arg:?}");
        }
        request.extend_from_slice(arg.as_bytes());
        request.push(0);
    }
    if request.len() > pv::REQUEST_MAX {
        bail!(
            "the inspection request is {} bytes; the most is {}",
            request.len(),
            pv::REQUEST_MAX
        );
    }
    Ok(request)
}

/// A port write's value, zero-extended from however many bytes it wrote.
fn port_value(data: &[u8]) -> u32 {
    let mut bytes = [0u8; 4];
    bytes[..data.len().min(4)].copy_from_slice(&data[..data.len().min(4)]);
    u32::from_le_bytes(bytes)
}

#[cfg(test)]
mod tests {
    // Port reads the guest makes, answered by a machine's devices built
    // without KVM: one page of RAM holding the shared page at 0.
    use super::*;

    const QUANTUM: u64 = 5000;
    const PAGE: usize = 4096;

    #[test]
    fn repeated_switch_exits_do_not_allocate() {
        // Warm the encoder and guest buffer, then emit the same task without a batch flush.
        const SWITCH_KIND: u16 = 14;
        const TASK_PID: u32 = 40;
        const TASK_TID: u32 = 41;
        const TASK_NAME: &[u8] = b"worker\0";
        const WARM_STEPS: u64 = 32;
        const MEASURED_STEPS: u64 = 8;
        let mut dev = devices(0);
        dev.switches = Some(rewind_trace::switches::Encoder::new());
        let mut record = Vec::new();
        // The header, the system call the task before blocked in (none),
        // then the task's name.
        const NO_SYSCALL: i32 = -1;
        record.extend_from_slice(&((pv::RECORD_HEADER + 4 + TASK_NAME.len()) as u32).to_le_bytes());
        record.extend_from_slice(&SWITCH_KIND.to_le_bytes());
        record.extend_from_slice(&0u16.to_le_bytes());
        record.extend_from_slice(&TASK_PID.to_le_bytes());
        record.extend_from_slice(&TASK_TID.to_le_bytes());
        record.extend_from_slice(&0u32.to_le_bytes());
        record.extend_from_slice(&NO_SYSCALL.to_le_bytes());
        record.extend_from_slice(TASK_NAME);
        dev.ram.write(IO_BUF, &record).unwrap();
        let pointer = (IO_BUF as u32).to_le_bytes();
        let mut kept = Kept::default();
        for step in 1..=WARM_STEPS {
            dev.step = step;
            dev.io_out(pv::PORT_EMIT, &pointer, &mut kept).unwrap();
        }

        let allocations = test_alloc::count(|| {
            for step in WARM_STEPS + 1..=WARM_STEPS + MEASURED_STEPS {
                dev.step = step;
                dev.io_out(pv::PORT_EMIT, &pointer, &mut kept).unwrap();
            }
        });
        assert_eq!(allocations, 0);
        assert!(kept.0.is_empty());
    }

    #[test]
    fn the_extras_slot_is_reserved_only_where_the_host_reaches_it() {
        // Address widths on both sides of the slot's 39 bits: 36 is an Ivy
        // Bridge's. A narrow host records the host model without the slot
        // and refuses both fixed models, which show the guest 39 bits.
        assert_eq!(EXTRAS_ADDRESS_BITS, 39);
        assert_eq!(extras_for_bits(CpuModel::V3, 39).unwrap(), Extras::Reserved);
        assert_eq!(
            extras_for_bits(CpuModel::V3Compat, 39).unwrap(),
            Extras::Reserved
        );
        assert!(extras_for_bits(CpuModel::V3Compat, 36).is_err());
        assert_eq!(
            extras_for_bits(CpuModel::Host, 48).unwrap(),
            Extras::Reserved
        );
        assert_eq!(extras_for_bits(CpuModel::Host, 36).unwrap(), Extras::Absent);
        let refused = extras_for_bits(CpuModel::V3, 36).unwrap_err().to_string();
        assert!(
            refused.contains("36") && refused.contains("--cpu host"),
            "{refused}"
        );
    }

    #[test]
    fn a_recorded_slot_past_the_host_says_where_it_replays() {
        // A recorded run that reserves the extras slot, rebuilt on hosts on
        // both sides of the slot's 39 bits: the narrower one refuses, says
        // to replay where the bits are, and offers recording again only as
        // a different run.
        recorded_slot_fits(EXTRAS_ADDRESS_BITS).unwrap();
        let refused = recorded_slot_fits(36).unwrap_err().to_string();
        assert_eq!(
            refused,
            "this run reserves the extras slot, which needs 39 physical address bits, and this \
             CPU reaches 36; replay it on a host whose CPU reaches 39. Recording it again here \
             with --cpu host makes a different run, without the slot"
        );
    }

    /// The devices of a machine that has set up its shared page at 0,
    /// with a page after it for the guest's record buffer.
    fn devices(now: u64) -> Devices {
        let mut clock = Clock::new(QUANTUM);
        clock.now = now;
        Devices {
            ram: Mapping::anonymous(2 * PAGE).unwrap(),
            clock,
            schedule: Schedule::default(),
            shared: Some(0),
            epoch: 0,
            step: 0,
            stop: None,
            inspect: false,
            idle: false,
            parked: false,
            input: None,
            typed: std::collections::VecDeque::new(),
            input_sent: false,
            net: None,
            timer_armed_at: None,
            io: Some(rewind_trace::io_records::Encoder::new()),
            switches: None,
            record_buffer: Vec::new(),
            event_pending: false,
            event_buffer: Vec::new(),
        }
    }

    /// Where the tests' guest keeps its record buffer, and how big it is.
    const IO_BUF: u64 = PAGE as u64;
    const IO_SIZE: u32 = PAGE as u32;

    /// Lays `buffered` into the record buffer as the guest would, with
    /// `lost` records it had no room for.
    fn buffer(dev: &mut Devices, buffered: &[u8], lost: u32) {
        dev.ram.write(IO_BUF, buffered).unwrap();
        dev.ram
            .write(pv::SHARED_IO_BUF, &IO_BUF.to_le_bytes())
            .unwrap();
        dev.ram
            .write(pv::SHARED_IO_SIZE, &IO_SIZE.to_le_bytes())
            .unwrap();
        dev.ram
            .write(pv::SHARED_IO_HEAD, &(buffered.len() as u32).to_le_bytes())
            .unwrap();
        dev.ram
            .write(pv::SHARED_IO_LOST, &lost.to_le_bytes())
            .unwrap();
    }

    /// A u32 field of the shared page.
    fn shared_u32(dev: &Devices, at: u64) -> u32 {
        let mut bytes = [0u8; 4];
        dev.ram.read(at, &mut bytes).unwrap();
        u32::from_le_bytes(bytes)
    }

    /// One write record as the guest lays it out.
    fn guest_write(tid: u32, pos: u64, count: u32) -> Vec<u8> {
        let mut r = Vec::new();
        let len = rewind_trace::io_records::GUEST_HEADER_LEN + 12;
        r.extend_from_slice(&(len as u16).to_le_bytes());
        r.extend_from_slice(&[1, 0]);
        r.extend_from_slice(&tid.to_le_bytes());
        r.extend_from_slice(&7u64.to_le_bytes());
        r.extend_from_slice(&1u32.to_le_bytes());
        r.extend_from_slice(&pos.to_le_bytes());
        r.extend_from_slice(&count.to_le_bytes());
        r
    }

    /// Keeps every record it is given, with its step.
    #[derive(Default)]
    struct Kept(Vec<(u64, Vec<u8>)>);
    impl Observer for Kept {
        fn record(&mut self, step: u64, record: &[u8]) {
            self.0.push((step, record.to_vec()));
        }
    }

    /// A mark record as the guest lays one out, from init.
    fn guest_mark(text: &[u8]) -> Vec<u8> {
        const MARK_KIND: u16 = 10;
        const INIT: u32 = 1;
        let mut r = Vec::new();
        r.extend_from_slice(&((pv::RECORD_HEADER + text.len()) as u32).to_le_bytes());
        r.extend_from_slice(&MARK_KIND.to_le_bytes());
        r.extend_from_slice(&0u16.to_le_bytes());
        r.extend_from_slice(&INIT.to_le_bytes());
        r.extend_from_slice(&INIT.to_le_bytes());
        r.extend_from_slice(&0u32.to_le_bytes());
        r.extend_from_slice(text);
        r
    }

    #[test]
    fn an_event_goes_into_the_trace_with_the_clock_its_step_leaves() {
        // Tests that an event's record is stamped with the clock after
        // the event's step, which counts what the guest computed up to
        // the event, and not with the clock the step began at. The guest
        // emits a mark at step 7 with the clock at 1,000: nothing is
        // recorded yet. The step then moves the clock to 6,000, as the
        // guest's branches since the step before do, and the event is
        // written: one record at step 7, a mark at 6,000. Writing again
        // writes nothing.
        const STEP: u64 = 7;
        const BEGAN_AT: u64 = 1_000;
        const LEFT_AT: u64 = 6_000;
        let mut dev = devices(BEGAN_AT);
        dev.step = STEP;
        dev.ram.write(IO_BUF, &guest_mark(b"hello")).unwrap();
        let pointer = (IO_BUF as u32).to_le_bytes();
        let mut kept = Kept::default();
        dev.io_out(pv::PORT_EMIT, &pointer, &mut kept).unwrap();
        assert!(kept.0.is_empty());

        dev.clock.now = LEFT_AT;
        dev.write_event(&mut kept);
        dev.write_event(&mut kept);
        assert_eq!(kept.0.len(), 1);
        let (step, record) = &kept.0[0];
        let event = rewind_trace::Event::decode(*step, record).unwrap();
        assert_eq!((event.step, event.ns), (STEP, LEFT_AT));
        assert_eq!(
            event.kind,
            rewind_trace::EventKind::Mark {
                text: "hello".into()
            }
        );
    }

    #[test]
    fn buffered_records_go_into_the_trace_at_the_step() {
        // Two writes and two lost records in the guest's buffer at step
        // 12: the trace gets them at step 12, and the buffer and the lost
        // count are back at 0 for the guest to go on from.
        let mut dev = devices(0);
        dev.step = 12;
        let buffered = [guest_write(3, 0, 10), guest_write(3, 10, 5)].concat();
        buffer(&mut dev, &buffered, 2);
        let mut kept = Kept::default();
        dev.drain_io(&mut kept).unwrap();

        assert!(kept.0.iter().all(|(step, _)| *step == 12));
        let log = rewind_trace::io_records::decode(&kept.0).unwrap();
        assert_eq!(log.records.len(), 3);
        assert_eq!(log.lost(), 2);
        assert_eq!(shared_u32(&dev, pv::SHARED_IO_HEAD), 0);
        assert_eq!(shared_u32(&dev, pv::SHARED_IO_LOST), 0);
    }

    /// A time limit that stopped a guest computing in user space.
    fn timed_out() -> Stop {
        Stop::TimedOut(Stall {
            rip: 0,
            mode: CpuMode::User,
            since_exit: std::time::Duration::ZERO,
        })
    }

    #[test]
    fn a_time_limit_leaves_buffered_records_out_of_the_trace() {
        // A write the guest buffered after its last exit, and a machine
        // that stops at its time limit: the trace gets nothing, as a replay
        // paused at the last step makes nothing, and the guest's buffer
        // stays as the guest left it. The same buffer under a triple
        // fault, which the guest reaches by itself, goes into the trace.
        let mut dev = devices(0);
        dev.step = 12;
        buffer(&mut dev, &guest_write(3, 0, 10), 0);
        let mut kept = Kept::default();
        dev.end_trace(timed_out(), &mut kept).unwrap();
        assert!(kept.0.is_empty());
        assert_ne!(shared_u32(&dev, pv::SHARED_IO_HEAD), 0);

        dev.end_trace(Stop::TripleFault, &mut kept).unwrap();
        let log = rewind_trace::io_records::decode(&kept.0).unwrap();
        assert_eq!(log.records.len(), 1);
        assert!(kept.0.iter().all(|(step, _)| *step == 12));
    }

    /// A switch record as the guest lays one out, to the thread `tid`.
    fn guest_switch(tid: u32) -> Vec<u8> {
        const SWITCH_KIND: u16 = 14;
        const TASK_PID: u32 = 40;
        const TASK_NAME: &[u8] = b"worker\0";
        let mut r = Vec::new();
        // The header, the system call the task before blocked in (none),
        // then the task's name.
        const NO_SYSCALL: i32 = -1;
        r.extend_from_slice(&((pv::RECORD_HEADER + 4 + TASK_NAME.len()) as u32).to_le_bytes());
        r.extend_from_slice(&SWITCH_KIND.to_le_bytes());
        r.extend_from_slice(&0u16.to_le_bytes());
        r.extend_from_slice(&TASK_PID.to_le_bytes());
        r.extend_from_slice(&tid.to_le_bytes());
        r.extend_from_slice(&0u32.to_le_bytes());
        r.extend_from_slice(&NO_SYSCALL.to_le_bytes());
        r.extend_from_slice(TASK_NAME);
        r
    }

    /// Devices whose guest switched to a thread at each of `steps`, with
    /// the switches still pending and the machine at the last of them.
    fn devices_with_pending_switches(steps: &[u64]) -> Devices {
        let mut dev = devices(0);
        dev.switches = Some(rewind_trace::switches::Encoder::new());
        let pointer = (IO_BUF as u32).to_le_bytes();
        let mut kept = Kept::default();
        for (i, step) in steps.iter().enumerate() {
            dev.step = *step;
            dev.ram.write(IO_BUF, &guest_switch(i as u32)).unwrap();
            dev.io_out(pv::PORT_EMIT, &pointer, &mut kept).unwrap();
        }
        assert!(kept.0.is_empty());
        dev
    }

    /// The steps of the switches in the batches among `records`.
    fn switch_steps(records: &[(u64, Vec<u8>)]) -> Vec<u64> {
        let mut decoder = rewind_trace::switches::Decoder::default();
        let mut switches = Vec::new();
        for (step, record) in records {
            assert!(rewind_trace::switches::is_batch(record));
            decoder
                .decode(*step, record, &mut switches, &mut Vec::new())
                .unwrap();
        }
        switches.iter().map(|s| s.step).collect()
    }

    #[test]
    fn every_stop_writes_the_pending_switches() {
        // Switches at steps 3 and 5 still pending, and a machine that
        // stops at step 6 each way a machine stops: a guest exit, a stall
        // at the idle port, a triple fault and the time limit. Each trace
        // ends with one batch at step 6 holding both switches.
        const SWITCHED_AT: [u64; 2] = [3, 5];
        const STOPPED_AT: u64 = 6;
        let exit_port = |port: u16| {
            let mut dev = devices_with_pending_switches(&SWITCHED_AT);
            dev.step = STOPPED_AT;
            let mut kept = Kept::default();
            dev.io_out(port, &0u32.to_le_bytes(), &mut kept).unwrap();
            (dev, kept)
        };
        let (exited, kept_exit) = exit_port(pv::PORT_EXIT);
        let (mut stalled, mut kept_stall) = exit_port(pv::PORT_IDLE);
        assert_eq!(stalled.stop, None);
        assert_eq!(
            stalled.stall_if_idle(&mut kept_stall).unwrap(),
            Some(Stop::Stalled)
        );
        assert_eq!(stalled.stop, Some(Stop::Stalled));
        let mut faulted = devices_with_pending_switches(&SWITCHED_AT);
        faulted.step = STOPPED_AT;
        faulted.stop = Some(Stop::TripleFault);
        let mut limited = devices_with_pending_switches(&SWITCHED_AT);
        limited.step = STOPPED_AT;
        limited.stop = Some(timed_out());

        for (mut dev, mut kept) in [
            (exited, kept_exit),
            (stalled, kept_stall),
            (faulted, Kept::default()),
            (limited, Kept::default()),
        ] {
            let stop = dev.stop.unwrap();
            dev.end_trace(stop, &mut kept).unwrap();
            assert_eq!(kept.0.len(), 1, "{stop:?}");
            assert_eq!(kept.0[0].0, STOPPED_AT, "{stop:?}");
            assert_eq!(switch_steps(&kept.0), SWITCHED_AT, "{stop:?}");
        }
    }

    #[test]
    fn an_idle_exit_stalls_only_when_nothing_wakes_the_guest() {
        // An idle exit with no timer armed and no request pending does
        // not stop the machine at the exit: the verdict waits for the
        // guest's next entry, where a request sent in between, one the
        // APIC took (which clears `idle`) or one still waiting for it,
        // lets the guest run on, and nothing sent stalls the machine and
        // ends its trace at the exit's step.
        let idle_exit = || {
            let mut dev = devices(0);
            dev.step = 6;
            dev.io_out(pv::PORT_IDLE, &0u32.to_le_bytes(), &mut Kept::default())
                .unwrap();
            assert!(dev.idle);
            assert_eq!(dev.stop, None);
            dev
        };

        let mut woken = idle_exit();
        woken.idle = false;
        assert_eq!(woken.stall_if_idle(&mut Kept::default()).unwrap(), None);
        assert_eq!(woken.stop, None);

        let mut asked = idle_exit();
        asked.inspect = true;
        assert_eq!(asked.stall_if_idle(&mut Kept::default()).unwrap(), None);
        assert_eq!(asked.stop, None);

        let mut alone = idle_exit();
        let mut kept = Kept::default();
        assert_eq!(alone.stall_if_idle(&mut kept).unwrap(), Some(Stop::Stalled));
        assert_eq!(alone.stop, Some(Stop::Stalled));
        assert!(!alone.idle);

        // A timer armed wakes the guest at the exit itself.
        let mut timed = devices(0);
        timed.clock.arm(1000);
        timed
            .io_out(pv::PORT_IDLE, &0u32.to_le_bytes(), &mut Kept::default())
            .unwrap();
        assert!(!timed.idle);
    }

    #[test]
    fn a_trace_is_ended_once() {
        // A replay ends its trace where the recording's time limit fell,
        // and a machine that stopped has ended its own: ending a trace
        // again writes no second batch.
        let mut dev = devices_with_pending_switches(&[3]);
        let mut kept = Kept::default();
        dev.finish_switches(&mut kept);
        dev.end_trace(Stop::Stalled, &mut kept).unwrap();
        dev.finish_switches(&mut kept);
        assert_eq!(kept.0.len(), 1);
    }

    #[test]
    fn a_step_with_nothing_buffered_adds_nothing() {
        // An empty buffer with nothing lost: no trace record.
        let mut dev = devices(0);
        buffer(&mut dev, &[], 0);
        let mut kept = Kept::default();
        dev.drain_io(&mut kept).unwrap();
        assert!(kept.0.is_empty());
    }

    #[test]
    fn a_kernel_without_records_is_not_drained() {
        // A guest kernel of the interface before records: whatever its
        // shared page holds past the reseed bytes is not a buffer, and the
        // monitor neither reads it nor writes it.
        let mut dev = devices(0);
        dev.io = None;
        buffer(&mut dev, &guest_write(3, 0, 10), 0);
        let mut kept = Kept::default();
        dev.drain_io(&mut kept).unwrap();
        assert!(kept.0.is_empty());
        assert_ne!(shared_u32(&dev, pv::SHARED_IO_HEAD), 0);
    }

    #[test]
    fn a_request_holds_no_more_arguments_than_the_kernel_passes_on() {
        // The guest kernel passes eight request arguments to init and
        // drops the rest. A request of eight is laid out as each argument
        // and a NUL. One of nine is refused, and says how many fit.
        let args = |n: usize| -> Vec<String> { (0..n).map(|i| format!("arg{i}")).collect() };
        assert_eq!(pv::REQUEST_ARGS_MAX, 8);
        let request = encode_request(&args(pv::REQUEST_ARGS_MAX)).unwrap();
        assert!(request.starts_with(b"arg0\0arg1\0"));
        assert_eq!(request.iter().filter(|b| **b == 0).count(), 8);
        let refused = encode_request(&args(pv::REQUEST_ARGS_MAX + 1))
            .unwrap_err()
            .to_string();
        assert_eq!(
            refused,
            "the inspection request has 9 arguments; the guest kernel passes on 8"
        );

        // The byte limit and an argument with a NUL are refused as before.
        assert!(encode_request(&["a".repeat(pv::REQUEST_MAX)]).is_err());
        assert!(encode_request(&["a\0b".to_string()]).is_err());
    }

    #[test]
    fn the_devices_keep_the_step_the_timer_was_last_armed_at() {
        // Arming the timer marks the step of the exit that armed it;
        // disarming it, by writing 0, does not.
        let mut dev = devices(0);
        dev.step = 7;
        dev.io_out(pv::PORT_TIMER, &1000u32.to_le_bytes(), &mut Ignore)
            .unwrap();
        assert_eq!(dev.timer_armed_at, Some(7));
        dev.step = 9;
        dev.io_out(pv::PORT_TIMER, &0u32.to_le_bytes(), &mut Ignore)
            .unwrap();
        assert_eq!(dev.timer_armed_at, Some(7));
    }

    #[test]
    fn a_repeated_clock_read_gets_the_clock_each_time() {
        // `rep insl` from the clock port asks for two 4-byte reads in one
        // exit: each gets the low 32 bits of the clock. A single read of
        // two bytes gets the low two.
        let now = 0x1122_3344_5566_7788u64;
        let mut dev = devices(now);
        let mut two_reads = [0u8; 8];
        dev.io_in(pv::PORT_CLOCK, &mut two_reads).unwrap();
        assert_eq!(two_reads, [0x88, 0x77, 0x66, 0x55, 0x88, 0x77, 0x66, 0x55]);

        let mut short = [0u8; 2];
        dev.io_in(pv::PORT_CLOCK, &mut short).unwrap();
        assert_eq!(short, [0x88, 0x77]);
    }
}

#[cfg(test)]
mod machine_tests {
    mod fixed;
    use super::*;

    /// A machine without the dirty log registers its RAM without KVM's
    /// logging flag, and one with the log registers it with the flag.
    #[test]
    fn the_dirty_log_sets_the_ram_slots_flag() {
        assert_eq!(DirtyLog::On.slot_flags(), KVM_MEM_LOG_DIRTY_PAGES);
        assert_eq!(DirtyLog::Off.slot_flags(), 0);
    }

    /// The smallest machine, with no kernel, that shows the guest `cpu`.
    fn config(cpu: CpuModel) -> Config {
        Config {
            kernel: PathBuf::new(),
            initrd: Vec::new(),
            image: None,
            layers: Vec::new(),
            mem_bytes: 64 << 20,
            cmdline: String::new(),
            seed: [0; 32],
            epoch: 0,
            quantum: 1,
            schedule: Schedule::default(),
            cpu,
            clock: ClockSource::Exits,
            preemption: Preemption::AtExits,
            extras: Extras::Absent,
        }
    }

    /// A machine created without the dirty log refuses to list dirty
    /// pages instead of answering with none, so a keyframe or checkpoint
    /// asked of one fails loudly. The machine shows the guest the CPU
    /// model a run that asks for none gets on this host: v3, or v3-compat
    /// on a host without ERMS or PREFETCHW. Needs /dev/kvm; without one
    /// the test says so and passes.
    #[test]
    fn a_machine_without_the_dirty_log_refuses_to_list_dirty_pages() {
        let Ok(kvm) = kvm::open() else {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        };
        let config = config(cpu::default_model(&kvm).unwrap());
        let mut off = Machine::create(&config, DirtyLog::Off).unwrap();
        let err = off.dirty_pages().unwrap_err();
        assert!(err.to_string().contains("without a dirty log"), "{err}");

        let mut on = Machine::create(&config, DirtyLog::On).unwrap();
        assert!(on.dirty_pages().unwrap().is_empty());
    }

    /// A machine that has not run takes back the state read from it, and
    /// its vCPU reports no performance counter capabilities, under the
    /// default CPU model and the host's. Under the default model the vCPU
    /// reports no IA32_ARCH_CAPABILITIES either. A keyframe holds every
    /// MSR KVM reads, and a restore sets each one, so an MSR that KVM
    /// starts at a value it then refuses to be given fails every restore:
    /// an Intel host's IA32_PERF_CAPABILITIES on a Linux before 6.13 is
    /// one. Needs /dev/kvm; without one the test says so and passes.
    #[test]
    fn a_new_machine_takes_back_the_state_read_from_it() {
        let Ok(kvm) = kvm::open() else {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        };
        let default = cpu::default_model(&kvm).unwrap();
        for model in [default, CpuModel::Host] {
            let mut m = Machine::create(&config(model), DirtyLog::Off).unwrap();
            let (cpu, irqchips, devices) = m.state().unwrap();
            let msr = |wanted: u32| {
                let found = cpu.msrs.iter().find(|(index, _)| *index == wanted);
                found.map(|(_, value)| *value)
            };

            // The VM has no counters, so the MSR is 0 wherever KVM reads it.
            if let Some(value) = msr(cpu::IA32_PERF_CAPABILITIES) {
                assert_eq!(value, 0, "{model:?}");
            }

            // The default model's CPUID hides IA32_ARCH_CAPABILITIES, so
            // the MSR is 0 there too. The host model's may show the MSR.
            if let (true, Some(value)) = (model == default, msr(cpu::IA32_ARCH_CAPABILITIES)) {
                assert_eq!(value, 0, "{model:?}");
            }

            m.apply_state(&cpu, &irqchips, &devices)
                .unwrap_or_else(|e| panic!("{model:?}: {e:#}"));
        }
    }

    #[test]
    fn fixed_preemption_rejects_instruction_time() {
        // A hardware instruction count cannot identify conditional branch
        // successors. Reject the configuration before opening KVM.
        let mut cfg = config(CpuModel::V3Compat);
        cfg.clock = ClockSource::Branches(CounterEvent::Instructions);
        cfg.preemption = Preemption::FixedV1;
        assert!(preempt::validate(&cfg).is_err());
    }

    #[test]
    fn a_guest_watchpoint_defers_recording_a_preemption() -> Result<()> {
        // A watchpoint at a step's start defers preemption for that step.
        // Host signals must not alter the decision before the next exit.
        let Ok(kvm) = kvm::open() else {
            eprintln!("skipped: /dev/kvm does not open");
            return Ok(());
        };
        let mut cfg = config(cpu::default_model(&kvm)?);
        cfg.clock = ClockSource::Branches(CounterEvent::AmdRetiredConditionalBranches);
        cfg.preemption = Preemption::FixedV1;
        let mut m = Machine::create(&cfg, DirtyLog::Off)?;
        const DR7_LOCAL_WRITE: u64 = 1 | (1 << 16);
        let mut debug = m.vcpu.get_debug_regs()?;
        debug.db[0] = BOOT_STACK;
        debug.dr7 |= DR7_LOCAL_WRITE;
        m.vcpu.set_debug_regs(&debug)?;
        assert!(!m.can_preempt_step()?);
        assert_eq!(m.vcpu.get_debug_regs()?.dr7, debug.dr7);

        // Check again after the next exit, when DR7 is free.
        debug.dr7 &= !DR7_LOCAL_WRITE;
        m.vcpu.set_debug_regs(&debug)?;
        assert!(!m.can_preempt_step()?);
        m.reset_preemption()?;
        assert!(m.can_preempt_step()?);
        Ok(())
    }

    /// The pages of a machine no keyframe restored: none, so a read of
    /// one is a failure of the test.
    struct NoPages;

    impl snapshot::Pages for NoPages {
        fn put_all(&mut self, _pages: &[&[u8]]) -> Result<Vec<[u8; 32]>> {
            bail!("the test stores no pages")
        }
        fn get(&self, _hash: &[u8; 32], _out: &mut [u8]) -> Result<()> {
            bail!("the test reads no pages")
        }
    }

    /// A keyframe's pages kept in memory, each under a hash that is its
    /// place in the order the pages were put, counted from 1 so that no
    /// page's hash is the zero page's.
    #[derive(Default)]
    struct PagesInMemory(Vec<Vec<u8>>);

    /// The bytes of a hash that hold a page's place.
    const PLACE_BYTES: usize = 8;

    impl snapshot::Pages for PagesInMemory {
        fn put_all(&mut self, pages: &[&[u8]]) -> Result<Vec<[u8; 32]>> {
            let mut hashes = Vec::new();
            for page in pages {
                if page.iter().all(|&byte| byte == 0) {
                    hashes.push(snapshot::ZERO_PAGE);
                    continue;
                }
                self.0.push(page.to_vec());
                let mut hash = snapshot::ZERO_PAGE;
                hash[..PLACE_BYTES].copy_from_slice(&(self.0.len() as u64).to_le_bytes());
                hashes.push(hash);
            }
            Ok(hashes)
        }
        fn get(&self, hash: &[u8; 32], out: &mut [u8]) -> Result<()> {
            let mut place = [0u8; PLACE_BYTES];
            place.copy_from_slice(&hash[..PLACE_BYTES]);
            let place = u64::from_le_bytes(place) as usize;
            out.copy_from_slice(&self.0[place - 1]);
            Ok(())
        }
    }

    /// The step at which the idle guest disarms the timer, and the step
    /// of its first idle exit.
    const TIMER_STEP: u64 = 1;
    const IDLE_STEP: u64 = 2;

    /// A machine about to run a guest that goes idle for good: real-mode
    /// code that disarms the timer once, an exit that leaves the guest
    /// runnable, and then writes the idle port in a loop, with no timer
    /// armed and nothing to wake the guest.
    fn idle_guest(config: &Config) -> Machine {
        // Where the guest's code is, a page the real-mode vCPU reaches
        // with a code segment based at 0.
        const CODE_AT: u64 = 0x1000;
        // The reserved flag, the only one set, which KVM wants set.
        const RFLAGS_RESERVED: u64 = 0x2;

        let mut m = Machine::create(config, DirtyLog::On).unwrap();

        // mov dx, PORT_TIMER; out dx, al, which writes the 0 the vCPU
        // starts with in al and so disarms the timer; mov dx, PORT_IDLE;
        // out dx, al; jmp back to the second out.
        let [timer_low, timer_high] = pv::PORT_TIMER.to_le_bytes();
        let [idle_low, idle_high] = pv::PORT_IDLE.to_le_bytes();
        let code = [
            0xba, timer_low, timer_high, 0xee, 0xba, idle_low, idle_high, 0xee, 0xeb, 0xfd,
        ];
        m.dev.ram.write(CODE_AT, &code).unwrap();
        let mut sregs = m.vcpu.get_sregs().unwrap();
        sregs.cs.base = 0;
        sregs.cs.selector = 0;
        m.vcpu.set_sregs(&sregs).unwrap();
        let regs = kvm_bindings::kvm_regs {
            rip: CODE_AT,
            rflags: RFLAGS_RESERVED,
            ..Default::default()
        };
        m.vcpu.set_regs(&regs).unwrap();
        m
    }

    /// The link latency of the cluster tests, in the clock's units.
    const LATENCY: u64 = 1_000_000;

    /// A switch with `count` machines on segment 0.
    fn switch(count: usize) -> cluster::Switch {
        let mut switch = cluster::Switch::new(count, LATENCY, 0, 0).unwrap();
        for i in 0..count {
            switch.connect(0, i);
        }
        switch
    }

    fn members(config: &Config, count: usize) -> cluster::Cluster<Member<Ignore>> {
        let switch = switch(count);
        let nodes = (0..count)
            .map(|_| Member::new(idle_guest(config), Ignore))
            .collect();
        cluster::Cluster::new(nodes, switch)
    }

    /// Two idle guests in a cluster do not stop as stalled: each one
    /// waits at its horizon for a frame from its peer. No frame comes, so
    /// the cluster stalls, with each machine at a horizon at or past the
    /// link latency. Needs /dev/kvm; without one the test says so and
    /// passes.
    #[test]
    fn idle_machines_in_a_cluster_wait_at_their_horizons() {
        let Ok(kvm) = kvm::open() else {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        };
        let config = config(cpu::default_model(&kvm).unwrap());
        let mut cluster = members(&config, 2);
        assert_eq!(cluster.run(Some(100)).unwrap(), cluster::Ending::Stalled);
        for (i, member) in cluster.nodes.iter().enumerate() {
            let now = member.machine.dev.clock.now;
            assert!(now >= LATENCY, "machine {i} at {now}");
            assert!(member.machine.dev.parked, "machine {i}");
        }
    }

    /// A cluster restored from a cluster keyframe runs on as the cluster
    /// that took the keyframe: each machine stops at the same time, after
    /// the same count of turns. The keyframe also keeps the sent flag of
    /// a network device, which [`Machine::set_network`] does not clear.
    /// Needs /dev/kvm; without one the test says so and passes.
    #[test]
    fn a_restored_cluster_runs_on_as_the_recording_did() {
        let Ok(kvm) = kvm::open() else {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        };
        let config = config(cpu::default_model(&kvm).unwrap());
        let nics = |i| vec![net::Nic::qemu(0, i)];
        let mut recorded = members(&config, 2);
        for (i, member) in recorded.nodes.iter_mut().enumerate() {
            member.machine.set_network(nics(i)).unwrap();
        }
        assert_eq!(recorded.run(Some(1)).unwrap(), cluster::Ending::Paused);
        let net = |m: &Machine| m.dev.net.as_ref().unwrap().sent;
        recorded.nodes[1].machine.dev.net.as_mut().unwrap().sent = true;
        let mut pages = PagesInMemory::default();
        let kf = recorded.keyframe(&mut pages, &[None, None]).unwrap();
        let kf: ClusterKeyframe = bincode::deserialize(&bincode::serialize(&kf).unwrap()).unwrap();
        assert_eq!(recorded.run(Some(100)).unwrap(), cluster::Ending::Stalled);

        let nodes = kf
            .machines
            .iter()
            .enumerate()
            .map(|(i, machine_kf)| {
                let mut machine = Machine::restore(
                    &config,
                    std::slice::from_ref(machine_kf),
                    &pages,
                    &[],
                    DirtyLog::On,
                )
                .unwrap();
                machine.set_network(nics(i)).unwrap();
                Member::new(machine, Ignore)
            })
            .collect::<Vec<_>>();
        assert!(!net(&nodes[0].machine));
        assert!(net(&nodes[1].machine));
        let mut restored = cluster::Cluster::resume(nodes, &switch(2), kf.cluster).unwrap();
        assert_eq!(restored.run(Some(100)).unwrap(), cluster::Ending::Stalled);
        assert!(recorded.turns > 1, "{} turns", recorded.turns);
        assert_eq!(restored.turns, recorded.turns);
        for (a, b) in recorded.nodes.iter().zip(&restored.nodes) {
            assert_eq!(a.machine.dev.clock.now, b.machine.dev.clock.now);
            assert_eq!(a.machine.dev.step, b.machine.dev.step);
        }
    }

    /// An observer that keeps the turns of its machine.
    #[derive(Default)]
    struct Turns(Vec<TurnRecord>);

    impl Observer for Turns {
        fn turn(&mut self, step: u64, horizon: Option<u64>, frames: &[cluster::Frame]) {
            self.0.push(TurnRecord {
                step,
                horizon,
                frames: frames.to_vec(),
            });
        }
    }

    /// A machine that replays the turns of a cluster run without its
    /// peers runs as it did in the cluster: it stops at the same step and
    /// time. The frames a turn gives the machine go into its receive
    /// queue, and an unlinked machine sends nothing. Needs /dev/kvm;
    /// without one the test says so and passes.
    #[test]
    fn a_machine_replays_its_turns_without_its_peers() {
        let Ok(kvm) = kvm::open() else {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        };
        let config = config(cpu::default_model(&kvm).unwrap());
        let nics = |i| vec![net::Nic::qemu(0, i)];
        let nodes = (0..2)
            .map(|i| {
                let mut machine = idle_guest(&config);
                machine.set_network(nics(i)).unwrap();
                Member::new(machine, Turns::default())
            })
            .collect();
        let mut recorded = cluster::Cluster::new(nodes, switch(2));
        assert_eq!(recorded.run(Some(100)).unwrap(), cluster::Ending::Stalled);
        let turns = std::mem::take(&mut recorded.nodes[0].observer.0);
        assert!(!turns.is_empty());
        assert!(turns.iter().all(|turn| turn.horizon.is_some()));

        let mut alone = idle_guest(&config);
        alone.set_network(nics(0)).unwrap();
        // Steps must increase: a step two times is refused.
        let twice = vec![turns[0].clone(), turns[0].clone()];
        assert!(alone.set_turns(twice).is_err());
        alone.set_turns(turns.clone()).unwrap();
        alone.run(None, &mut Ignore).unwrap();
        let machine = &recorded.nodes[0].machine;
        assert_eq!(alone.dev.step, machine.dev.step);
        assert_eq!(alone.dev.clock.now, machine.dev.clock.now);
        assert!(alone.dev.net.as_ref().unwrap().tx.is_empty());

        // A replay that stops at each step, and is told to run to the
        // step it is at, also where a turn starts, ends the same.
        let mut stepped = idle_guest(&config);
        stepped.set_network(nics(0)).unwrap();
        stepped.set_turns(turns.clone()).unwrap();
        for step in 0..=machine.dev.step {
            for _ in 0..2 {
                stepped.run(Some(step), &mut Ignore).unwrap();
            }
            assert_eq!(stepped.dev.step, step);
        }
        stepped.run(None, &mut Ignore).unwrap();
        assert_eq!(stepped.dev.step, machine.dev.step);
        assert_eq!(stepped.dev.clock.now, machine.dev.clock.now);

        // A turn's frames wait in the receive queue.
        let frame = cluster::Frame {
            arrival: u64::MAX - 1,
            sender: 1,
            seq: 0,
            vlan: 0,
            data: b"hi".to_vec(),
        };
        let mut alone = idle_guest(&config);
        alone.set_network(nics(0)).unwrap();
        let mut with_frame = turns;
        with_frame[0].frames.push(frame.clone());
        alone.set_turns(with_frame).unwrap();
        alone.run(Some(1), &mut Ignore).unwrap();
        assert_eq!(alone.dev.net.as_ref().unwrap().rx, [frame]);
        assert_eq!(alone.dev.clock.rx_at, Some(u64::MAX - 1));
        alone.end_replay();
        assert_eq!(alone.dev.clock.horizon, None);
    }

    /// An observer that keeps the turns of its machine, and stops once
    /// in its first turn. While the machine is paused there, the observer
    /// takes a checkpoint, runs the machine on out of its turn, and
    /// rewinds it, as a hook at the exit of a run does.
    #[derive(Default)]
    struct PausesOnce {
        turns: Turns,
        paused: bool,
    }

    impl Observer for PausesOnce {
        fn stop(&self) -> bool {
            !self.paused && !self.turns.0.is_empty()
        }
        fn turn(&mut self, step: u64, horizon: Option<u64>, frames: &[cluster::Frame]) {
            self.turns.turn(step, horizon, frames);
        }
        fn paused(&mut self, machine: &mut Machine) -> Result<()> {
            self.paused = true;
            let (kept, _held) = machine.checkpoint_forked()?;
            machine.end_replay();
            let step = machine.dev.step;
            machine.run(Some(step + 3), &mut Ignore)?;
            assert!(machine.dev.step > step);
            machine.rewind(kept, &PagesInMemory::default())
        }
    }

    /// A machine in a cluster that pauses in its turn, and is used and
    /// put back while it is paused, runs on as it does with no pause:
    /// each machine stops at the same step and time, after the same
    /// turns. Needs /dev/kvm; without one the test says so and passes.
    #[test]
    fn a_pause_in_a_turn_does_not_change_the_cluster_run() {
        let Ok(kvm) = kvm::open() else {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        };
        let config = config(cpu::default_model(&kvm).unwrap());
        let nics = |i| vec![net::Nic::qemu(0, i)];
        let machine = |i| {
            let mut machine = idle_guest(&config);
            machine.set_network(nics(i)).unwrap();
            machine
        };
        let nodes = (0..2)
            .map(|i| Member::new(machine(i), Turns::default()))
            .collect();
        let mut plain = cluster::Cluster::new(nodes, switch(2));
        assert_eq!(plain.run(Some(100)).unwrap(), cluster::Ending::Stalled);

        let nodes = (0..2)
            .map(|i| Member::new(machine(i), PausesOnce::default()))
            .collect();
        let mut paused = cluster::Cluster::new(nodes, switch(2));
        assert_eq!(paused.run(Some(100)).unwrap(), cluster::Ending::Stalled);
        assert!(paused.nodes.iter().all(|node| node.observer.paused));
        assert_eq!(paused.turns, plain.turns);
        for (a, b) in plain.nodes.iter().zip(&paused.nodes) {
            assert_eq!(a.machine.dev.step, b.machine.dev.step);
            assert_eq!(a.machine.dev.clock.now, b.machine.dev.clock.now);
            assert_eq!(a.observer.0, b.observer.turns.0);
        }
    }

    /// An idle guest alone in a cluster has no peer to wait for, so it
    /// stops as stalled, as it does out of a cluster. Needs /dev/kvm;
    /// without one the test says so and passes.
    #[test]
    fn an_idle_machine_alone_in_a_cluster_stops() {
        let Ok(kvm) = kvm::open() else {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        };
        let config = config(cpu::default_model(&kvm).unwrap());
        let mut cluster = members(&config, 1);
        assert_eq!(cluster.run(Some(100)).unwrap(), cluster::Ending::Stopped);
    }

    /// A machine paused right after an idle exit with no timer armed and
    /// then rewound to a checkpoint from before the exit runs on from the
    /// checkpoint: the idle exit belongs to a step the rewind undid, so
    /// the machine must not stop as stalled before the guest runs again.
    /// The machine takes a checkpoint after the idle guest's timer step,
    /// runs to the end of the next step, the first idle exit, and is
    /// rewound to the checkpoint. A second run to that step must pause
    /// there again. Needs /dev/kvm; without one the test says so and
    /// passes.
    #[test]
    fn a_rewind_forgets_the_idle_exit_of_a_step_after_the_checkpoint() {
        let Ok(kvm) = kvm::open() else {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        };
        let config = config(cpu::default_model(&kvm).unwrap());
        let mut m = idle_guest(&config);

        assert_eq!(
            m.run(Some(TIMER_STEP), &mut Ignore).unwrap(),
            Outcome::Paused
        );
        let before_idle = m.checkpoint().unwrap();
        let first = m.run(Some(IDLE_STEP), &mut Ignore).unwrap();
        assert_eq!(first, Outcome::Paused);
        assert_eq!(m.step(), IDLE_STEP);

        m.rewind(before_idle, &NoPages).unwrap();
        assert_eq!(m.step(), TIMER_STEP);
        let again = m.run(Some(IDLE_STEP), &mut Ignore).unwrap();
        assert_eq!(again, Outcome::Paused, "at step {}", m.step());
        assert_eq!(m.step(), IDLE_STEP);
    }

    /// A machine paused right after an idle exit with no timer armed and
    /// then put at an earlier keyframe in place runs on from the
    /// keyframe, as a machine newly restored from that keyframe does. The
    /// idle guest runs its timer step and a full keyframe is taken. A
    /// machine restored from the keyframe runs to the first idle exit, is
    /// put back at the keyframe in place, and must pause at the idle
    /// exit's step again instead of stopping as stalled at the
    /// keyframe's. Needs /dev/kvm; without one the test says so and
    /// passes.
    #[test]
    fn a_restore_in_place_forgets_the_idle_exit_of_a_step_after_the_keyframe() {
        let Ok(kvm) = kvm::open() else {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        };
        let config = config(cpu::default_model(&kvm).unwrap());
        let mut recorded = idle_guest(&config);
        let paused = recorded.run(Some(TIMER_STEP), &mut Ignore).unwrap();
        assert_eq!(paused, Outcome::Paused);
        let mut pages = PagesInMemory::default();
        let keyframe = recorded.keyframe(&mut pages, None).unwrap();
        drop(recorded);

        let chain = std::slice::from_ref(&keyframe);
        let mut m = Machine::restore(&config, chain, &pages, &[], DirtyLog::On).unwrap();
        let first = m.run(Some(IDLE_STEP), &mut Ignore).unwrap();
        assert_eq!(first, Outcome::Paused);
        assert_eq!(m.step(), IDLE_STEP);

        m.restore_in_place(&[&keyframe], &pages, &[]).unwrap();
        assert_eq!(m.step(), TIMER_STEP);
        let again = m.run(Some(IDLE_STEP), &mut Ignore).unwrap();
        assert_eq!(again, Outcome::Paused, "at step {}", m.step());
        assert_eq!(m.step(), IDLE_STEP);
    }

    /// A machine restored from a keyframe taken right at an idle exit
    /// stops as stalled at that step, as the recording did, instead of
    /// running the guest into another idle exit first. The idle guest
    /// runs to its first idle exit and a full keyframe is taken there;
    /// the recording then stops as stalled without a step more. A
    /// machine restored from the keyframe must stop the same way at the
    /// same step. Needs /dev/kvm; without one the test says so and
    /// passes.
    #[test]
    fn a_keyframe_at_an_idle_exit_restores_a_machine_that_stalls_there() {
        let Ok(kvm) = kvm::open() else {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        };
        let config = config(cpu::default_model(&kvm).unwrap());

        // The recording: paused at the idle exit, a keyframe there, then
        // stalled at that step.
        let mut recorded = idle_guest(&config);
        let paused = recorded.run(Some(IDLE_STEP), &mut Ignore).unwrap();
        assert_eq!(paused, Outcome::Paused);
        let mut pages = PagesInMemory::default();
        let keyframe = recorded.keyframe(&mut pages, None).unwrap();
        let ended = recorded.run(None, &mut Ignore).unwrap();
        assert_eq!(ended, Outcome::Stopped(Stop::Stalled));
        assert_eq!(recorded.step(), IDLE_STEP);
        drop(recorded);

        // The machine restored from the keyframe ends as the recording did.
        let chain = std::slice::from_ref(&keyframe);
        let mut m = Machine::restore(&config, chain, &pages, &[], DirtyLog::On).unwrap();
        let restored = m.run(None, &mut Ignore).unwrap();
        assert_eq!(restored, Outcome::Stopped(Stop::Stalled));
        assert_eq!(m.step(), IDLE_STEP);
    }

    /// The page the tests below write as the monitor does, far from the
    /// idle guest's code, and the bytes they write there.
    const SCRATCH_PAGE: u32 = 0x40;
    const SCRATCH_AT: u64 = SCRATCH_PAGE as u64 * PAGE_SIZE as u64;
    const KEPT_BYTE: u8 = 0xa5;
    const LATER_BYTE: u8 = 0x5a;

    /// Writes `byte` at the start of the scratch page and names the page
    /// as written since the machine's last checkpoint, as the dirty log
    /// does for a page the guest wrote.
    fn write_scratch(m: &mut Machine, byte: u8) {
        m.dev.ram.write(SCRATCH_AT, &[byte]).unwrap();
        m.checkpoints.since.insert(SCRATCH_PAGE);
    }

    /// The byte at the start of the scratch page.
    fn scratch(m: &Machine) -> u8 {
        let mut byte = [0];
        m.read_physical(SCRATCH_AT, &mut byte).unwrap();
        byte[0]
    }

    /// A rewind's own writes into memory are not the guest's, so the
    /// dirty log does not name them: the log is empty once a rewind has
    /// written a page back, and no page counts as written since the
    /// checkpoint. A rewind reads the log once, before it writes pages
    /// back, and relies on this to leave the log clear for the run that
    /// follows. The idle guest runs its timer step, the scratch page is
    /// written and a checkpoint taken, and the page is written again. A
    /// rewind to the checkpoint must put the checkpoint's byte back and
    /// leave the dirty log with no page to name. Needs /dev/kvm; without
    /// one the test says so and passes.
    #[test]
    fn a_rewind_leaves_the_dirty_log_empty() {
        let Ok(kvm) = kvm::open() else {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        };
        let config = config(cpu::default_model(&kvm).unwrap());
        let mut m = idle_guest(&config);
        let paused = m.run(Some(TIMER_STEP), &mut Ignore).unwrap();
        assert_eq!(paused, Outcome::Paused);
        write_scratch(&mut m, KEPT_BYTE);
        let kept = m.checkpoint().unwrap();
        write_scratch(&mut m, LATER_BYTE);

        m.rewind(kept, &NoPages).unwrap();
        assert_eq!(scratch(&m), KEPT_BYTE);
        assert!(m.checkpoints.since.is_empty());
        assert_eq!(m.dirty_pages().unwrap(), Vec::<usize>::new());
        assert!(m.checkpoints.since.is_empty());
    }

    /// A restore in place writes pages as a rewind does, and leaves the
    /// dirty log as empty: the log is read once, before the pages are
    /// written. The idle guest runs its timer step with the scratch page
    /// written, and a full keyframe is taken. A machine restored from the
    /// keyframe has the page written again and is put back at the
    /// keyframe in place, which must put the keyframe's byte back and
    /// leave the dirty log with no page to name. Needs /dev/kvm; without
    /// one the test says so and passes.
    #[test]
    fn a_restore_in_place_leaves_the_dirty_log_empty() {
        let Ok(kvm) = kvm::open() else {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        };
        let config = config(cpu::default_model(&kvm).unwrap());
        let mut recorded = idle_guest(&config);
        let paused = recorded.run(Some(TIMER_STEP), &mut Ignore).unwrap();
        assert_eq!(paused, Outcome::Paused);
        write_scratch(&mut recorded, KEPT_BYTE);
        let mut pages = PagesInMemory::default();
        let keyframe = recorded.keyframe(&mut pages, None).unwrap();
        drop(recorded);

        let chain = std::slice::from_ref(&keyframe);
        let mut m = Machine::restore(&config, chain, &pages, &[], DirtyLog::On).unwrap();
        write_scratch(&mut m, LATER_BYTE);

        m.restore_in_place(&[&keyframe], &pages, &[]).unwrap();
        assert_eq!(scratch(&m), KEPT_BYTE);
        assert_eq!(m.dirty_pages().unwrap(), Vec::<usize>::new());
        assert!(m.checkpoints.since.is_empty());
    }

    /// A rewind puts a page back as zero when the machine's origin had
    /// the page as zero, without asking the origin for the page's
    /// contents. The machine here has no kernel to boot, so a rewind that
    /// made boot's writes again to read the page would fail. The idle
    /// guest runs its timer step and a checkpoint is taken, and the
    /// scratch page, which nothing wrote before, is written. A rewind to
    /// the checkpoint must succeed and leave the page zero. Needs
    /// /dev/kvm; without one the test says so and passes.
    #[test]
    fn a_rewind_zeroes_a_page_boot_did_not_write() {
        let Ok(kvm) = kvm::open() else {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        };
        let config = config(cpu::default_model(&kvm).unwrap());
        let mut m = idle_guest(&config);
        let paused = m.run(Some(TIMER_STEP), &mut Ignore).unwrap();
        assert_eq!(paused, Outcome::Paused);
        let kept = m.checkpoint().unwrap();
        write_scratch(&mut m, LATER_BYTE);

        m.rewind(kept, &NoPages).unwrap();
        assert_eq!(scratch(&m), 0);
    }

    /// A forked checkpoint keeps its pages in a child, copies none of
    /// them, and a rewind puts back each page from the right place: the
    /// child for a page written before the checkpoint, below the MMIO
    /// hole and above it, and a copying checkpoint taken after for the
    /// pages written between the two, as the copy of a build's outputs
    /// nests one. The guest has RAM above the hole. A low and a high
    /// page are written and a forked checkpoint is taken, which must say
    /// that a child holds its pages. The low page is written again and a
    /// copying checkpoint is taken. All of a third page, which nothing
    /// wrote before, and the low and the high page are then written. A
    /// rewind to the copying checkpoint must put back the low page as
    /// that checkpoint copied it, the high page from the child, and
    /// zero the third; a rewind to the forked checkpoint must then put
    /// back the low page from the child. Needs /dev/kvm, and a host that
    /// lets a process read its child; without either the test says so
    /// and passes.
    #[test]
    fn a_forked_checkpoint_keeps_its_pages_in_a_child() {
        /// RAM above the MMIO hole, past the 3 GiB below it.
        const HIGH_RAM: u64 = 64 << 20;
        const HIGH_PAGE: u32 = (HIGH_RAM_START / PAGE_SIZE as u64) as u32 + SCRATCH_PAGE;
        const HIGH_AT: u64 = HIGH_PAGE as u64 * PAGE_SIZE as u64;
        const NEW_PAGE: u32 = SCRATCH_PAGE + 1;
        const NEW_AT: u64 = NEW_PAGE as u64 * PAGE_SIZE as u64;
        const BETWEEN_BYTE: u8 = 0x3c;

        let Ok(kvm) = kvm::open() else {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        };
        if !checkpoint::reads_a_child() {
            eprintln!("skipped: this host lets no process read its child's memory");
            return;
        }
        let config = Config {
            mem_bytes: RAM_MAX + HIGH_RAM,
            ..config(cpu::default_model(&kvm).unwrap())
        };
        let mut m = idle_guest(&config);
        let paused = m.run(Some(TIMER_STEP), &mut Ignore).unwrap();
        assert_eq!(paused, Outcome::Paused);

        // Writes `byte` at `at`, in page `page`, as the guest would.
        let write = |m: &mut Machine, page: u32, at: u64, byte: u8| {
            m.dev.ram.write(at, &[byte]).unwrap();
            m.checkpoints.since.insert(page);
        };
        let read = |m: &Machine, at: u64| {
            let mut byte = [0];
            m.read_physical(at, &mut byte).unwrap();
            byte[0]
        };

        // The forked checkpoint, whose pages a child holds.
        write(&mut m, SCRATCH_PAGE, SCRATCH_AT, KEPT_BYTE);
        write(&mut m, HIGH_PAGE, HIGH_AT, KEPT_BYTE);
        let (forked, held) = m.checkpoint_forked().unwrap();
        assert!(matches!(held, checkpoint::Held::InChild), "{held:?}");

        // The copying checkpoint inside it, and the writes after both.
        write(&mut m, SCRATCH_PAGE, SCRATCH_AT, BETWEEN_BYTE);
        let copied = m.checkpoint().unwrap();
        write(&mut m, SCRATCH_PAGE, SCRATCH_AT, LATER_BYTE);
        write(&mut m, HIGH_PAGE, HIGH_AT, LATER_BYTE);
        write(&mut m, NEW_PAGE, NEW_AT, LATER_BYTE);

        m.rewind(copied, &NoPages).unwrap();
        assert_eq!(read(&m, SCRATCH_AT), BETWEEN_BYTE);
        assert_eq!(read(&m, HIGH_AT), KEPT_BYTE);
        assert_eq!(read(&m, NEW_AT), 0);

        m.rewind(forked, &NoPages).unwrap();
        assert_eq!(read(&m, SCRATCH_AT), KEPT_BYTE);
        assert_eq!(read(&m, HIGH_AT), KEPT_BYTE);
        assert_eq!(read(&m, NEW_AT), 0);
    }

    /// A forked checkpoint keeps a page under a debugger's int3 as the
    /// guest wrote the page, as a copying checkpoint does. The child that
    /// holds the checkpoint's pages has the int3 in its memory, so a
    /// rewind that read the page from the child would leave an int3 that
    /// no debugger knows of. The idle guest runs its timer step, the
    /// scratch page is written, an int3 is written over its first byte,
    /// and a forked checkpoint is taken. The page is written again past
    /// the int3. A rewind to the checkpoint must take the int3 out and
    /// leave the first byte as it was written before the int3. Needs
    /// /dev/kvm; without one the test says so and passes.
    #[test]
    fn a_forked_checkpoint_keeps_the_byte_under_an_int3() {
        let Ok(kvm) = kvm::open() else {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        };
        let config = config(cpu::default_model(&kvm).unwrap());
        let mut m = idle_guest(&config);
        let paused = m.run(Some(TIMER_STEP), &mut Ignore).unwrap();
        assert_eq!(paused, Outcome::Paused);
        write_scratch(&mut m, KEPT_BYTE);
        m.insert_int3(SCRATCH_AT).unwrap();
        let (kept, _held) = m.checkpoint_forked().unwrap();
        m.dev.ram.write(SCRATCH_AT + 1, &[LATER_BYTE]).unwrap();
        m.checkpoints.since.insert(SCRATCH_PAGE);

        m.rewind(kept, &NoPages).unwrap();
        assert!(m.int3s.replaced.is_empty());
        let mut raw = [0u8; 2];
        m.dev.ram.read(SCRATCH_AT, &mut raw).unwrap();
        assert_eq!(raw, [KEPT_BYTE, 0]);
    }

    /// A rewind of a machine restored from a keyframe tells the pages the
    /// keyframe holds from the pages it had as zero: the first get the
    /// keyframe's contents back and the second are zeroed. The idle guest
    /// runs its timer step with the scratch page written, and a full
    /// keyframe is taken. A machine restored from the keyframe takes a
    /// checkpoint, and then has the scratch page and the page after it,
    /// which the keyframe had as zero, both written. A rewind to the
    /// checkpoint must put the keyframe's byte back in the scratch page
    /// and leave the page after it zero. Needs /dev/kvm; without one the
    /// test says so and passes.
    #[test]
    fn a_rewind_tells_a_keyframes_pages_from_its_zero_pages() {
        let Ok(kvm) = kvm::open() else {
            eprintln!("skipped: /dev/kvm does not open");
            return;
        };
        let config = config(cpu::default_model(&kvm).unwrap());
        let mut recorded = idle_guest(&config);
        let paused = recorded.run(Some(TIMER_STEP), &mut Ignore).unwrap();
        assert_eq!(paused, Outcome::Paused);
        write_scratch(&mut recorded, KEPT_BYTE);
        let mut pages = PagesInMemory::default();
        let keyframe = recorded.keyframe(&mut pages, None).unwrap();
        drop(recorded);

        let chain = std::slice::from_ref(&keyframe);
        let mut m = Machine::restore(&config, chain, &pages, &[], DirtyLog::On).unwrap();
        let kept = m.checkpoint().unwrap();
        write_scratch(&mut m, LATER_BYTE);
        let zero_page = SCRATCH_PAGE + 1;
        let zero_at = SCRATCH_AT + PAGE_SIZE as u64;
        m.dev.ram.write(zero_at, &[LATER_BYTE]).unwrap();
        m.checkpoints.since.insert(zero_page);

        m.rewind(kept, &pages).unwrap();
        assert_eq!(scratch(&m), KEPT_BYTE);
        let mut byte = [LATER_BYTE];
        m.read_physical(zero_at, &mut byte).unwrap();
        assert_eq!(byte, [0]);
    }
}
