//! Checkpoints: a machine's state at steps it has passed, kept in memory,
//! so a debugger can rewind the machine to one of them in place.
//!
//! A fork from a keyframe builds a new VM and writes every page the
//! keyframes hold, which takes a good part of a second. Going back a few
//! instructions again and again, as a debugger running backwards does,
//! needs something cheaper. A checkpoint holds the vCPU, the interrupt
//! controllers and the monitor's own state, and only the pages written
//! since the checkpoint before it, its parent, which KVM's dirty log
//! names. The checkpoints form a tree whose root is the machine's origin:
//! the keyframes it was restored from, or boot.
//!
//! The machine's memory is always one checkpoint's, its anchor, with the
//! pages written since. Rewinding to another checkpoint writes back only
//! the pages that can differ: those written since the anchor, and those
//! either checkpoint's line of parents wrote below the checkpoint the two
//! lines share. Each page gets the contents the nearest checkpoint up the
//! target's line holds, else the origin's.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, Weak};

use anyhow::{Context, Result, bail};

use crate::layout::PAGE_SIZE;
use crate::memory::Mapping;
use crate::snapshot::{CpuState, DeviceState, Keyframe, Pages};
use crate::{Machine, Observer, Origin, Outcome, Skid};

/// A checkpoint, by its place in the order they were taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CheckpointId(usize);

/// A guest page number.
type Page = u32;

/// Where a checkpoint that asked for a child process to hold its pages
/// keeps them.
#[derive(Debug)]
#[must_use]
pub enum Held {
    /// In a forked child, which shares the pages with the machine.
    InChild,
    /// In this process, each page copied, as much memory again as the
    /// guest has written: no child could hold the pages, for this reason.
    Copied(anyhow::Error),
}

/// The checkpoints' lines of parents and the pages each wrote, without
/// the pages' contents: which pages a rewind writes back, and where each
/// one's contents come from.
#[derive(Debug, Default)]
struct Tree {
    /// Each checkpoint's parent, None for the origin, by id.
    parents: Vec<Option<CheckpointId>>,
    /// The pages written between each checkpoint's parent and it, by id.
    written: Vec<BTreeSet<Page>>,
}

/// Where a page's contents come from on a rewind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    /// The pages this checkpoint holds.
    Checkpoint(CheckpointId),
    /// The machine's origin.
    Origin,
}

impl Tree {
    /// Adds a checkpoint over `parent`, holding `written`.
    fn add(&mut self, parent: Option<CheckpointId>, written: BTreeSet<Page>) -> CheckpointId {
        self.parents.push(parent);
        self.written.push(written);
        CheckpointId(self.parents.len() - 1)
    }

    /// `id` and its line of parents, nearest first.
    fn line(&self, id: Option<CheckpointId>) -> Vec<CheckpointId> {
        let mut line = Vec::new();
        let mut at = id;
        while let Some(id) = at {
            line.push(id);
            at = self.parents[id.0];
        }
        line
    }

    /// The pages a rewind from `anchor`, with `since` written after it, to
    /// `target` writes back: those, and the pages each checkpoint wrote on
    /// either line of parents below the checkpoint the lines share.
    fn to_write_back(
        &self,
        anchor: Option<CheckpointId>,
        since: &BTreeSet<Page>,
        target: CheckpointId,
    ) -> BTreeSet<Page> {
        let from = self.line(anchor);
        let to = self.line(Some(target));
        let shared: BTreeSet<CheckpointId> =
            from.iter().filter(|id| to.contains(id)).copied().collect();
        let mut pages = since.clone();
        for id in from.iter().chain(&to).filter(|id| !shared.contains(id)) {
            pages.extend(&self.written[id.0]);
        }
        pages
    }

    /// Where page `page` comes from for the checkpoint whose line of
    /// parents is `line`, as [`Tree::line`] gives it: the nearest
    /// checkpoint up the line that wrote the page, else the origin. The
    /// caller makes the line, once for all the pages of a rewind.
    fn source(&self, line: &[CheckpointId], page: Page) -> Source {
        line.iter()
            .copied()
            .find(|id| self.written[id.0].contains(&page))
            .map_or(Source::Origin, Source::Checkpoint)
    }
}

/// Pages' contents by page number, kept in one buffer: a checkpoint's
/// or the origin's. A checkpoint of a large guest keeps thousands of
/// pages, and freeing them one allocation each took 0.13 s at the end of
/// a command.
#[derive(Debug, Default)]
struct KeptPages {
    /// Where each page's contents start in `bytes`.
    at: HashMap<Page, usize>,
    bytes: Vec<u8>,
    /// A child process that holds the guest RAM as it was at the
    /// checkpoint, for the pages that are not in `bytes`.
    holder: Option<Holder>,
}

/// A forked child that holds the parent's memory as it was at the fork.
/// The kernel shares the pages and copies a page only when one of the two
/// processes writes it. Thus the child costs memory only for the pages
/// that the parent writes after the fork. The child does nothing until
/// the parent kills it, and the kernel kills it if the parent thread
/// that forked it stops first.
#[derive(Debug)]
struct Holder {
    pid: libc::pid_t,
    /// Where guest RAM starts, in the child as in the parent.
    ram: usize,
}

