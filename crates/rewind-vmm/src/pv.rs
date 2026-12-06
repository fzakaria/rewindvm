//! The Rewind paravirtual device: the guest side is
//! arch/x86/kernel/cpu/rewind.c in guest/linux/rewind-guest.patch, and the
//! two must agree on every constant here.

/// outl: guest physical address of a record.
pub const PORT_EMIT: u16 = 0x5e0;
/// inl: write the virtual clock into the shared page.
pub const PORT_CLOCK: u16 = 0x5e4;
/// outl: the guest wrote frames into its send buffer
/// ([`SHARED_NET_TX`]).
pub const PORT_NET: u16 = 0x5e8;
/// outl: arm the timer this many nanoseconds from now; 0 disarms it.
pub const PORT_TIMER: u16 = 0x5ec;
/// outl: nothing in the guest is runnable.
pub const PORT_IDLE: u16 = 0x5f0;
/// outl: stop the machine, with a [`GuestExit`] value.
pub const PORT_EXIT: u16 = 0x5f4;
/// outl: guest physical address of the shared page.
pub const PORT_SETUP: u16 = 0x5f8;

/// The first serial port. Only the early console uses it, and only when
/// the command line asks for `earlyprintk`.
pub const PORT_COM1: u16 = 0x3f8;
pub const PORT_COM1_LSR: u16 = 0x3fd;
/// Line status: transmitter empty and holding register empty, so the early
/// console never waits.
pub const LSR_IDLE: u8 = 0x60;

/// Offsets of the shared page's fields.
pub const SHARED_NOW: u64 = 0;
pub const SHARED_EPOCH: u64 = 8;

/// The largest record the guest writes, header included, and its header:
/// len, kind, flags, pid, tid, aux.
pub use rewind_trace::{HEADER_LEN as RECORD_HEADER, RECORD_MAX};

/// Values the guest writes to [`PORT_EXIT`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestExit {
    PowerOff,
    Restart,
    Halt,
}

impl GuestExit {
    pub fn from_port(value: u32) -> GuestExit {
        match value {
            0 => GuestExit::PowerOff,
            1 => GuestExit::Restart,
            _ => GuestExit::Halt,
        }
    }
}

/// The virtual clock, its one timer, and the earliest frame arrival.
///
/// Time moves in two ways only. Every exit advances it by a fixed quantum,
/// so a guest that keeps exiting (reading the clock in a loop, writing
/// output) sees time pass. An idle exit jumps it to the next event, the
/// way a halted CPU wakes at its next interrupt. Neither depends on how
/// long the host took, so the guest sees the same times on every run.
///
/// In a cluster of machines, a machine may not run past its horizon: the
/// earliest time at which a peer can still send it a frame. An idle jump
/// stops there.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Clock {
    /// Nanoseconds since boot.
    pub now: u64,
    /// When the armed timer fires, if one is armed.
    pub deadline: Option<u64>,
    /// How far one exit moves time.
    pub quantum: u64,
    /// When the earliest frame in the receive queue arrives, if one is
    /// queued.
    pub rx_at: Option<u64>,
    /// The time the machine may not run past, if it is in a cluster.
    pub horizon: Option<u64>,
}

/// What an idle jump did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Idle {
    /// Time is at the timer or at a frame arrival: the guest wakes.
    Woken,
    /// Time is at the horizon, before the next event: the machine waits
    /// for its peers, and a frame from them can still wake it.
    Parked,
    /// Nothing is armed, nothing is queued and no peer limits the jump:
    /// the guest will never wake.
    Never,
}

impl Clock {
    pub fn new(quantum: u64) -> Clock {
        Clock {
            now: 0,
            deadline: None,
            quantum,
            rx_at: None,
            horizon: None,
        }
    }

    pub fn tick(&mut self) {
        self.now += self.quantum;
    }

    pub fn arm(&mut self, delta: u64) {
        self.deadline = if delta == 0 {
            None
        } else {
            Some(self.now + delta)
        };
    }

    /// The time of the earliest wake event: the timer or a frame arrival.
    pub fn wake_at(&self) -> Option<u64> {
        min_some(self.deadline, self.rx_at)
    }

    /// The time the machine must stop at next to look again: the earliest
    /// of the wake events and the horizon.
    pub fn next_event(&self) -> Option<u64> {
        min_some(self.wake_at(), self.horizon)
    }

    /// Jumps to the next wake event, but not past the horizon.
    pub fn idle(&mut self) -> Idle {
        if let Some(at) = self.wake_at()
            && self.horizon.is_none_or(|h| at <= h)
        {
            self.now = self.now.max(at);
            return Idle::Woken;
        }
        match self.horizon {
            Some(horizon) => {
                self.now = self.now.max(horizon);
                Idle::Parked
            }
            None => Idle::Never,
        }
    }

