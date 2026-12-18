//! FixedV1. Perf chooses where to start walking. Only the breakpoint
//! immediately after the target branch can deliver the timer.
use crate::debug::{self, DebugStop, Stepping, Trap};
use crate::{ClockSource, Config, CounterEvent, Machine, PS_PER_BRANCH, Preemption, USER_DPL};
use anyhow::{Context, Result, bail};
use iced_x86::{
    Decoder, DecoderError, DecoderOptions, FlowControl, Instruction, Mnemonic, OpKind, Register,
};
use object::{Object, ObjectSymbol};
use std::collections::BTreeMap;

/// Allow 10 ms of computation past the timer. Ordinary exits deliver most
/// timers before a thread needs interrupting.
const LATE_BRANCHES: u64 = 10_000_000;
/// DR7 local and global enable bits for DR0 through DR3.
const DR7_ENABLES: u64 = 0xff;

/// The asynchronous overflow reached or passed the target. Retry from
/// a settled step with a wider margin.
#[derive(Debug)]
pub struct Skid {
    pub step: u64,
    pub past: u64,
}

impl std::fmt::Display for Skid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "counter overflow arrived {} branches past the preemption at step {}",
            self.past, self.step
        )
    }
}

impl std::error::Error for Skid {}

pub(crate) fn validate(config: &Config) -> Result<()> {
    if config.preemption == Preemption::AtExits {
        return Ok(());
    }
    if !matches!(
        config.clock,
        ClockSource::Branches(
            CounterEvent::AmdRetiredConditionalBranches
                | CounterEvent::IntelRetiredConditionalBranches
        )
    ) {
        bail!("preemption needs --clock branches with a conditional branch counter");
    }
    Ok(())
}

const PS_PER_NS: u64 = 1000;
// Sample once well before the target to measure local interrupt latency.
// A syscall loop can skid far less than a spin loop on the same host.
const PROBE_MARGIN: u64 = 262_144;
const MIN_MARGIN: u64 = 256;
const MAX_MARGIN: u64 = 131_072;
const HEADROOM_DIVISOR: u64 = 4;

#[derive(Default)]
pub(crate) struct State {
    // The KVM controls observe a boundary without delivering a timer.
    #[cfg(test)]
    pub(crate) observe: Option<u64>,
    #[cfg(test)]
    pub(crate) iretraps: usize,
    #[cfg(test)]
    pub(crate) delivered: Option<(u64, u64, u64)>,
    pub(crate) forced_margin: Option<u64>,
    returns: Option<Returns>,
    // The count that the next execution breakpoint must observe.
    next: Option<u64>,
    // Combined traps for one hop. Keep gdb's requested traps intact.
    pub(crate) walk: Option<debug::Debugging>,
    guarding: bool,
    debug_regs_free: Option<bool>,
    // Per-step measurements never enter the spec or a keyframe.
    margin: Option<u64>,
    retries: BTreeMap<u64, u64>,
}

impl State {
    // The recorder never returns to a step before its latest stop.
    pub(crate) fn forget_through(&mut self, step: u64) {
        self.retries.retain(|&missed, _| missed > step);
    }