impl Holder {
    /// Forks a holder of the guest RAM at `ram`. This fails if the
    /// kernel cannot fork the process, or if it does not let this process
    /// read the child's memory, for example with Yama's `ptrace_scope` at
    /// 2 or more.
    fn fork(ram: usize) -> Result<Holder> {
        // SAFETY: getpid has no preconditions.
        let parent = unsafe { libc::getpid() };
        // SAFETY: the parent has other threads, thus the child calls only
        // async-signal-safe functions.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(std::io::Error::last_os_error()).context("forking the holder");
        }
        if pid == 0 {
            // SAFETY: as above. If the parent stopped before the prctl,
            // the kernel sends no signal, thus the child stops itself.
            unsafe {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                if libc::getppid() != parent {
                    libc::_exit(0);
                }
                loop {
                    libc::pause();
                }
            }
        }
        let holder = Holder { pid, ram };
        holder.read(0, &mut [0u8; 1])?;
        Ok(holder)
    }

    fn read(&self, at: usize, out: &mut [u8]) -> Result<()> {
        let local = libc::iovec {
            iov_base: out.as_mut_ptr().cast(),
            iov_len: out.len(),
        };
        let remote = libc::iovec {
            iov_base: (self.ram + at) as *mut libc::c_void,
            iov_len: out.len(),
        };
        // SAFETY: `out` is ours and writable for its length.
        let n = unsafe { libc::process_vm_readv(self.pid, &local, 1, &remote, 1, 0) };
        if n != out.len() as isize {
            return Err(std::io::Error::last_os_error()).context("reading a page from the holder");
        }
        Ok(())
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        // SAFETY: our own child.
        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
            libc::waitpid(self.pid, std::ptr::null_mut(), 0);
        }
    }
}

impl KeptPages {
    /// Page `page`'s contents, read from the holder once if not kept.
    fn fetch(&mut self, page: Page) -> Result<Option<&[u8]>> {
        if !self.at.contains_key(&page)
            && let Some(holder) = &self.holder
        {
            let mut bytes = [0u8; PAGE_SIZE];
            holder.read(page as usize * PAGE_SIZE, &mut bytes)?;
            self.insert(page, &bytes);
        }
        Ok(self.get(page))
    }

    /// Room for `pages` pages without growing.
    fn with_capacity(pages: usize) -> KeptPages {
        KeptPages {
            at: HashMap::with_capacity(pages),
            bytes: Vec::with_capacity(pages * PAGE_SIZE),
            holder: None,
        }
    }

    /// Keeps `contents` as page `page`'s, unless the page has some.
    fn insert(&mut self, page: Page, contents: &[u8]) {
        if self.at.contains_key(&page) {
            return;
        }
        self.at.insert(page, self.bytes.len());
        self.bytes.extend_from_slice(contents);
    }

    /// Page `page`'s contents, if kept.
    fn get(&self, page: Page) -> Option<&[u8]> {
        let at = *self.at.get(&page)?;
        Some(&self.bytes[at..at + PAGE_SIZE])
    }
}

/// One checkpoint's state, and the contents of the pages it wrote.
struct Checkpoint {
    step: u64,
    cpu: CpuState,
    irqchips: Vec<Vec<u8>>,
    devices: DeviceState,
    /// The read and write records' encoder, which goes on from the
    /// records made up to the checkpoint, and the switches' encoder, with
    /// the switches up to the checkpoint that no batch holds yet pending.
    io: Option<rewind_trace::io_records::Encoder>,
    switches: Option<rewind_trace::switches::Encoder>,
    pages: KeptPages,
}

// A weak reference can outlive the last worker using a page. Box the
// bytes separately so the weak reference retains only the small header.
type Contents = Box<[u8]>;

/// Parallel recordings often have identical kernel and program pages.
/// Keep one candidate per guest page number for the lifetime of a batch.
/// The candidate is only a hint. Compare every byte before sharing.
#[derive(Clone, Debug, Default)]
pub struct RetryPool {
    candidates: Arc<Mutex<HashMap<Page, Weak<Contents>>>>,
}

impl RetryPool {
    fn share(&self, page: Page, bytes: &[u8]) -> Arc<Contents> {
        let mut candidates = self.candidates.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(saved) = candidates.get(&page).and_then(Weak::upgrade)
            && saved.as_ref().as_ref() == bytes
        {
            return saved;
        }

        let saved = Arc::new(Contents::from(bytes));
        candidates.insert(page, Arc::downgrade(&saved));
        saved
    }
}

/// Each worker keeps one version of each nonzero page. A recorder can
/// update and restore the dirty pages without unpacking the rest of RAM.
#[derive(Default)]
struct RetryPages {
    pages: HashMap<Page, Arc<Contents>>,
    pool: Option<RetryPool>,
}

impl RetryPages {
    fn update(&mut self, ram: &Mapping, dirty: &[usize]) -> Result<()> {
        const LEVEL: i32 = 1;
        let mut encoder = zstd::bulk::Compressor::new(LEVEL)?;
        let mut scratch = vec![0; zstd::zstd_safe::compress_bound(PAGE_SIZE)];
        for &page in dirty {
            let at = page * PAGE_SIZE;
            let bytes = &ram.as_slice()[at..at + PAGE_SIZE];
            if bytes == [0; PAGE_SIZE] {
                self.pages.remove(&(page as Page));
                continue;
            }

            // A full page always means raw bytes. Compression can make
            // already compressed input a few bytes larger.
            let n = encoder.compress_to_buffer(bytes, scratch.as_mut_slice())?;
            let data = if n < PAGE_SIZE { &scratch[..n] } else { bytes };

            // Compression happens outside the shared lock. A dirty
            // page always replaces the worker's reference in full.
            let saved = match &self.pool {
                Some(pool) => pool.share(page as Page, data),
                None => Arc::new(Contents::from(data)),
            };
            self.pages.insert(page as Page, saved);
        }
        Ok(())
    }

    fn restore(&self, ram: &mut Mapping, dirty: &[usize]) -> Result<()> {
        let mut decoder = zstd::bulk::Decompressor::new()?;
        for &page in dirty {
            let at = page * PAGE_SIZE;
            let dest = &mut ram.as_mut_slice()[at..at + PAGE_SIZE];
            match self.pages.get(&(page as Page)) {
                None => dest.fill(0),
                Some(bytes) if bytes.len() == PAGE_SIZE => dest.copy_from_slice(bytes),
                Some(bytes) => {
                    if decoder.decompress_to_buffer(bytes, dest)? != PAGE_SIZE {
                        bail!("short recovery page {page}");
                    }
                }
            }
        }
        Ok(())
    }
}

/// What a cluster set for the turn a machine is in. A device state does
/// not hold it, and a retry in the middle of a turn needs it.
struct TurnState {
    rx_at: Option<u64>,
    horizon: Option<u64>,
    parked: bool,
    net: Option<crate::net::Net>,
}