    pub fn due(&self) -> bool {
        self.deadline.is_some_and(|d| self.now >= d)
    }

    /// True when the earliest queued frame has arrived.
    pub fn rx_due(&self) -> bool {
        self.rx_at.is_some_and(|at| self.now >= at)
    }

    /// True when the machine is at or past its horizon.
    pub fn at_horizon(&self) -> bool {
        self.horizon.is_some_and(|h| self.now >= h)
    }
}

fn min_some(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Offset of the interrupt reasons in the shared page, and the reasons.
pub const SHARED_PENDING: u64 = 16;
pub const PENDING_TIMER: u32 = 1 << 0;
pub const PENDING_PREEMPT: u32 = 1 << 1;
pub const PENDING_INSPECT: u32 = 1 << 2;

/// Offsets of an inspection request in the shared page: its length, then
/// its arguments, each ending in NUL. The kernel reads at most
/// REQUEST_MAX bytes, and passes at most REQUEST_ARGS_MAX arguments on
/// to init, its REWIND_INSPECT_ARGS, dropping any after them.
pub const SHARED_REQUEST_LEN: u64 = 20;
pub const SHARED_REQUEST: u64 = 24;
pub const REQUEST_MAX: usize = 2048;
pub const REQUEST_ARGS_MAX: usize = 8;

/// Input for /dev/rewind-console, after the request: its length, which the
/// kernel sets back to 0 once it has taken the bytes, then the bytes.
pub const PENDING_INPUT: u32 = 1 << 3;
pub const SHARED_INPUT_LEN: u64 = SHARED_REQUEST + REQUEST_MAX as u64;
pub const SHARED_INPUT: u64 = SHARED_INPUT_LEN + 4;
pub const INPUT_MAX: usize = 1024;

/// How many typed bytes the kernel's console keeps until a reader takes
/// them (rewind_input in the guest patch). The kernel takes each chunk the
/// monitor leaves whether or not they fit, so typing beyond this before a
/// read is lost.
pub const CONSOLE_HOLDS: usize = 4096;

/// Where a seed perturbs a run is part of the run's spec, so it lives with
/// the spec, where the app reads it too.
pub use rewind_trace::schedule::{
    STALL_DOUBLINGS, STALL_MIN_NS, Schedule, Segment, TIMER_SLACK_NS,
};

/// A stall's length in the shared page, after the console input, with its
/// interrupt reason.
pub const PENDING_STALL: u32 = 1 << 4;
pub const SHARED_STALL_NS: u64 = SHARED_INPUT + INPUT_MAX as u64;

// The stall's length is a u32 in the shared page, which holds 4.29 s; the
// longest `--stall-max` allows has to fit.
const _: () = assert!(rewind_trace::schedule::STALL_MAX_CAP_NS <= u32::MAX as u64);

/// The kernel's task layout in the shared page, after the stall's length
/// and aligned to 8 bytes, as [`TaskLayout`]'s fields in order, each a u64.
pub const SHARED_TASKS: u64 = (SHARED_STALL_NS + 4).next_multiple_of(8);

/// The version of the interface between the monitor and the guest kernel:
/// the ports, the records and the shared page. The kernel writes it into
/// the shared page, after the task layout, before it sends setup; a kernel
/// from before rewind 1.0 wrote none, and the field reads 0. Version 6
/// changed what a kernel records at an event, not the form: a kernel of
/// any other version is refused, and its runs are recorded again. Version
/// 7 added to the switch record why the task that left the CPU left it,
/// and the wake records in the read and write records' buffer.
///
/// The network buffers and [`PORT_NET`] do not change the version yet: no
/// guest kernel has them, and the monitor uses them only for a machine
/// with NICs.
pub const INTERFACE_VERSION: u32 = 7;
pub const SHARED_INTERFACE: u64 = SHARED_TASKS + 8 * TASK_LAYOUT_FIELDS as u64;

/// Where a task off the CPU saved its user FS and GS bases, as offsets in
/// struct task_struct ([`TaskLayout::fsbase`] and [`TaskLayout::gsbase`]),
/// after the interface version and aligned to 8 bytes, so the version
/// stays where every monitor reads it.
pub const SHARED_TASK_BASES: u64 = (SHARED_INTERFACE + 4).next_multiple_of(8);

/// The bytes the guest's RNG takes in at a reseed, after the task bases,
/// with their interrupt reason.
pub const PENDING_RESEED: u32 = 1 << 5;
pub const SHARED_RESEED: u64 = SHARED_TASK_BASES + 8 * TASK_BASES_FIELDS as u64;
pub use rewind_trace::schedule::RESEED_BYTES;

/// Read and write records (see rewind_trace::io_records): after the
/// reseed bytes, the physical address of the guest's record buffer, its
/// size, how far it is filled, and how many records it had no room for.
/// The monitor takes the records at every step and sets the fill and the
/// count back to 0.
pub const SHARED_IO_BUF: u64 = SHARED_RESEED + RESEED_BYTES as u64;
pub const SHARED_IO_SIZE: u64 = SHARED_IO_BUF + 8;
pub const SHARED_IO_HEAD: u64 = SHARED_IO_SIZE + 4;
pub const SHARED_IO_LOST: u64 = SHARED_IO_HEAD + 4;
/// The most the monitor reads from the buffer at one step: the guest
/// kernel's buffer size.
pub const IO_BUF_MAX: usize = 1 << 20;

/// The network buffers, after the read and write records' fields and
/// aligned to 8 bytes: the
/// physical address of the guest's send buffer, its size and how far it
/// is filled, then the same for its receive buffer. Each frame in a
/// buffer is a [`NET_HEADER`]: its length as a u32, its NIC as a u16 and
/// 2 bytes of padding, then the frame, padded to 4 bytes. The monitor
/// takes the sent frames at a write to [`PORT_NET`] and sets the fill
/// back to 0. It writes received frames only into an empty receive
/// buffer, and raises [`PENDING_NET`]; the guest sets the fill back to 0
/// when it has taken them.
pub const PENDING_NET: u32 = 1 << 6;
pub const SHARED_NET_TX: u64 = (SHARED_IO_LOST + 4).next_multiple_of(8);
pub const SHARED_NET_TX_SIZE: u64 = SHARED_NET_TX + 8;
pub const SHARED_NET_TX_HEAD: u64 = SHARED_NET_TX_SIZE + 4;
pub const SHARED_NET_RX: u64 = SHARED_NET_TX_HEAD + 4;
pub const SHARED_NET_RX_SIZE: u64 = SHARED_NET_RX + 8;
pub const SHARED_NET_RX_HEAD: u64 = SHARED_NET_RX_SIZE + 4;
/// The count of the guest's NICs, then the MAC address of each, in 8
/// bytes with 2 of padding. The monitor writes them at setup; NIC `i` in
/// a frame's header is entry `i`.
pub const SHARED_NET_NICS: u64 = SHARED_NET_RX_HEAD + 4;
pub const SHARED_NET_MACS: u64 = SHARED_NET_NICS + 4;
/// The most NICs a guest can have.
pub const NET_NICS_MAX: usize = 8;
pub const NET_HEADER: usize = 8;
/// The longest frame: an Ethernet frame of 1500 bytes of payload, without
/// its check sequence.
pub const NET_FRAME_MAX: usize = 1514;
/// The most the monitor reads from or writes to a network buffer.
pub const NET_BUF_MAX: usize = 1 << 16;

/// Whether a guest kernel that names interface `version` is one this
/// monitor runs: its own, and no other.
pub fn check_interface(version: u32) -> anyhow::Result<()> {
    match version {
        INTERFACE_VERSION => Ok(()),
        0 => anyhow::bail!(
            "the run's guest kernel names no interface: it is from before rewind 1.0, \
             which this build does not run; record the run again"
        ),
        other => anyhow::bail!(
            "the run's guest kernel speaks interface {other}, and this build of rewind \
             speaks interface {INTERFACE_VERSION}; record the run again"
        ),
    }
}

/// Where `rewind gdb` finds a process's threads: what the kernel writes
/// into the shared page at setup. Addresses are kernel virtual ones;
/// offsets are within the struct each field names. All zero from a kernel
/// that predates it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskLayout {
    /// init_task, whose `tasks` list holds every process.
    pub init_task: u64,
    /// The variable holding the running task's address.
    pub current_task: u64,
    /// The direct map's base: mm->pgd less this is the page table's
    /// physical address.
    pub page_offset: u64,
    /// In struct task_struct.
    pub tasks: u64,
    pub thread_node: u64,
    pub signal: u64,
    pub pid: u64,
    pub tgid: u64,
    pub stack: u64,
    pub mm: u64,
    pub comm: u64,
    /// In struct signal_struct: the list of the process's threads, linked
    /// through each task's `thread_node`.
    pub thread_head: u64,
    /// In struct mm_struct.
    pub pgd: u64,
    /// From a task's stack to its struct pt_regs.
    pub pt_regs: u64,
    /// In struct task_struct: where a task off the CPU saved its user FS
    /// and GS bases, which thread-local variables are found through.
    pub fsbase: u64,
    pub gsbase: u64,
}