    pub(crate) fn widen(&mut self, skid: &Skid) -> Result<()> {
        const RETRY_FACTOR: u64 = 2;
        let previous = self
            .retries
            .get(&skid.step)
            .copied()
            .or(self.margin)
            .unwrap_or(MIN_MARGIN);
        if previous >= MAX_MARGIN {
            bail!(
                "fixed preemption missed step {} at the maximum margin of {MAX_MARGIN} branches",
                skid.step
            );
        }
        let measured = previous.saturating_add(skid.past);
        self.retries.insert(
            skid.step,
            measured
                .saturating_mul(RETRY_FACTOR)
                .clamp(MIN_MARGIN, MAX_MARGIN),
        );
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Returns {
    sysret: u64,
    iret: u64,
}

impl Returns {
    // Read the same vmlinux that the spec hashes, including after import.
    // Rewind boots the guest at its link address.
    fn load(bytes: &[u8]) -> Result<Self> {
        const SYSRET_END: &str = "entry_SYSRETQ_end";
        const IRET: &str = "native_irq_return_iret";
        let image = object::read::elf::ElfFile64::<object::LittleEndian>::parse(bytes)?;
        let address = |name: &str| {
            image
                .symbol_by_name(name)
                .map(|s| s.address())
                .with_context(|| format!("preemption needs {name} in vmlinux"))
        };
        let sysret = address(SYSRET_END)?
            .checked_sub(debug::SYSRETQ.len() as u64)
            .context("invalid sysret address")?;
        Ok(Self {
            sysret,
            iret: address(IRET)?,
        })
    }

    fn contains(self, pc: u64) -> bool {
        pc == self.sysret || pc == self.iret
    }
}

impl Machine {
    pub(crate) fn fixed_kernel(&mut self, kernel: &[u8]) -> Result<()> {
        if self.config.preemption == Preemption::FixedV1 {
            self.preempt.returns = Some(Returns::load(kernel)?);
        }
        Ok(())
    }

    pub(crate) fn fixed_disarmed(&mut self) {
        self.preempt.guarding = false;
    }

    /// Carry retry margins into a fresh machine. Earlier timers in the
    /// silent prefix keep their own margins if a later timer missed.
    pub fn retry_fixed_preemption(&mut self, previous: &mut Machine, skid: &Skid) -> Result<()> {
        let old = &mut previous.preempt;
        old.widen(skid)?;
        self.preempt.retries = std::mem::take(&mut old.retries);
        self.preempt.returns = old.returns;
        Ok(())
    }

    /// Override the measured lead time to exercise the retry path.
    pub fn set_preemption_margin(&mut self, branches: u64) {
        self.preempt.forced_margin = Some(branches);
    }

    // Decide at the start of the step. Sampling DR7 again after a host
    // signal would let the timing of that signal change the schedule.
    pub(crate) fn can_preempt_step(&mut self) -> Result<bool> {
        if let Some(free) = self.preempt.debug_regs_free {
            return Ok(free);
        }

        let free = self.vcpu.get_debug_regs()?.dr7 & DR7_ENABLES == 0;
        self.preempt.debug_regs_free = Some(free);
        Ok(free)
    }

    pub(crate) fn aim_preemption(&mut self) -> Result<Option<u64>> {
        if self.config.preemption == Preemption::AtExits {
            return Ok(None);
        }
        // The armed timer, a frame arrival or the horizon.
        let Some(deadline) = self.dev.clock.next_event() else {
            return Ok(None);
        };
        if !self.can_preempt_step()? {
            return Ok(None);
        }
        let stepping = self.single_stepping();
        let Some(work) = &mut self.work else {
            return Ok(None);
        };
        let ns = deadline.saturating_sub(self.dev.clock.now);
        let target = work
            .total
            .saturating_add(ns.saturating_mul(PS_PER_NS) / PS_PER_BRANCH)
            .saturating_add(LATE_BRANCHES);
        #[cfg(test)]
        let target = self.preempt.observe.unwrap_or(target);
        let count = work.count()?;
        let left = target.saturating_sub(count);
        if left == 0 {
            return Err(Skid {
                step: self.dev.step + 1,
                past: count - target,
            }
            .into());
        }

        // A debugger step already stops at the next instruction.
        if stepping {
            return Ok(Some(target));
        }

        // Unless a test or a retry forces a margin, measure the skid in
        // the same stretch of computation as the intended interrupt.
        let state = &mut self.preempt;
        let retry = state.retries.get(&(self.dev.step + 1)).copied();
        let margin = if let Some(margin) = retry.or(state.forced_margin).or(state.margin) {
            margin.min(MAX_MARGIN)
        } else if left > PROBE_MARGIN {
            work.overflow.arm(left - PROBE_MARGIN)?;
            return Ok(Some(target));
        } else {
            let skid = PROBE_MARGIN - left;
            (skid + skid / HEADROOM_DIVISOR + MIN_MARGIN).min(MAX_MARGIN)
        };
        state.margin = Some(margin);

        if left > margin {
            work.overflow.arm(left - margin)?;
        } else {
            // Arm once per walk. A missed trap in a loop still stops the
            // guest, without four perf ioctls at every branch.
            if !state.guarding {
                work.overflow.arm(left + 1)?;
                state.guarding = true;
            }
            if state.next.is_none() {
                self.arm_successors(count)?;
            }
        }
        Ok(Some(target))
    }

    fn arm_successors(&mut self, count: u64) -> Result<()> {
        if self.vcpu.get_debug_regs()?.dr7 & DR7_ENABLES != 0 {
            bail!("guest hardware breakpoints in use during fixed preemption");
        }
        let returns = match self.preempt.returns {
            Some(returns) => returns,
            None => {
                // A keyframe restore skips the boot loader.
                let returns = Returns::load(&std::fs::read(&self.config.kernel)?)?;
                self.preempt.returns = Some(returns);
                returns
            }
        };
        let pc = self.registers()?.rip;
        let (mut stops, next) = successors(self, pc, count, returns)?;
        // An instruction anywhere in the block can fault. Intercept the
        // kernel's return before trusting another user instruction.
        // A block ending in a conditional jump cannot execute syscall.
        // Its exception path returns through iret, leaving one register
        // for gdb even when both branch successors need a trap.
        if next == count {
            stops.push(Trap::Execute(returns.sysret));
        }
        stops.push(Trap::Execute(returns.iret));
        let pass = stops.contains(&Trap::Execute(pc));
        let mut traps = self.debugger_traps().to_vec();
        traps.extend(stops);
        self.preempt.walk = Some(debug::Debugging {
            stepping: Stepping::No,
            traps,
        });
        self.apply_guest_debug()?;
        if pass {
            self.pass_breakpoint()?;
        }
        self.preempt.next = Some(next);
        Ok(())
    }

    pub(crate) fn reached_preemption(
        &mut self,
        target: u64,
        debug: &mut Option<DebugStop>,
    ) -> Result<bool> {
        let count = self
            .branch_count()?
            .context("preemption needs a branch counter")?;
        let Some(next) = self.preempt.next else {
            // A synchronous single step stops before the next instruction.
            if count == target && *debug == Some(DebugStop::Step) && self.single_stepping() {
                self.reset_preemption()?;
                return Ok(true);
            }
            // Even at equality, an asynchronous signal can be a store late.
            if count >= target {
                return Err(Skid {
                    step: self.dev.step + 1,
                    past: count - target,
                }
                .into());
            }
            return Ok(false);
        };
        let Some(DebugStop::Breakpoint(pc)) = *debug else {
            if count >= target {
                bail!("missed fixed preemption breakpoint at branch {target}");
            }
            return Ok(false);
        };

        // An unrelated debugger stop must reach gdb. If both parties
        // requested the same address, process the timer first.
        let requested = self.debugger_traps();
        let trap = Trap::Execute(pc);
        if !self
            .preempt
            .walk
            .as_ref()
            .is_some_and(|walk| walk.traps[requested.len()..].contains(&trap))
        {
            return Ok(false);
        }
        if !requested.contains(&trap) {
            *debug = None;
        }

        // At a kernel return an exception may have prevented the branch
        // from executing. Recompute the next hop from the return frame.
        let kernel = self.preempt.returns.is_some_and(|r| r.contains(pc));
        if kernel {
            #[cfg(test)]
            if self.preempt.returns.is_some_and(|r| r.iret == pc) {
                self.preempt.iretraps += 1;
            }
            if count >= target {
                bail!("kernel return at or past fixed preemption branch {target}");
            }
        } else if count != next || self.special_registers()?.cs.dpl != USER_DPL {
            bail!("unexpected transfer to {pc:#x} at branch {count}, expected {next}");
        }
        self.preempt.next = None;
        if count < target {
            // The next entry replaces the traps before the guest runs.
            return Ok(false);
        }
        self.reset_preemption()?;
        #[cfg(test)]
        {
            if self.preempt.observe.take().is_some() {
                *debug = Some(DebugStop::Branches);
                return Ok(false);
            }
            self.preempt.delivered = Some((self.dev.step + 1, count, pc));
        }
        Ok(true)
    }

    pub(crate) fn reset_preemption(&mut self) -> Result<()> {
        self.preempt.debug_regs_free = None;
        self.preempt.margin = None;
        self.fixed_disarmed();
        self.release_walk()
    }

    // An interruption can return control to gdb between any two hops.
    pub(crate) fn release_walk(&mut self) -> Result<()> {
        self.preempt.next = None;
        if self.preempt.walk.take().is_some() {
            self.apply_guest_debug()?;
        }
        Ok(())
    }
}

// Decode only as far as the next control transfer. Copy a short prefix
// at a time so a page boundary need not terminate a straight-line block.
fn transfer(m: &Machine, root: u64, mut pc: u64) -> Result<Option<Instruction>> {
    const WINDOW: usize = 256;
    const X86_MAX: usize = 15;
    const LONG_MODE: u32 = 64;

    // Bound decoding between watchdog checks on branchless code.
    const MAX_BLOCK: u64 = 1 << 20;
    let start = pc;
    let mut buf = [0; WINDOW];
    loop {
        if pc.wrapping_sub(start) >= MAX_BLOCK {
            bail!("no control transfer within {MAX_BLOCK} bytes at {start:#x}");
        }
        let n = m.read_virtual_in(root, pc, &mut buf)?;
        let mut decoder = Decoder::with_ip(LONG_MODE, &buf[..n], pc, DecoderOptions::NONE);
        loop {
            let op = decoder.decode();
            if op.is_invalid() {
                // The guest must fault before the next transfer. A short
                // read from a mapped page or a bad opcode is still an error.
                if decoder.last_error() == DecoderError::NoMoreBytes
                    && n < buf.len()
                    && m.physical_in(root, decoder.ip())?.is_none()
                {
                    return Ok(None);
                }
                bail!("cannot decode at {pc:#x}");
            }
            if op.flow_control() != FlowControl::Next {
                return Ok(Some(op));
            }
            pc = op.next_ip();
            if decoder.position() + X86_MAX > n {
                break;
            }
        }
    }
}

// Query register values only after trapping at the indirect instruction.
// Its own basic block may have just computed the address.
fn destination(
    m: &Machine,
    root: u64,
    op: &Instruction,
    user_rsp: Option<u64>,
) -> Result<Option<u64>> {
    let mut r = m.registers()?;
    // At iretq Linux has restored the integer registers. The CPU still
    // has to load the user stack pointer from the return frame.
    if let Some(rsp) = user_rsp {
        r.rsp = rsp;
    }
    let segments = m.special_registers()?;
    let register = |reg: Register| {
        Some(match reg.full_register() {
            Register::RAX => r.rax,
            Register::RBX => r.rbx,
            Register::RCX => r.rcx,
            Register::RDX => r.rdx,
            Register::RSI => r.rsi,
            Register::RDI => r.rdi,
            Register::RBP => r.rbp,
            Register::RSP => r.rsp,
            Register::R8 => r.r8,
            Register::R9 => r.r9,
            Register::R10 => r.r10,
            Register::R11 => r.r11,
            Register::R12 => r.r12,
            Register::R13 => r.r13,
            Register::R14 => r.r14,
            Register::R15 => r.r15,
            Register::FS => segments.fs.base,
            Register::GS => segments.gs.base,
            Register::CS | Register::DS | Register::ES | Register::SS => 0,
            _ => return None,
        })
    };
    let address = match (op.mnemonic(), op.op0_kind()) {
        (Mnemonic::Ret, _) => r.rsp,
        (_, OpKind::Register) => {
            return register(op.op0_register())
                .map(Some)
                .context("unknown register");
        }
        (_, OpKind::Memory) => op
            .virtual_address(0, 0, |reg, _, _| register(reg))
            .context("unknown memory base")?,
        _ => bail!("unsupported indirect transfer at {:#x}", r.rip),
    };
    let mut word = [0; size_of::<u64>()];
    let read = m.read_virtual_in(root, address, &mut word)?;
    if read != word.len() {
        // A missing operand faults before the transfer. Keep both
        // kernel return traps and resolve the pointer on the retry.
        if m.physical_in(root, address.wrapping_add(read as u64))?
            .is_none()
        {
            return Ok(None);
        }
        bail!("cannot read jump destination at {address:#x}");
    }
    Ok(Some(u64::from_le_bytes(word)))
}

fn successors(m: &Machine, pc: u64, count: u64, returns: Returns) -> Result<(Vec<Trap>, u64)> {
    let segments = m.special_registers()?;
    let root = segments.cr3 & debug::PTE_ADDRESS;
    if segments.cs.dpl != USER_DPL {
        if pc == returns.sysret {
            return Ok((vec![Trap::Execute(m.registers()?.rcx)], count));
        }
        if pc == returns.iret {
            // The user RSP follows RIP, CS and RFLAGS on the kernel stack.
            const THROUGH_RSP: usize = debug::IRET_FRAME_WORDS + 1;
            let mut frame = [[0u8; size_of::<u64>()]; THROUGH_RSP];
            let rsp = m.registers()?.rsp;
            let bytes = frame.as_flattened_mut();
            if m.read_virtual_in(root, rsp, bytes)? != bytes.len() {
                bail!("cannot read iret frame at {rsp:#x}");
            }
            let [dest, cs, flags, user_rsp] = frame.map(u64::from_le_bytes);
            const RPL_MASK: u64 = 3;
            if cs & RPL_MASK == u64::from(USER_DPL) && flags & debug::RFLAGS_RF == 0 {
                return Ok((vec![Trap::Execute(dest)], count));
            }
            if cs & RPL_MASK == u64::from(USER_DPL) {
                // RF suppresses an execution trap at the faulting pc. Decode
                // the resumed block before allowing the retry to execute.
                return user_successors(m, root, dest, count, Some(user_rsp));
            }
        }
        return Ok((Vec::new(), count));
    }
    if segments.cs.l == 0 {
        bail!("unsupported guest mode at {pc:#x}");
    }
    user_successors(m, root, pc, count, None)
}

fn user_successors(
    m: &Machine,
    root: u64,
    pc: u64,
    count: u64,
    user_rsp: Option<u64>,
) -> Result<(Vec<Trap>, u64)> {
    // Stop on both outcomes of a conditional jump. Other control
    // transfers must leave the conditional branch count unchanged.
    let Some(op) = transfer(m, root, pc)? else {
        // Trap only the kernel returns until Linux maps the instruction
        // page or delivers a signal. Neither retires a user branch.
        return Ok((Vec::new(), count));
    };
    let branch = op.near_branch_target();
    let mut stops = Vec::new();
    let mut next = count;
    match op.flow_control() {
        FlowControl::ConditionalBranch | FlowControl::UnconditionalBranch | FlowControl::Call
            if op.op0_kind() == OpKind::NearBranch64 =>
        {
            // A backward jump could land inside the block. Pass the
            // first visit to the target before enabling its trap.
            if branch > pc && branch <= op.ip() {
                stops.push(Trap::Execute(op.ip()));
            } else {
                stops.push(Trap::Execute(branch));
                if op.flow_control() == FlowControl::ConditionalBranch {
                    next += 1;
                    if op.next_ip() != branch {
                        stops.push(Trap::Execute(op.next_ip()));
                    }
                }
            }
        }
        FlowControl::IndirectBranch | FlowControl::IndirectCall | FlowControl::Return => {
            if op.ip() != pc {
                stops.push(Trap::Execute(op.ip()));
            } else if let Some(to) = destination(m, root, &op, user_rsp)? {
                stops.push(Trap::Execute(to));
            }
        }
        // A syscall or deliberate fault can deliver a signal. Only the
        // kernel return tells us which user instruction will run next.
        FlowControl::Call if op.mnemonic() == Mnemonic::Syscall => {}
        FlowControl::Exception if op.mnemonic() == Mnemonic::Ud2 => {}
        _ => bail!("unsupported {:?} at {:#x}", op.mnemonic(), op.ip()),
    }
    Ok((stops, next))
}

#[cfg(test)]
mod tests {
    // Check the retry policy without waiting for specific host latencies.
    use super::*;

    #[test]
    fn a_missed_timer_only_widens_its_own_margin() {
        // Retry a late sample at one step, then visit neighboring steps.
        const STEP: u64 = 720;
        let mut state = State {
            margin: Some(MIN_MARGIN),
            ..State::default()
        };
        let skid = Skid {
            step: STEP,
            past: MIN_MARGIN,
        };
        state.widen(&skid).unwrap();
        assert!(state.retries[&STEP] > MIN_MARGIN + skid.past);
        assert!(!state.retries.contains_key(&(STEP - 1)));
        assert!(!state.retries.contains_key(&(STEP + 1)));

        // An exact but asynchronous stop with zero initial margin
        // needs a positive margin on retry.
        let mut exact = State {
            margin: Some(0),
            ..State::default()
        };
        exact
            .widen(&Skid {
                step: STEP,
                past: 0,
            })
            .unwrap();
        assert!(exact.retries[&STEP] > 0);

        // A second failure at the cap must stop retrying.
        state.retries.insert(STEP, MAX_MARGIN);
        assert!(state.widen(&skid).is_err());
    }
}