/// The latest recording stop replaces the previous one in place.
struct RetryPoint {
    ram: RetryPages,
    cpu: CpuState,
    irqchips: Vec<Vec<u8>>,
    devices: DeviceState,
    io: Option<rewind_trace::io_records::Encoder>,
    switches: Option<rewind_trace::switches::Encoder>,
    turn: TurnState,
}

/// An interactive resume can start between two instructions, after a
/// debugger changed memory, registers or traps. Keep the actual bytes
/// (including int3s) and both the settled and live branch counts.
struct Resume {
    state: Checkpoint,
    count: u64,
    int3s: crate::debug::Int3s,
    inspect: bool,
    input_sent: bool,
    typed: std::collections::VecDeque<u8>,
    timer_armed_at: Option<u64>,
    turn: TurnState,
}

/// A machine's checkpoints, and where its memory is relative to them.
#[derive(Default)]
pub(crate) struct Checkpoints {
    retry: Option<RetryPoint>,
    pool: Option<RetryPool>,
    // A retry can read the dirty log between two keyframes. Keep
    // the earlier writes visible to the next keyframe or checkpoint.
    pending: BTreeSet<usize>,
    tree: Tree,
    taken: Vec<Checkpoint>,
    /// The checkpoint whose memory the machine's is, with `since` written
    /// over it; None for the origin.
    anchor: Option<CheckpointId>,
    /// The pages written since the anchor, by the guest as the dirty log
    /// names them, or by the monitor.
    pub(crate) since: BTreeSet<Page>,
    /// The origin's pages read so far, each once.
    origin_pages: KeptPages,
    /// Boot's writes, made again into memory of their own, for a machine
    /// that booted.
    pub(crate) booted: Option<Mapping>,
}

impl Machine {
    /// Reads KVM's dirty log, which it clears, and notes the pages it
    /// names as written since the anchor. Returns their numbers. A
    /// machine without the log cannot say which pages changed, so asking
    /// one is an error rather than an empty answer.
    pub(crate) fn dirty_pages(&mut self) -> Result<Vec<usize>> {
        let mut pages = self.newly_dirty()?;
        if !self.checkpoints.pending.is_empty() {
            pages.extend(std::mem::take(&mut self.checkpoints.pending));
            pages.sort_unstable();
            pages.dedup();
        }
        Ok(pages)
    }

    // A recovery point can be newer than the last keyframe. Only the
    // pages written since the last log read can need restoring.
    fn newly_dirty(&mut self) -> Result<Vec<usize>> {
        if self.dirty_log == crate::DirtyLog::Off {
            bail!("the machine runs without a dirty log");
        }
        let pages = crate::read_dirty_log(&self.vm, self.dev.ram.len())?;
        self.checkpoints
            .since
            .extend(pages.iter().map(|&i| i as Page));
        for &page in &pages {
            self.dev.ram.mark_page(page);
        }
        Ok(pages)
    }

    /// The page the monitor writes into itself, which the dirty log does
    /// not see, once the guest has named it.
    fn shared_page(&self) -> Option<Page> {
        self.dev.shared.map(|s| (s as usize / PAGE_SIZE) as Page)
    }

    /// Start a short-lived checkpoint of a live fork. Preserve dirty
    /// pages for the caller even on hosts that cannot fork a holder.
    fn save_resume(&mut self) -> Result<Resume> {
        self.complete_pending_exit()?;
        let pages = match Holder::fork(self.dev.ram.host_addr() as usize) {
            Ok(holder) => KeptPages {
                holder: Some(holder),
                ..KeptPages::default()
            },
            Err(_) => {
                let dirty = self.dirty_pages()?;
                self.checkpoints.pending.extend(dirty);
                let written = self.dev.ram.written_pages();
                let mut copy = KeptPages::with_capacity(written.len());
                for page in written {
                    let at = page * PAGE_SIZE;
                    copy.insert(page as Page, &self.dev.ram.as_slice()[at..at + PAGE_SIZE]);
                }
                copy
            }
        };
        let (cpu, irqchips, devices) = self.state()?;
        Ok(Resume {
            state: Checkpoint {
                step: self.step(),
                cpu,
                irqchips,
                devices,
                pages,
                io: self.dev.io.clone(),
                switches: self.dev.switches.clone(),
            },
            count: self.branch_count()?.context("missing branch counter")?,
            int3s: self.int3s.clone(),
            inspect: self.dev.inspect,
            input_sent: self.dev.input_sent,
            typed: self.dev.typed.clone(),
            timer_armed_at: self.dev.timer_armed_at,
            turn: self.turn_state(),
        })
    }

    fn turn_state(&self) -> TurnState {
        TurnState {
            rx_at: self.dev.clock.rx_at,
            horizon: self.dev.clock.horizon,
            parked: self.dev.parked,
            net: self.dev.net.clone(),
        }
    }

    fn restore_turn(&mut self, turn: &TurnState) {
        self.dev.clock.rx_at = turn.rx_at;
        self.dev.clock.horizon = turn.horizon;
        self.dev.parked = turn.parked;
        self.dev.net.clone_from(&turn.net);
    }