/// How many u64 fields of [`TaskLayout`] are at [`SHARED_TASKS`], and how
/// many at [`SHARED_TASK_BASES`].
pub const TASK_LAYOUT_FIELDS: usize = 14;
pub const TASK_BASES_FIELDS: usize = 2;

impl TaskLayout {
    /// The layout from its fields in the shared page's order, `f` at
    /// [`SHARED_TASKS`] and `bases` at [`SHARED_TASK_BASES`], or None when
    /// the kernel wrote none.
    pub fn from_fields(
        f: [u64; TASK_LAYOUT_FIELDS],
        bases: [u64; TASK_BASES_FIELDS],
    ) -> Option<TaskLayout> {
        if f[0] == 0 {
            return None;
        }
        Some(TaskLayout {
            init_task: f[0],
            current_task: f[1],
            page_offset: f[2],
            tasks: f[3],
            thread_node: f[4],
            signal: f[5],
            pid: f[6],
            tgid: f[7],
            stack: f[8],
            mm: f[9],
            comm: f[10],
            thread_head: f[11],
            pgd: f[12],
            pt_regs: f[13],
            fsbase: bases[0],
            gsbase: bases[1],
        })
    }
}

/// struct pt_regs as u64s, in the order of ptrace's user_regs_struct, and
/// where each register is among them.
pub mod pt_regs {
    pub const WORDS: usize = 21;
    pub const R15: usize = 0;
    pub const R14: usize = 1;
    pub const R13: usize = 2;
    pub const R12: usize = 3;
    pub const RBP: usize = 4;
    pub const RBX: usize = 5;
    pub const R11: usize = 6;
    pub const R10: usize = 7;
    pub const R9: usize = 8;
    pub const R8: usize = 9;
    pub const RAX: usize = 10;
    pub const RCX: usize = 11;
    pub const RDX: usize = 12;
    pub const RSI: usize = 13;
    pub const RDI: usize = 14;
    pub const ORIG_RAX: usize = 15;
    pub const RIP: usize = 16;
    pub const CS: usize = 17;
    pub const RFLAGS: usize = 18;
    pub const RSP: usize = 19;
    pub const SS: usize = 20;
}