    fn restore_resume(&mut self, resume: &Resume) -> Result<()> {
        self.complete_pending_exit()?;
        let saved = &resume.state;
        let mut dirty = self.newly_dirty()?;
        self.checkpoints.pending.extend(&dirty);

        // KVM cannot see writes by the monitor. Include both shared
        // pages and an int3 lifted to run one instruction.
        dirty.extend(self.shared_page().map(|p| p as usize));
        dirty.extend(saved.devices.shared.map(|s| s as usize / PAGE_SIZE));
        dirty.extend(resume.int3s.lifted.map(|a| a as usize / PAGE_SIZE));
        for page in dirty {
            let at = page * PAGE_SIZE;
            let dest = &mut self.dev.ram.as_mut_slice()[at..at + PAGE_SIZE];
            if let Some(holder) = &saved.pages.holder {
                holder.read(at, dest)?;
            } else if let Some(bytes) = saved.pages.get(page as Page) {
                dest.copy_from_slice(bytes);
            } else {
                dest.fill(0);
            }
        }

        self.apply_state(&saved.cpu, &saved.irqchips, &saved.devices)?;
        self.restore_turn(&resume.turn);
        self.dev.io = saved.io.clone();
        self.dev.switches = saved.switches.clone();
        self.dev.inspect = resume.inspect;
        self.dev.input_sent = resume.input_sent;
        self.dev.typed.clone_from(&resume.typed);
        self.dev.timer_armed_at = resume.timer_armed_at;
        self.int3s.clone_from(&resume.int3s);
        self.apply_guest_debug()?;

        // The clock charges the entire step even if GDB stopped halfway.
        if let crate::ClockSource::Branches(event) = self.config.clock {
            let mut work = crate::Work::open(event, resume.count)?;
            work.total = saved.devices.branches;
            self.work = Some(work);
        }
        Ok(())
    }

    /// A debugger or inspector cannot restart from the recording. Its
    /// edits and outstanding requests belong to the live machine alone.
    pub(crate) fn run_live(
        &mut self,
        until: Option<u64>,
        obs: &mut dyn Observer,
    ) -> Result<Outcome> {
        // Bound the silent prefix even on a long continue through a loop.
        const INTERVAL: u64 = 100_000_000;
        loop {
            let point = self.save_resume()?;
            self.preempt.forget_through(self.step());
            let through = self.branches().saturating_add(INTERVAL);
            let mut delivered = self.step();
            let mut interrupted = false;
            loop {
                // Replay only completed steps. A second late interrupt
                // in the silent prefix cannot lower the high water mark.
                let catching_up = self.step() < delivered;
                let result = if catching_up {
                    self.run_attempt(Some(delivered), &mut crate::Ignore, None)
                } else if interrupted {
                    return Ok(Outcome::Interrupted);
                } else {
                    self.run_attempt(until, obs, Some(through))
                };
                match result {
                    Err(error) => {
                        let Some(skid) = error.downcast_ref::<Skid>() else {
                            return Err(error);
                        };
                        delivered = delivered.max(skid.step - 1);
                        self.preempt.widen(skid)?;
                        self.restore_resume(&point)?;
                    }
                    // Finish a silent prefix before reporting Ctrl-C. A
                    // process-wide stop interrupts every entry, so a
                    // second interruption must return to the caller.
                    Ok(Outcome::Interrupted) if catching_up && !interrupted => interrupted = true,
                    Ok(Outcome::Paused) if catching_up => {}
                    Ok(Outcome::Debug(stop)) if catching_up => {
                        bail!("unexpected debugger stop {stop:?} while retrying step {delivered}");
                    }
                    Ok(Outcome::Paused)
                        if !obs.stop()
                            && until.is_none_or(|n| self.step() < n)
                            && !self.dev.clock.at_horizon() =>
                    {
                        break;
                    }
                    other => return other,
                }
            }
        }
    }

    /// Let recordings in the same batch reuse identical recovery pages.
    pub fn share_retry_pages(&mut self, pool: &RetryPool) {
        self.checkpoints.pool = Some(pool.clone());
    }

    /// Save the recording at a settled step. Pass each keyframe before
    /// trimming its dirty pages, or None throughout a recording that
    /// saves no intermediate keyframes and can consume the dirty log here.
    pub fn keep_preemption_point(&mut self, frame: Option<&Keyframe>) -> Result<()> {
        if self.config.preemption != crate::Preemption::FixedV1 {
            return Ok(());
        }

        let (cpu, irqchips, devices, dirty) = match frame {
            Some(frame) => {
                let pages = frame.pages.iter().map(|&(page, _)| page as usize).collect();
                (
                    frame.cpu.clone(),
                    frame.irqchips.clone(),
                    frame.devices.clone(),
                    pages,
                )
            }
            None => {
                self.complete_pending_exit()?;
                let dirty = self.dirty_pages()?;
                let (cpu, irqchips, devices) = self.state()?;
                (cpu, irqchips, devices, dirty)
            }
        };

        self.save_retry_point(cpu, irqchips, devices, dirty)
    }

    /// After a silent retry, keep the completed prefix so another
    /// miss does not run every earlier timer again. The next keyframe
    /// still needs to see the writes made before the miss.
    pub fn advance_preemption_point(&mut self) -> Result<()> {
        self.complete_pending_exit()?;
        let dirty = self.newly_dirty()?;
        self.checkpoints.pending.extend(&dirty);
        let (cpu, irqchips, devices) = self.state()?;
        self.save_retry_point(cpu, irqchips, devices, dirty)
    }

    /// Replay borrows a recovery point until the next comparison.
    /// A later replay may start from a different keyframe.
    pub fn discard_preemption_point(&mut self) {
        self.checkpoints.retry = None;
    }

    fn save_retry_point(
        &mut self,
        cpu: CpuState,
        irqchips: Vec<Vec<u8>>,
        devices: DeviceState,
        mut dirty: Vec<usize>,
    ) -> Result<()> {
        // A fork can start with a delta. Include the inherited pages at
        // the first stop and the monitor's shared page at every stop.
        let mut ram = match self.checkpoints.retry.take() {
            Some(previous) => previous.ram,
            None => {
                dirty = self.dev.ram.written_pages();
                RetryPages {
                    pool: self.checkpoints.pool.clone(),
                    ..RetryPages::default()
                }
            }
        };
        dirty.extend(self.shared_page().map(|p| p as usize));
        ram.update(&self.dev.ram, &dirty)?;
        self.preempt.forget_through(self.dev.step);
        self.checkpoints.retry = Some(RetryPoint {
            ram,
            cpu,
            irqchips,
            devices,
            io: self.dev.io.clone(),
            switches: self.dev.switches.clone(),
            turn: self.turn_state(),
        });
        Ok(())
    }