#[cfg(test)]
mod interface_tests {
    // The interface number: where the kernel writes it in struct
    // rewind_shared, and which numbers the monitor runs.
    use super::*;

    /// The number follows the task layout in struct rewind_shared: the
    /// clock, epoch, pending and request_len, the request, input_len, the
    /// input, stall_ns, padding to 8 bytes, then the layout's u64s.
    #[test]
    fn the_interface_follows_the_task_layout() {
        let tasks = 8 + 8 + 4 + 4 + REQUEST_MAX as u64 + 4 + INPUT_MAX as u64 + 4;
        assert_eq!(SHARED_TASKS, tasks.next_multiple_of(8));
        assert_eq!(
            SHARED_INTERFACE,
            SHARED_TASKS + 8 * TASK_LAYOUT_FIELDS as u64
        );
    }

    /// The reseed bytes follow the two task bases, after the interface
    /// number and its padding, as struct rewind_shared lays them out.
    #[test]
    fn the_reseed_bytes_follow_the_task_bases() {
        assert_eq!(SHARED_TASK_BASES, SHARED_INTERFACE + 8);
        assert_eq!(SHARED_RESEED, SHARED_TASK_BASES + 16);
        assert_eq!(RESEED_BYTES, 32);
    }

    /// The monitor runs only a kernel that names its own interface. A
    /// kernel from before rewind 1.0 names none, which reads as 0, and
    /// one of the interface before is told to record again.
    #[test]
    fn the_monitor_runs_only_its_own_interface() {
        assert_eq!(INTERFACE_VERSION, 7);
        check_interface(INTERFACE_VERSION).unwrap();
        let none = format!("{:#}", check_interface(0).unwrap_err());
        assert!(none.contains("before rewind 1.0"), "{none}");
        let before = format!("{:#}", check_interface(INTERFACE_VERSION - 1).unwrap_err());
        assert!(before.contains("record the run again"), "{before}");
        let other = format!("{:#}", check_interface(INTERFACE_VERSION + 1).unwrap_err());
        assert!(
            other.contains(&format!("interface {}", INTERFACE_VERSION + 1)),
            "{other}"
        );
    }