    /// Undo a late interrupt in place. Before the first stop the caller
    /// retries from the original boot or inherited keyframe.
    pub fn recover_preemption(&mut self, skid: &Skid) -> Result<bool> {
        let Some(point) = self.checkpoints.retry.take() else {
            return Ok(false);
        };
        self.preempt.widen(skid)?;
        self.complete_pending_exit()?;
        let mut dirty = self.newly_dirty()?;
        dirty.extend(self.shared_page().map(|p| p as usize));
        dirty.extend(point.devices.shared.map(|s| s as usize / PAGE_SIZE));
        point.ram.restore(&mut self.dev.ram, &dirty)?;

        self.apply_state(&point.cpu, &point.irqchips, &point.devices)?;
        self.restore_turn(&point.turn);
        self.dev.io = point.io.clone();
        self.dev.switches = point.switches.clone();
        self.checkpoints.retry = Some(point);
        Ok(true)
    }

    /// Keeps the machine as it is now, at a step's start, its pending exit
    /// completed, to rewind to later. The memory a debugger's int3 holds
    /// is kept as the guest wrote it.
    pub fn checkpoint(&mut self) -> Result<CheckpointId> {
        self.settle_for_checkpoint()?;
        self.keep_checkpoint(None)
    }

    /// As [`Machine::checkpoint`], but a forked child process holds the
    /// guest RAM until the machine is dropped, and a rewind reads from it
    /// only the pages it puts back. Thus the checkpoint copies no pages
    /// but the ones under a debugger's int3, which are few: the kernel
    /// copies a page only when the machine writes it after the
    /// checkpoint. This is for a checkpoint that holds many pages and that
    /// the run rewinds to at most a few times. If the child cannot be
    /// forked or read, the checkpoint copies the pages as
    /// [`Machine::checkpoint`] does, and the answer says why, since the
    /// copy takes as much memory again as the guest has written.
    ///
    /// The kernel stops the child when the thread that forked it ends, so
    /// the thread that takes the checkpoint must be the one that rewinds
    /// to it, or must outlive every rewind to it.
    ///
    /// The child shares every private page of the process, the RAM of
    /// the process's other machines included. While the child lives, the
    /// kernel copies each page that any of those machines writes. A
    /// process that runs several machines at once, as `rewind check`
    /// does, pays that for all of them, and takes a copying checkpoint
    /// instead.
    pub fn checkpoint_forked(&mut self) -> Result<(CheckpointId, Held)> {
        self.settle_for_checkpoint()?;
        match Holder::fork(self.dev.ram.host_addr() as usize) {
            Ok(holder) => Ok((self.keep_checkpoint(Some(holder))?, Held::InChild)),
            Err(why) => Ok((self.keep_checkpoint(None)?, Held::Copied(why))),
        }
    }

    /// Brings the machine's memory to where a checkpoint keeps it: the
    /// pending exit completed, and the pages the guest wrote since the
    /// last checkpoint named.
    fn settle_for_checkpoint(&mut self) -> Result<()> {
        self.complete_pending_exit()?;
        self.dirty_pages()?;
        Ok(())
    }

    /// Takes the checkpoint of a machine settled for one, with the pages
    /// written since the last checkpoint held by `holder`, or copied when
    /// there is none.
    fn keep_checkpoint(&mut self, holder: Option<Holder>) -> Result<CheckpointId> {
        let mut written = std::mem::take(&mut self.checkpoints.since);
        written.extend(self.shared_page());

        let pages = if let Some(holder) = holder {
            let mut pages = KeptPages {
                holder: Some(holder),
                ..KeptPages::default()
            };

            // The child's memory has each int3 a debugger wrote. The
            // pages under them are copied here as the guest wrote them,
            // so a rewind puts back no int3 that the debugger has
            // forgotten.
            let under_int3: BTreeSet<Page> = self
                .int3s
                .replaced
                .keys()
                .map(|physical| (physical / PAGE_SIZE as u64) as Page)
                .filter(|page| written.contains(page))
                .collect();
            let mut bytes = [0u8; PAGE_SIZE];
            for page in under_int3 {
                let at = page as u64 * PAGE_SIZE as u64;
                self.read_physical(at, &mut bytes)?;
                pages.insert(page, &bytes);
            }
            pages
        } else {
            let mut pages = KeptPages::with_capacity(written.len());
            let mut bytes = [0u8; PAGE_SIZE];
            for &page in &written {
                let at = page as u64 * PAGE_SIZE as u64;
                self.read_physical(at, &mut bytes)?;
                pages.insert(page, &bytes);
            }
            pages
        };
        let (cpu, irqchips, devices) = self.state()?;
        let parent = self.checkpoints.anchor;
        let id = self.checkpoints.tree.add(parent, written);
        self.checkpoints.taken.push(Checkpoint {
            step: self.dev.step,
            cpu,
            irqchips,
            devices,
            io: self.dev.io.clone(),
            switches: self.dev.switches.clone(),
            pages,
        });
        self.checkpoints.anchor = Some(id);
        Ok(id)
    }

    /// The non-zero pages of the keyframes the machine was restored from,
    /// each with the hash of its contents, in page order; None for a
    /// machine that booted.
    pub fn restored_pages(&self) -> Option<&[(u32, [u8; 32])]> {
        match &self.origin {
            Origin::Restored(pages) => Some(pages),
            Origin::Boot(_) => None,
        }
    }

    /// The step checkpoint `id` was taken at.
    pub fn checkpoint_step(&self, id: CheckpointId) -> u64 {
        self.checkpoints.taken[id.0].step
    }