    /// The read and write records' fields follow the reseed bytes, as
    /// struct rewind_shared lays them out: the buffer's address, its size,
    /// how far it is filled and how many records it lost.
    #[test]
    fn the_record_buffer_follows_the_reseed_bytes() {
        assert_eq!(SHARED_IO_BUF, SHARED_RESEED + 32);
        assert_eq!(SHARED_IO_SIZE, SHARED_IO_BUF + 8);
        assert_eq!(SHARED_IO_HEAD, SHARED_IO_SIZE + 4);
        assert_eq!(SHARED_IO_LOST, SHARED_IO_HEAD + 4);
    }

    /// The network buffers' fields follow the records' fields, as struct
    /// rewind_shared lays them out, and each address is at 8 bytes.
    #[test]
    fn the_network_buffers_follow_the_record_buffer() {
        assert_eq!(SHARED_NET_TX, SHARED_IO_LOST + 8);
        assert_eq!(SHARED_NET_TX % 8, 0);
        assert_eq!(SHARED_NET_RX, SHARED_NET_TX + 16);
        assert_eq!(SHARED_NET_RX_HEAD, SHARED_NET_RX + 12);
        assert_eq!(SHARED_NET_NICS, SHARED_NET_RX_HEAD + 4);
        assert_eq!(SHARED_NET_MACS, SHARED_NET_NICS + 4);
        const { assert!(NET_HEADER + NET_FRAME_MAX <= NET_BUF_MAX) };
        const { assert!(SHARED_NET_MACS + 8 * NET_NICS_MAX as u64 <= 4096) };
    }
}

#[cfg(test)]
mod tests {
    // Clock: the two ways time moves, and when the timer is due.
    use super::*;

    #[test]
    fn ticks_and_fires_at_deadline() {
        let mut clock = Clock::new(1000);
        clock.arm(2500);
        clock.tick();
        clock.tick();
        assert!(!clock.due());
        clock.tick();
        assert!(clock.due());
    }

    #[test]
    fn idle_jumps_to_deadline() {
        let mut clock = Clock::new(1000);
        clock.arm(1_000_000);
        assert_eq!(clock.idle(), Idle::Woken);
        assert_eq!(clock.now, 1_000_000);
        assert!(clock.due());
    }

    #[test]
    fn idle_without_a_timer_never_wakes() {
        let mut clock = Clock::new(1000);
        assert_eq!(clock.idle(), Idle::Never);
        clock.arm(10);
        clock.arm(0);
        assert_eq!(clock.idle(), Idle::Never);
        assert_eq!(clock.now, 0);
    }

    #[test]
    fn idle_wakes_at_the_earlier_of_timer_and_arrival() {
        let mut clock = Clock::new(1000);
        clock.arm(5000);
        clock.rx_at = Some(3000);
        assert_eq!(clock.next_event(), Some(3000));
        assert_eq!(clock.idle(), Idle::Woken);
        assert_eq!(clock.now, 3000);
        assert!(clock.rx_due());
        assert!(!clock.due());

        let mut clock = Clock::new(1000);
        clock.rx_at = Some(7000);
        assert_eq!(clock.idle(), Idle::Woken);
        assert_eq!(clock.now, 7000);
        assert!(clock.rx_due());
    }

    #[test]
    fn idle_parks_at_the_horizon() {
        // An event past the horizon: the jump stops at the horizon, and
        // the event is not due yet.
        let mut clock = Clock::new(1000);
        clock.arm(9000);
        clock.horizon = Some(4000);
        assert_eq!(clock.next_event(), Some(4000));
        assert_eq!(clock.idle(), Idle::Parked);
        assert_eq!(clock.now, 4000);
        assert!(clock.at_horizon());
        assert!(!clock.due());

        // No event at all: a peer can still send a frame, so the machine
        // parks, it does not stall.
        let mut clock = Clock::new(1000);
        clock.horizon = Some(4000);
        assert_eq!(clock.idle(), Idle::Parked);
        assert_eq!(clock.now, 4000);

        // An event at the horizon itself wakes the guest.
        let mut clock = Clock::new(1000);
        clock.rx_at = Some(4000);
        clock.horizon = Some(4000);
        assert_eq!(clock.idle(), Idle::Woken);
        assert!(clock.rx_due());
    }

    #[test]
    fn idle_never_moves_time_back() {
        let mut clock = Clock::new(1000);
        clock.now = 6000;
        clock.rx_at = Some(2000);
        assert_eq!(clock.idle(), Idle::Woken);
        assert_eq!(clock.now, 6000);
        clock.rx_at = None;
        clock.horizon = Some(5000);
        assert_eq!(clock.idle(), Idle::Parked);
        assert_eq!(clock.now, 6000);
    }
}