    /// Puts the machine back as it was at checkpoint `id`, in place. The
    /// pages of a machine restored from keyframes come from `pages` when
    /// no checkpoint holds them. Takes out every int3 a debugger wrote,
    /// since the memory under them is the checkpoint's now, and leaves
    /// the debugger's traps to be set again.
    pub fn rewind(&mut self, id: CheckpointId, pages: &dyn Pages) -> Result<()> {
        self.complete_pending_exit()?;
        let int3s: Vec<u64> = self.int3s.replaced.keys().copied().collect();
        for physical in int3s {
            self.remove_int3(physical)?;
        }
        self.dirty_pages()?;

        // The pages that can differ, the shared page among them, now and
        // at the checkpoint, each with the checkpoint's contents.
        let mut back = self.checkpoints.tree.to_write_back(
            self.checkpoints.anchor,
            &self.checkpoints.since,
            id,
        );
        back.extend(self.shared_page());
        let target_shared = self.checkpoints.taken[id.0].devices.shared;
        back.extend(target_shared.map(|s| (s as usize / PAGE_SIZE) as Page));
        let line = self.checkpoints.tree.line(Some(id));
        for page in back {
            let source = self.checkpoints.tree.source(&line, page);
            let at = page as usize * PAGE_SIZE;

            // A page the origin had as zero is zeroed where it is. A guest
            // writes many such pages, each one it uses for the first time,
            // and reading one from the origin would copy 4 KiB of zeros
            // twice and keep them for as long as the machine lives.
            if source == Source::Origin && self.zero_at_origin(page) {
                self.dev.ram.as_mut_slice()[at..at + PAGE_SIZE].fill(0);
                self.dev.ram.mark_page(page as usize);
                continue;
            }

            if source == Source::Origin {
                self.read_origin_page(page, pages)?;
            }
            let contents = match source {
                Source::Checkpoint(from) => self.checkpoints.taken[from.0].pages.fetch(page)?,
                Source::Origin => self.checkpoints.origin_pages.get(page),
            }
            .expect("the page is kept where its source says");
            self.dev.ram.as_mut_slice()[at..at + PAGE_SIZE].copy_from_slice(contents);
            self.dev.ram.mark_page(page as usize);
        }

        // The vCPU, the interrupt controllers and the monitor's state. The
        // dirty log is not read again: it was emptied above, and it names
        // only the guest's writes, which the pages written back and the
        // state set here are not. The log starts afresh from the
        // checkpoint's memory as it stands.
        let checkpoint = &self.checkpoints.taken[id.0];
        let (cpu, irqchips, devices, io, switches) = (
            checkpoint.cpu.clone(),
            checkpoint.irqchips.clone(),
            checkpoint.devices.clone(),
            checkpoint.io.clone(),
            checkpoint.switches.clone(),
        );
        self.apply_state(&cpu, &irqchips, &devices)?;
        self.dev.io = io;
        self.dev.switches = switches;
        self.checkpoints.since.clear();
        self.checkpoints.anchor = Some(id);
        Ok(())
    }

    /// Puts the machine at the keyframe `chain` ends with, in place: the
    /// full keyframe first, as for [`Machine::restore`], and `trace` the
    /// run's records, which the encoders go on from at the last one's
    /// step. A machine restored from
    /// keyframes can differ from the last one only in the pages written
    /// since it was restored and the pages the two keyframes hold
    /// differently, so only those are written, from `pages`: about 3% of
    /// a large guest's memory for keyframes a few hundred steps apart,
    /// where a new machine reads every page. Checkpoints are dropped,
    /// since their pages are over the old origin, and the debugger's int3s
    /// taken out. Fails on a machine that booted, which has no keyframe
    /// memory to compare.
    pub fn restore_in_place(
        &mut self,
        chain: &[&Keyframe],
        pages: &(dyn Pages + Sync),
        trace: &[(u64, Vec<u8>)],
    ) -> Result<()> {
        let last = chain.last().context("restoring from no keyframes")?;
        if chain[0].parent.is_some() {
            anyhow::bail!("a keyframe chain must start with a full keyframe");
        }
        if !matches!(self.origin, Origin::Restored(_)) {
            anyhow::bail!("a machine that booted cannot be restored in place");
        }
        self.complete_pending_exit()?;
        let int3s: Vec<u64> = self.int3s.replaced.keys().copied().collect();
        for physical in int3s {
            self.remove_int3(physical)?;
        }
        self.dirty_pages()?;

        // Every page written since the old origin: by each checkpoint's
        // stretch, since the anchor, and by the monitor into the shared
        // page, now's and the keyframe's.
        let mut written = self.checkpoints.since.clone();
        for stretch in &self.checkpoints.tree.written {
            written.extend(stretch);
        }
        written.extend(self.shared_page());
        written.extend(
            last.devices
                .shared
                .map(|s| (s as usize / PAGE_SIZE) as Page),
        );

        // Those pages and the ones the keyframes hold differently, with
        // the new keyframe's contents, read on several threads.
        let ram_pages = self.dev.ram.len() / PAGE_SIZE;
        let new = crate::snapshot::final_pages(chain.iter().copied(), ram_pages)?;
        let Origin::Restored(old) = &self.origin else {
            unreachable!("checked to be restored above");
        };
        let rewrite = to_rewrite(old, &new, &written);
        for (page, _) in &rewrite {
            self.dev.ram.mark_page(*page as usize);
        }
        let ram = self.dev.ram.as_mut_slice();
        let mut read: Vec<(u32, &[u8; 32])> = Vec::new();
        for (page, hash) in &rewrite {
            match hash {
                Some(hash) => read.push((*page, hash)),
                None => {
                    let at = *page as usize * PAGE_SIZE;
                    ram[at..at + PAGE_SIZE].fill(0);
                }
            }
        }
        crate::snapshot::read_pages(ram, &read, pages)?;
        self.origin = Origin::Restored(new.into_iter().map(|(i, h)| (i, *h)).collect());

        // The checkpoints were over the old origin. The dirty log, emptied
        // above, starts afresh from the keyframe's memory without another
        // read: it names only the guest's writes, and the pages written
        // here are the monitor's.
        self.checkpoints = Checkpoints::default();
        self.apply_state(&last.cpu, &last.irqchips, &last.devices)?;
        self.resume_records(trace, last.devices.step)?;
        Ok(())
    }

    /// Whether the machine's origin had page `page` as zero: boot did not
    /// write the page, or the keyframes the machine was restored from
    /// hold no contents for the page.
    fn zero_at_origin(&self, page: Page) -> bool {
        match &self.origin {
            Origin::Boot(wrote) => wrote.binary_search(&page).is_err(),
            Origin::Restored(hashes) => hashes.binary_search_by_key(&page, |(p, _)| *p).is_err(),
        }
    }

    /// Keeps page `page` as the machine's origin had it, once: from the
    /// keyframes it was restored from, read through `pages`, or as boot
    /// wrote it.
    fn read_origin_page(&mut self, page: Page, pages: &dyn Pages) -> Result<()> {
        if self.checkpoints.origin_pages.get(page).is_some() {
            return Ok(());
        }
        let mut contents = [0u8; PAGE_SIZE];
        if let Origin::Restored(hashes) = &self.origin {
            if let Ok(i) = hashes.binary_search_by_key(&page, |(p, _)| *p) {
                pages.get(&hashes[i].1, &mut contents)?;
            }
        } else {
            if self.checkpoints.booted.is_none() {
                self.write_boot(crate::BootInto::Scratch)?;
            }
            let booted = self
                .checkpoints
                .booted
                .as_ref()
                .expect("boot memory written above");
            let at = page as usize * PAGE_SIZE;
            contents.copy_from_slice(&booted.as_slice()[at..at + PAGE_SIZE]);
        }
        self.checkpoints.origin_pages.insert(page, &contents);
        Ok(())
    }
}

/// The pages restoring keyframe memory `new` over memory restored from
/// `old`, with `written` written since, can change, in page order, each
/// with its hash in `new`, None where `new` holds none and the page is
/// zero: the pages written since, and those the two hold differently.
/// Both lists are of non-zero pages in page order.
fn to_rewrite(
    old: &[(Page, [u8; 32])],
    new: &[(Page, &[u8; 32])],
    written: &BTreeSet<Page>,
) -> Vec<(Page, Option<[u8; 32]>)> {
    let mut pages: BTreeSet<Page> = written.clone();
    let (mut i, mut j) = (0, 0);
    while i < old.len() || j < new.len() {
        match (old.get(i), new.get(j)) {
            (Some((a, ha)), Some((b, hb))) if a == b => {
                if ha != *hb {
                    pages.insert(*a);
                }
                i += 1;
                j += 1;
            }
            (Some((a, _)), Some((b, _))) if a < b => {
                pages.insert(*a);
                i += 1;
            }
            (Some((a, _)), None) => {
                pages.insert(*a);
                i += 1;
            }
            (_, Some((b, _))) => {
                pages.insert(*b);
                j += 1;
            }
            (None, None) => unreachable!("the loop ends when both are done"),
        }
    }
    pages
        .into_iter()
        .map(|page| {
            let hash = new
                .binary_search_by_key(&page, |(p, _)| *p)
                .ok()
                .map(|k| *new[k].1);
            (page, hash)
        })
        .collect()
}

/// Whether this host lets a process read the memory of its child, as a
/// forked checkpoint does: Yama's `ptrace_scope` is below 2, or the host
/// has no Yama. For the tests that expect a child to hold the pages.
#[cfg(test)]
pub(crate) fn reads_a_child() -> bool {
    /// The lowest `ptrace_scope` that refuses a process its child.
    const ADMIN_ONLY: u32 = 2;
    let Ok(scope) = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope") else {
        return true;
    };
    scope.trim().parse::<u32>().is_ok_and(|s| s < ADMIN_ONLY)
}

#[cfg(test)]
mod tests {
    // The checkpoints' bookkeeping on plain page numbers, with no VM: which
    // pages a rewind writes back, and where each one's contents come from.
    use super::*;

    #[test]
    fn retry_pages_shrink_repeated_data_and_replace_dirty_pages() -> Result<()> {
        // Compare a full save and a delta. Include a raw page, a page
        // cleared after the first save and a first write after the last.
        const COUNT: usize = 8;
        const RAW: usize = 1;
        const CLEARED: usize = 2;
        const UNTOUCHED: usize = COUNT - 1;
        const PATTERN: u8 = 0x5a;
        let mut ram = Mapping::anonymous(COUNT * PAGE_SIZE)?;
        ram.as_mut_slice()[..UNTOUCHED * PAGE_SIZE].fill(PATTERN);

        // Reproducible noise exercises the uncompressed fallback.
        let mut state = 1u32;
        for byte in &mut ram.as_mut_slice()[RAW * PAGE_SIZE..(RAW + 1) * PAGE_SIZE] {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *byte = state as u8;
        }
        let mut saved = RetryPages::default();
        let pages: Vec<usize> = (0..COUNT).collect();
        saved.update(&ram, &pages)?;
        let size: usize = saved.pages.values().map(|bytes| bytes.len()).sum();
        assert!(size < ram.len() / 2);
        assert_eq!(saved.pages[&(RAW as Page)].len(), PAGE_SIZE);

        ram.as_mut_slice()[CLEARED * PAGE_SIZE..(CLEARED + 1) * PAGE_SIZE].fill(0);
        saved.update(&ram, &[CLEARED])?;
        assert!(!saved.pages.contains_key(&(CLEARED as Page)));
        let expected = ram.as_slice().to_vec();
        ram.as_mut_slice().fill(!PATTERN);
        saved.restore(&mut ram, &pages)?;
        assert_eq!(ram.as_slice(), expected);
        Ok(())
    }

    #[test]
    fn parallel_retry_pages_share_only_equal_bytes() -> Result<()> {
        // Two schedules start together. Change a page in one and check
        // that each schedule can still recover its own original bytes.
        const INITIAL: u8 = 0x15;
        const CHANGED: u8 = 0x5a;
        let mut ram = Mapping::anonymous(PAGE_SIZE)?;
        let pool = RetryPool::default();
        let worker = || RetryPages {
            pool: Some(pool.clone()),
            ..RetryPages::default()
        };
        let mut left = worker();
        let mut right = worker();

        ram.as_mut_slice().fill(INITIAL);
        left.update(&ram, &[0])?;
        right.update(&ram, &[0])?;
        assert!(Arc::ptr_eq(&left.pages[&0], &right.pages[&0]));

        ram.as_mut_slice().fill(CHANGED);
        right.update(&ram, &[0])?;
        left.restore(&mut ram, &[0])?;
        assert_eq!(ram.as_slice(), [INITIAL; PAGE_SIZE]);
        right.restore(&mut ram, &[0])?;
        assert_eq!(ram.as_slice(), [CHANGED; PAGE_SIZE]);
        Ok(())
    }

    fn pages(list: &[Page]) -> BTreeSet<Page> {
        list.iter().copied().collect()
    }

    /// A holder reads a mapping's pages as they were when the holder was
    /// forked, whatever the mapping holds since. Two pages of a mapping
    /// that prefers huge pages, as guest RAM does, are written, a holder
    /// is forked, and the first page is written again: the holder reads
    /// both pages as they were, and the mapping has the later byte. A
    /// host that lets no process read its child skips the test and says
    /// so.
    #[test]
    fn a_holder_reads_the_pages_as_they_were_at_the_fork() {
        const BEFORE: u8 = 0xa5;
        const AFTER: u8 = 0x5a;
        if !reads_a_child() {
            eprintln!("skipped: this host lets no process read its child's memory");
            return;
        }
        let mut ram = Mapping::anonymous(4 * PAGE_SIZE).unwrap();
        let _advice = ram.prefer_huge_pages();
        ram.write(0, &[BEFORE]).unwrap();
        ram.write(PAGE_SIZE as u64, &[BEFORE]).unwrap();

        let holder = Holder::fork(ram.host_addr() as usize).unwrap();
        ram.write(0, &[AFTER]).unwrap();

        let mut page = [0u8; PAGE_SIZE];
        holder.read(0, &mut page).unwrap();
        assert_eq!(page[0], BEFORE);
        holder.read(PAGE_SIZE, &mut page).unwrap();
        assert_eq!(page[0], BEFORE);
        assert_eq!(ram.as_slice()[0], AFTER);
    }

    /// A line of checkpoints over the origin, each over the one before:
    /// a rewind down the line writes back what was written since the
    /// anchor and what the checkpoints between wrote, and nothing the
    /// target's own line had written before it.
    #[test]
    fn a_rewind_down_a_line_writes_back_what_came_after() {
        let mut tree = Tree::default();
        let a = tree.add(None, pages(&[1, 2]));
        let b = tree.add(Some(a), pages(&[3]));
        let c = tree.add(Some(b), pages(&[4]));
        assert_eq!(
            tree.to_write_back(Some(c), &pages(&[5]), a),
            pages(&[3, 4, 5])
        );
        assert_eq!(tree.to_write_back(Some(a), &pages(&[]), a), pages(&[]));
        assert_eq!(tree.to_write_back(Some(a), &pages(&[]), c), pages(&[3, 4]));
    }

    /// Two branches over one checkpoint: a rewind from one to the other
    /// writes back the pages either branch wrote below the shared one.
    #[test]
    fn a_rewind_across_branches_writes_back_both() {
        let mut tree = Tree::default();
        let root = tree.add(None, pages(&[1]));
        let left = tree.add(Some(root), pages(&[2]));
        let right = tree.add(Some(root), pages(&[3]));
        assert_eq!(
            tree.to_write_back(Some(left), &pages(&[9]), right),
            pages(&[2, 3, 9])
        );
        assert_eq!(
            tree.to_write_back(None, &pages(&[9]), left),
            pages(&[1, 2, 9])
        );
    }

    /// Restoring a keyframe over memory restored from another rewrites
    /// the pages the two keyframes hold differently and the pages written
    /// since, each with the new keyframe's hash or zero where it holds
    /// none: page 1 is the same in both but written since, 2 changed, 3
    /// is only in the old keyframe, 4 only in the new, 5 written since
    /// and in neither, and 6 the same in both and not written.
    #[test]
    fn restoring_over_rewrites_what_can_differ() {
        let (a, b, c, d, x) = ([1; 32], [2; 32], [3; 32], [4; 32], [9; 32]);
        let old = [(1, a), (2, b), (3, c), (6, a)];
        let new = [(1, &a), (2, &x), (4, &d), (6, &a)];
        assert_eq!(
            to_rewrite(&old, &new, &pages(&[1, 5])),
            [
                (1, Some(a)),
                (2, Some(x)),
                (3, None),
                (4, Some(d)),
                (5, None)
            ]
        );
    }

    /// Pages kept in one buffer read back by number: two pages kept, one
    /// asked for that was not, and a page kept again keeps its first
    /// contents, as a page read once from the origin does.
    #[test]
    fn kept_pages_read_back_by_number() {
        let mut kept = KeptPages::with_capacity(2);
        kept.insert(7, &[7; PAGE_SIZE]);
        kept.insert(3, &[3; PAGE_SIZE]);
        kept.insert(7, &[9; PAGE_SIZE]);
        assert_eq!(kept.get(7), Some(&[7; PAGE_SIZE][..]));
        assert_eq!(kept.get(3), Some(&[3; PAGE_SIZE][..]));
        assert_eq!(kept.get(4), None);
    }

    /// A page's contents come from the nearest checkpoint up the target's
    /// line that wrote it, and from the origin when none did. The line is
    /// made once for each target and asked about several pages, as a
    /// rewind asks.
    #[test]
    fn a_page_comes_from_the_nearest_checkpoint_that_wrote_it() {
        let mut tree = Tree::default();
        let a = tree.add(None, pages(&[1, 2]));
        let b = tree.add(Some(a), pages(&[2]));
        let other = tree.add(Some(a), pages(&[3]));
        let line = tree.line(Some(b));
        assert_eq!(tree.source(&line, 2), Source::Checkpoint(b));
        assert_eq!(tree.source(&line, 1), Source::Checkpoint(a));
        assert_eq!(tree.source(&line, 3), Source::Origin);
        let line = tree.line(Some(other));
        assert_eq!(tree.source(&line, 3), Source::Checkpoint(other));
    }
}
