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

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::layout::{PAGE_SIZE, RAM_BASE};
use crate::snapshot::{CpuState, DeviceState, Pages};
use crate::{Machine, Origin, Stop};

/// A checkpoint, by its monotonic creation sequence number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CheckpointId(u64);

#[cfg(test)]
impl CheckpointId {
    pub(crate) fn from_raw_for_test(id: u64) -> CheckpointId {
        CheckpointId(id)
    }
}

/// Marker included in errors returned when `rewind_count` fails to roll back
/// CPU/device state after an apply error, signaling cluster callers to poison
/// the session even on a single-node cluster (#3021).
pub(crate) const REWIND_ROLLBACK_FAILED_MARKER: &str = "rewind rollback failed";

/// A guest page number.
type Page = u32;

/// Fully staged O(dirty-pages) in-place restore ready to be copied into guest
/// RAM without any further page-store I/O.
pub(crate) struct StagedInPlaceRestore {
    zero_pages: Vec<Page>,
    read_pages: Vec<Page>,
    staged_bytes: Vec<u8>,
    new_origin: Vec<(Page, [u8; 32])>,
    cpu: CpuState,
    irqchips: Vec<Vec<u8>>,
    devices: DeviceState,
    trace: Vec<(u64, Vec<u8>)>,
    pub(crate) schedule: Option<rewind_trace::schedule::Schedule>,
    rewritten: usize,
}

/// Compact bitset of guest physical page indices dirtied since the last
/// committed keyframe or full restore. Uses O(RAM / 32 KiB) memory with O(1)
/// insertion and zero per-page heap allocations.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageBitmap {
    words: Vec<u64>,
}

impl PageBitmap {
    #[inline]
    pub fn insert(&mut self, page: usize) {
        let word = page >> 6;
        if word >= self.words.len() {
            self.words.resize(word + 1, 0);
        }
        self.words[word] |= 1u64 << (page & 63);
    }

    pub fn extend<I: IntoIterator<Item = usize>>(&mut self, pages: I) {
        for page in pages {
            self.insert(page);
        }
    }

    /// Sets every bit currently set in `other`.
    pub fn union_with(&mut self, other: &PageBitmap) {
        if other.words.len() > self.words.len() {
            self.words.resize(other.words.len(), 0);
        }
        for (dst, &src) in self.words.iter_mut().zip(other.words.iter()) {
            *dst |= src;
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        self.words.fill(0);
    }

    pub fn to_vec(&self) -> Vec<usize> {
        let mut out = Vec::new();
        for (wi, &word) in self.words.iter().enumerate() {
            let mut w = word;
            let base = wi << 6;
            while w != 0 {
                let tz = w.trailing_zeros() as usize;
                out.push(base + tz);
                w &= w - 1;
            }
        }
        out
    }

    pub fn extend_pages(&self, dst: &mut BTreeSet<Page>) {
        for (wi, &word) in self.words.iter().enumerate() {
            let mut w = word;
            let base = wi << 6;
            while w != 0 {
                let tz = w.trailing_zeros() as usize;
                dst.insert((base + tz) as Page);
                w &= w - 1;
            }
        }
    }
}

/// Pre-validated shared-page metadata read from planned RAM before mutating
/// guest RAM during [`Machine::rewind_count`], letting `apply_state` run
/// strictly before any RAM write so no backup copy of overwritten pages is
/// needed.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ValidatedSharedPage {
    pub(crate) net_rx_ring: Option<u64>,
    pub(crate) net_rx_slots: u32,
}

/// O(dirty-pages) undo log returned by [`Machine::apply_staged_restore_in_place`]
/// so a multi-node cluster restore can revert already-committed siblings if any
/// sibling fails Phase 3 commit (#1151, #1154).
pub(crate) struct InPlaceRollback {
    zero_pages: Vec<Page>,
    saved_zero_bytes: Vec<u8>,
    read_pages: Vec<Page>,
    saved_read_bytes: Vec<u8>,
    old_origin: Origin,
    old_checkpoints: Checkpoints,
    old_cpu: CpuState,
    old_irqchips: Vec<Vec<u8>>,
    old_devices: DeviceState,
    old_io: Option<rewind_trace::io_records::Encoder>,
    old_switches: Option<rewind_trace::switches::Encoder>,
    old_schedule: rewind_trace::schedule::Schedule,
    old_idle: bool,
    old_net_rx_pending: bool,
    old_stop: Option<Stop>,
    old_tx_queue: std::collections::VecDeque<(u64, Vec<u8>)>,
    old_tx_pending: Option<Vec<u8>>,
    old_monitor_dirty: BTreeSet<usize>,
    old_keyframe_dirty: PageBitmap,
    old_record_buffer: Vec<u8>,
    old_event_buffer: Vec<u8>,
    old_event_pending: bool,
    old_inspect: bool,
    old_input_sent: bool,
    old_virtio_console_pending: bool,
    old_timer_armed_at: Option<u64>,
    old_cluster_mode: bool,
}

/// Pure-Rust checkpoint tree, origin, and transient device state preserved across
/// a macOS local VM backup/recreate cycle when a full restore fails (#1152, #1153).
#[cfg(target_os = "macos")]
pub(crate) struct LocalMachineBackupState {
    origin: Origin,
    checkpoints: Checkpoints,
    io: Option<rewind_trace::io_records::Encoder>,
    switches: Option<rewind_trace::switches::Encoder>,
    schedule: rewind_trace::schedule::Schedule,
    idle: bool,
    net_rx_pending: bool,
    stop: Option<Stop>,
    tx_queue: std::collections::VecDeque<(u64, Vec<u8>)>,
    tx_pending: Option<Vec<u8>>,
    monitor_dirty_pages: BTreeSet<usize>,
    keyframe_dirty_pages: PageBitmap,
    record_buffer: Vec<u8>,
    event_buffer: Vec<u8>,
    event_pending: bool,
    inspect: bool,
    input_sent: bool,
    virtio_console_pending: bool,
    timer_armed_at: Option<u64>,
    cluster_mode: bool,
}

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
    /// Monotonic allocator for live and historical checkpoint IDs so released
    /// IDs are never reused and slot memory stays bounded by live checkpoints.
    next_id: u64,
    /// Each live checkpoint's parent, None for the origin, by id.
    parents: BTreeMap<CheckpointId, Option<CheckpointId>>,
    /// The pages written between each live checkpoint's parent and it, by id.
    written: BTreeMap<CheckpointId, BTreeSet<Page>>,
    /// Number of non-released direct children of each live checkpoint, by id.
    live_children: BTreeMap<CheckpointId, u32>,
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
        let id = CheckpointId(self.next_id);
        self.next_id += 1;
        if let Some(p) = parent {
            *self
                .live_children
                .get_mut(&p)
                .expect("parent checkpoint is live") += 1;
        }
        self.parents.insert(id, parent);
        self.written.insert(id, written);
        self.live_children.insert(id, 0);
        id
    }

    /// Whether checkpoint `id` can be released with the machine's memory
    /// at `anchor`: no rewind can need it once it is neither the anchor nor
    /// on the line of any checkpoint not released, which is so when every
    /// checkpoint over it is released.
    fn releasable(&self, id: CheckpointId, anchor: Option<CheckpointId>) -> bool {
        anchor != Some(id) && self.live_children.get(&id).copied() == Some(0)
    }

    /// Removes `id` from all sparse tables; it is on no line a rewind walks
    /// any more and retains zero slot memory.
    fn release(&mut self, id: CheckpointId) {
        if let Some(parent) = self.parents.remove(&id) {
            self.written.remove(&id);
            self.live_children.remove(&id);
            if let Some(p) = parent
                && let Some(count) = self.live_children.get_mut(&p)
            {
                *count = count.saturating_sub(1);
            }
        }
    }

    /// `id` and its line of parents, nearest first.
    fn line(&self, id: Option<CheckpointId>) -> Vec<CheckpointId> {
        let mut line = Vec::new();
        let mut at = id;
        while let Some(cur) = at {
            line.push(cur);
            at = self.parents.get(&cur).copied().flatten();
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
            if let Some(w) = self.written.get(id) {
                pages.extend(w);
            }
        }
        pages
    }

    /// Where page `page` of checkpoint `target` comes from: the nearest
    /// checkpoint up its line that wrote it, else the origin, reusing a
    /// precomputed `target` parent line to avoid allocating per page during
    /// a rewind.
    fn source_along(&self, line: &[CheckpointId], page: Page) -> Source {
        line.iter()
            .copied()
            .find(|id| self.written.get(id).is_some_and(|w| w.contains(&page)))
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
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct Holder {
    pid: libc::pid_t,
    /// Where guest RAM starts, in the child as in the parent.
    ram: usize,
}

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
impl Drop for Holder {
    fn drop(&mut self) {
        // SAFETY: our own child.
        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
            libc::waitpid(self.pid, std::ptr::null_mut(), 0);
        }
    }
}

#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
struct Holder;

#[cfg(not(target_os = "linux"))]
impl Holder {
    fn fork(_ram: usize) -> Result<Holder> {
        bail!("forked checkpoints are only supported on Linux")
    }

    fn read(&self, _at: usize, _out: &mut [u8]) -> Result<()> {
        bail!("forked checkpoints are only supported on Linux")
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
    schedule: rewind_trace::schedule::Schedule,
    idle: bool,
    net_rx_pending: bool,
    stop: Option<Stop>,
    /// Pages dirty relative to the keyframe parent active when this checkpoint
    /// was captured, restored on rewind so rolling back a session's keyframe
    /// parent across a later snapshot never drops pages from the next delta.
    keyframe_dirty_pages: PageBitmap,
    pages: KeptPages,
}

/// Empty page store used by [`Machine::rewind_local`] on machines that booted
/// from scratch (where every origin page comes from `checkpoints.booted`).
struct BootOnlyPages;

impl Pages for BootOnlyPages {
    fn put_all(&mut self, _pages: &[&[u8]]) -> Result<Vec<[u8; 32]>> {
        bail!("BootOnlyPages does not store pages")
    }

    fn get(&self, _hash: &[u8; 32], _out: &mut [u8]) -> Result<()> {
        bail!("rewind_local requires a machine booted from scratch (not restored from external store)")
    }
}

/// A machine's checkpoints, and where its memory is relative to them.
#[derive(Default)]
pub(crate) struct Checkpoints {
    tree: Tree,
    taken: BTreeMap<CheckpointId, Checkpoint>,
    /// The checkpoint whose memory the machine's is, with `since` written
    /// over it; None for the origin.
    anchor: Option<CheckpointId>,
    /// The pages written since the anchor, by the guest as the dirty log
    /// names them, or by the monitor.
    pub(crate) since: BTreeSet<Page>,
    /// The origin's pages read so far, each once.
    origin_pages: KeptPages,
    /// Snapshot of `Mapping::written` immediately after `write_boot_ram()`.
    /// Any origin page NOT set in this bitmap is guaranteed all-zeros at step 0,
    /// so rewinding it can zero-fill directly without consulting boot images.
    pub(crate) boot_written: Option<Vec<u64>>,
}

impl Machine {
    /// Reads KVM's dirty log (and drains any monitor-written dirty pages),
    /// notes them as written since the anchor, and returns their deduplicated
    /// page numbers.
    pub(crate) fn dirty_pages(&mut self) -> Result<Vec<usize>> {
        if self.dirty_log == crate::DirtyLog::Off {
            bail!("the machine runs without a dirty log");
        }
        let mut pages = self.drain_dirty_log()?;
        let had_monitor = !self.dev.monitor_dirty_pages.is_empty();
        if had_monitor {
            pages.extend(std::mem::take(&mut self.dev.monitor_dirty_pages));
            pages.sort_unstable();
            pages.dedup();
        }
        self.checkpoints
            .since
            .extend(pages.iter().map(|&i| i as Page));
        self.dev.keyframe_dirty_pages.extend(pages.iter().copied());
        for &page in &pages {
            self.dev.ram.mark_page(page);
        }
        Ok(pages)
    }

    /// Whether this machine has any in-memory checkpoints still live.
    pub fn has_checkpoints(&self) -> bool {
        !self.checkpoints.taken.is_empty()
    }

    /// Number of live in-memory checkpoints currently retained by this machine
    /// (for bounded-memory verification).
    pub fn live_checkpoint_count(&self) -> (usize, usize) {
        (
            self.checkpoints.taken.len(),
            self.checkpoints.tree.parents.len(),
        )
    }

    /// Read-only check that checkpoint `id` is live on this machine and can be
    /// rewound to without mutating state.
    pub fn can_rewind(&self, id: CheckpointId) -> Result<()> {
        let Some(target) = self.checkpoints.taken.get(&id) else {
            bail!("unknown, invalidated, or released checkpoint id {}", id.0);
        };
        self.validate_state(&target.cpu, &target.irqchips, &target.devices)
    }

    /// Replaces the machine's active perturbation & guest-RNG reseed schedule
    /// (used when branching from a checkpoint with a fresh seed/schedule).
    pub fn set_schedule(&mut self, schedule: rewind_trace::schedule::Schedule) {
        self.dev.schedule = schedule;
    }

    /// Returns a deterministic 256-bit hash of all guest physical RAM bytes
    /// (for full-RAM rewind equivalence verification tests).
    pub fn ram_hash(&self) -> [u8; 32] {
        let mut s: [u64; 4] = [
            0xcbf2_9ce4_8422_2325,
            0x9e37_79b9_7f4a_7c15,
            0xbf58_476d_1ce4_e5b9,
            0x94d0_49bb_1331_11eb,
        ];
        for (i, &chunk) in self.dev.ram.as_slice().as_chunks::<8>().0.iter().enumerate() {
            let word = u64::from_le_bytes(chunk);
            let lane = &mut s[i & 3];
            *lane = (*lane ^ word).wrapping_mul(0x0100_0000_01b3);
            *lane ^= *lane >> 31;
        }
        let mut out = [0u8; 32];
        for (i, lane) in s.iter().enumerate() {
            out[i * 8..(i + 1) * 8].copy_from_slice(&lane.to_le_bytes());
        }
        out
    }

    /// The page the monitor writes into itself, which the dirty log does
    /// not see, once the guest has named it.
    fn shared_page(&self) -> Option<Page> {
        self.dev
            .shared
            .and_then(|s| s.checked_sub(RAM_BASE))
            .map(|off| (off as usize / PAGE_SIZE) as Page)
    }

    pub(crate) fn check_not_poisoned(&self) -> Result<()> {
        if let Some(reason) = &self.dev.poisoned {
            bail!("VM is poisoned after unrecoverable rollback failure: {reason}");
        }
        Ok(())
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
        self.check_not_poisoned()?;
        let prof = crate::profile_stats::enabled();
        self.complete_pending_exit()?;
        // Drain the hypervisor dirty log into `checkpoints.since` and
        // `keyframe_dirty_pages`. Do NOT re-insert drained pages into
        // `monitor_dirty_pages`, or the next checkpoint/rewind would treat
        // already-captured pages as freshly dirtied.
        let t_dirty = prof.then(std::time::Instant::now);
        let _ = self.dirty_pages()?;
        if let Some(t) = t_dirty {
            crate::profile_stats::add(
                &crate::profile_stats::STATS.ckpt_dirty_log_ns,
                t.elapsed().as_nanos() as u64,
            );
        }
        Ok(())
    }

    /// Takes the checkpoint of a machine settled for one, with the pages
    /// written since the last checkpoint held by `holder`, or copied when
    /// there is none.
    fn keep_checkpoint(&mut self, holder: Option<Holder>) -> Result<CheckpointId> {
        let prof = crate::profile_stats::enabled();
        // Stage `written` from `checkpoints.since` without mutating it yet so
        // any error while reading pages or vCPU state leaves `checkpoints.since`
        // intact for future checkpoints and rewinds.
        let mut written = self.checkpoints.since.clone();
        written.extend(self.shared_page());

        let t_copy = prof.then(std::time::Instant::now);
        let (pages, copied_pages) = if let Some(holder) = holder {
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
                .filter_map(|physical| physical.checked_sub(RAM_BASE))
                .map(|off| (off / PAGE_SIZE as u64) as Page)
                .filter(|page| written.contains(page))
                .collect();
            let count = under_int3.len();
            let mut bytes = [0u8; PAGE_SIZE];
            for page in under_int3 {
                let at = RAM_BASE + page as u64 * PAGE_SIZE as u64;
                self.read_physical(at, &mut bytes)?;
                pages.insert(page, &bytes);
            }
            (pages, count)
        } else {
            let mut pages = KeptPages::with_capacity(written.len());
            let mut bytes = [0u8; PAGE_SIZE];
            for &page in &written {
                let at = RAM_BASE + page as u64 * PAGE_SIZE as u64;
                self.read_physical(at, &mut bytes)?;
                pages.insert(page, &bytes);
            }
            (pages, written.len())
        };
        if let Some(t) = t_copy {
            crate::profile_stats::add(&crate::profile_stats::STATS.ckpt_calls, 1);
            crate::profile_stats::add(
                &crate::profile_stats::STATS.ckpt_pages,
                copied_pages as u64,
            );
            crate::profile_stats::add(
                &crate::profile_stats::STATS.ckpt_copy_ns,
                t.elapsed().as_nanos() as u64,
            );
        }
        let t_state = prof.then(std::time::Instant::now);
        let (cpu, irqchips, devices) = self.state()?;
        if let Some(t) = t_state {
            crate::profile_stats::add(
                &crate::profile_stats::STATS.ckpt_state_ns,
                t.elapsed().as_nanos() as u64,
            );
        }
        let parent = self.checkpoints.anchor;
        let id = self.checkpoints.tree.add(parent, written);
        self.checkpoints.since.clear();
        self.checkpoints.taken.insert(
            id,
            Checkpoint {
                step: self.dev.step,
                cpu,
                irqchips,
                devices,
                io: self.dev.io.clone(),
                switches: self.dev.switches.clone(),
                schedule: self.dev.schedule.clone(),
                idle: self.dev.idle,
                net_rx_pending: self.dev.net_rx_pending,
                stop: self.dev.stop,
                keyframe_dirty_pages: self.dev.keyframe_dirty_pages.clone(),
                pages,
            },
        );
        self.checkpoints.anchor = Some(id);
        Ok(id)
    }

    /// The non-zero pages of the keyframes the machine was restored from,
    /// each with the hash of its contents, in page order; None for a
    /// machine that booted.
    pub fn restored_pages(&self) -> Option<&[(u32, [u8; 32])]> {
        match &self.origin {
            Origin::Restored(pages) => Some(pages),
            Origin::Boot => None,
        }
    }

    /// Read-only check that checkpoint `id` can be released on this active
    /// machine without mutating any state.
    pub fn can_release_checkpoint(&self, id: CheckpointId) -> Result<()> {
        self.can_release_checkpoint_inner(id, false)
    }

    /// Read-only check that checkpoint `id` can be released on a parked
    /// (non-active boot) machine. A parked machine's anchor leaf may be
    /// released by folding its written set into `since` and moving the anchor
    /// to its parent (or `None` when it is the last live checkpoint).
    pub(crate) fn can_release_parked_checkpoint(&self, id: CheckpointId) -> Result<()> {
        self.can_release_checkpoint_inner(id, true)
    }

    fn can_release_checkpoint_inner(&self, id: CheckpointId, allow_anchor: bool) -> Result<()> {
        if !self.checkpoints.taken.contains_key(&id) {
            bail!("no checkpoint {id:?}");
        }
        let anchor = if allow_anchor {
            None
        } else {
            self.checkpoints.anchor
        };
        if !self.checkpoints.tree.releasable(id, anchor) {
            bail!("checkpoint {id:?} is released already, the anchor, or under one kept");
        }
        Ok(())
    }

    /// Frees checkpoint `id`'s entire payload, for good: it can no longer be
    /// rewound to. Only a checkpoint no rewind can need any more can go: not
    /// the one the machine's memory is anchored to, and none another checkpoint
    /// still kept was taken over.
    pub fn release_checkpoint(&mut self, id: CheckpointId) -> Result<()> {
        self.release_checkpoint_inner(id, false)
    }

    /// Releases checkpoint `id` on a parked (non-active boot) machine.
    pub(crate) fn release_parked_checkpoint(&mut self, id: CheckpointId) -> Result<()> {
        self.release_checkpoint_inner(id, true)
    }

    /// Rolls back a freshly created leaf checkpoint that is still the current
    /// anchor (used when a sibling node or disk lock fails during multi-node
    /// `Cluster::checkpoint`, restoring the exact pre-checkpoint anchor and
    /// `since` set).
    pub(crate) fn rollback_leaf_checkpoint(&mut self, id: CheckpointId) -> Result<()> {
        if self.checkpoints.anchor != Some(id) {
            bail!("checkpoint {id:?} is not the current leaf anchor");
        }
        self.release_checkpoint_inner(id, true)
    }

    /// Populates `checkpoints.origin_pages` from the non-zero restored pages
    /// currently in guest RAM when `dirty_log == DirtyLog::On`, so subsequent
    /// `rewind_local` calls never require an external [`Pages`] store.
    pub(crate) fn cache_restored_origin_pages(&mut self) {
        if self.dirty_log != crate::DirtyLog::On {
            return;
        }
        let Origin::Restored(hashes) = &self.origin else {
            return;
        };
        let ram = self.dev.ram.as_slice();
        let mut kept = KeptPages::with_capacity(hashes.len());
        for &(page, _) in hashes {
            let at = page as usize * PAGE_SIZE;
            kept.insert(page, &ram[at..at + PAGE_SIZE]);
        }
        self.checkpoints.origin_pages = kept;
    }

    fn release_checkpoint_inner(&mut self, id: CheckpointId, allow_anchor: bool) -> Result<()> {
        self.can_release_checkpoint_inner(id, allow_anchor)?;
        if allow_anchor && self.checkpoints.anchor == Some(id) {
            if let Some(written) = self.checkpoints.tree.written.get(&id) {
                self.checkpoints.since.extend(written.iter().copied());
            }
            self.checkpoints.anchor = self.checkpoints.tree.parents.get(&id).copied().flatten();
        }
        self.checkpoints.tree.release(id);
        self.checkpoints.taken.remove(&id);
        Ok(())
    }

    /// The step checkpoint `id` was taken at.
    pub fn checkpoint_step(&self, id: CheckpointId) -> u64 {
        self.checkpoints
            .taken
            .get(&id)
            .expect("checkpoint id is live")
            .step
    }

    /// Puts a booted machine back as it was at checkpoint `id` purely in RAM
    /// (zero external page store I/O), returning how many guest pages were
    /// rewritten.
    pub fn rewind_local(&mut self, id: CheckpointId) -> Result<usize> {
        self.rewind_count(id, &BootOnlyPages)
    }

    /// Puts the machine back as it was at checkpoint `id`, in place. The
    /// pages of a machine restored from keyframes come from `pages` when
    /// no checkpoint holds them. Takes out every int3 a debugger wrote,
    /// since the memory under them is the checkpoint's now, and leaves
    /// the debugger's traps to be set again.
    pub fn rewind(&mut self, id: CheckpointId, pages: &dyn Pages) -> Result<()> {
        let _ = self.rewind_count(id, pages)?;
        Ok(())
    }

    fn rewind_count(&mut self, id: CheckpointId, pages: &dyn Pages) -> Result<usize> {
        self.check_not_poisoned()?;
        self.can_rewind(id)?;
        let target_shared = {
            let target = self
                .checkpoints
                .taken
                .get(&id)
                .expect("checked live by can_rewind");
            self.validate_state(&target.cpu, &target.irqchips, &target.devices)?;
            target.devices.shared
        };
        self.complete_pending_exit()?;
        let prof = crate::profile_stats::enabled();
        // Drain the hypervisor dirty log into `checkpoints.since` and
        // `keyframe_dirty_pages` without feeding drained pages back into
        // `monitor_dirty_pages`.
        let t_dirty = prof.then(std::time::Instant::now);
        let _ = self.dirty_pages()?;
        if let Some(t) = t_dirty {
            crate::profile_stats::add(
                &crate::profile_stats::STATS.rewind_dirty_log_ns,
                t.elapsed().as_nanos() as u64,
            );
        }

        // The pages that can differ, the shared page among them, now and
        // at the checkpoint, each with the checkpoint's contents.
        let t_plan = prof.then(std::time::Instant::now);
        let mut back = self.checkpoints.tree.to_write_back(
            self.checkpoints.anchor,
            &self.checkpoints.since,
            id,
        );
        back.extend(self.shared_page());
        back.extend(
            target_shared
                .and_then(|s| s.checked_sub(RAM_BASE))
                .map(|off| (off as usize / PAGE_SIZE) as Page),
        );
        let rewritten = back.len();
        let target_line = self.checkpoints.tree.line(Some(id));

        // Stage-then-commit: resolve every required non-zero origin page and
        // fetch any forked-holder checkpoint page BEFORE validating the shared
        // page, removing int3s, or writing a single byte of guest RAM.
        let mut planned: Vec<(Page, Source)> = Vec::with_capacity(rewritten);
        for page in back {
            let source = self.checkpoints.tree.source_along(&target_line, page);
            match source {
                Source::Origin if !self.is_zero_origin_page(page) => {
                    self.read_origin_page(page, pages)?;
                }
                Source::Checkpoint(from) => {
                    self.checkpoints
                        .taken
                        .get_mut(&from)
                        .expect("ancestor checkpoint is live")
                        .pages
                        .fetch(page)?;
                }
                Source::Origin => {}
            }
            planned.push((page, source));
        }
        if let Some(t) = t_plan {
            crate::profile_stats::add(
                &crate::profile_stats::STATS.rewind_plan_ns,
                t.elapsed().as_nanos() as u64,
            );
        }

        // Validate the target checkpoint's shared PV interface and read its
        // legacy PV net_rx_ring metadata against the planned RAM view BEFORE
        // mutating live RAM, so `apply_state` can run first and never needs an
        // O(dirty) backup allocation of overwritten guest RAM.
        let validated_shared = if let Some(shared) = target_shared {
            let read_planned = |gpa: u64, dst: &mut [u8]| -> Result<()> {
                let base_off = gpa
                    .checked_sub(RAM_BASE)
                    .context("checkpoint shared page address is outside guest RAM")?;
                let end_off = base_off
                    .checked_add(dst.len() as u64)
                    .context("checkpoint shared page offset overflow")?;
                let ram = self.dev.ram.as_slice();
                if end_off as usize > ram.len() {
                    bail!("checkpoint shared offset {base_off:#x} exceeds guest RAM");
                }
                for (i, byte) in dst.iter_mut().enumerate() {
                    let off = base_off as usize + i;
                    let page = (off / PAGE_SIZE) as Page;
                    let in_page = off % PAGE_SIZE;
                    if let Ok(pos) = planned.binary_search_by_key(&page, |&(p, _)| p) {
                        *byte = match planned[pos].1 {
                            Source::Checkpoint(from) => {
                                self.checkpoints
                                    .taken
                                    .get(&from)
                                    .expect("ancestor checkpoint is live")
                                    .pages
                                    .get(page)
                                    .expect("page is kept where its source says")[in_page]
                            }
                            Source::Origin if self.is_zero_origin_page(page) => 0,
                            Source::Origin => {
                                self.checkpoints
                                    .origin_pages
                                    .get(page)
                                    .expect("origin page staged above")[in_page]
                            }
                        };
                    } else {
                        *byte = ram[off];
                    }
                }
                Ok(())
            };
            let mut ver = [0u8; 4];
            read_planned(shared + crate::pv::SHARED_INTERFACE, &mut ver)?;
            crate::pv::check_interface(u32::from_le_bytes(ver))?;
            let (net_rx_ring, net_rx_slots) = if self.config.net.is_some() {
                let mut ring_b = [0u8; 8];
                let mut slots_b = [0u8; 4];
                read_planned(shared + crate::pv::SHARED_NET_RX_RING, &mut ring_b)?;
                read_planned(shared + crate::pv::SHARED_NET_RX_SLOTS, &mut slots_b)?;
                let ring = u64::from_le_bytes(ring_b);
                let slots = u32::from_le_bytes(slots_b);
                if ring != 0 && (1..=crate::pv::NET_RX_SLOTS_MAX).contains(&slots) {
                    (Some(ring), slots)
                } else {
                    (None, 0)
                }
            } else {
                (None, 0)
            };
            Some(ValidatedSharedPage {
                net_rx_ring,
                net_rx_slots,
            })
        } else {
            None
        };

        // Snapshot current CPU/device/stop state BEFORE touching breakpoints or
        // applying target state, so any error during state capture, breakpoint
        // removal, or target apply leaves the live machine completely intact
        // without copying guest RAM (#3020).
        let (old_cpu, old_irqchips, old_devices) = self.state()?;
        let old_stop = self.dev.stop;
        let old_tx_queue = self.dev.tx_queue.clone();
        let old_tx_pending = self.dev.tx_pending.clone();
        let old_idle = self.dev.idle;
        let old_net_rx_pending = self.dev.net_rx_pending;
        let old_monitor_dirty = self.dev.monitor_dirty_pages.clone();
        let old_record_buffer = self.dev.record_buffer.clone();
        let old_event_buffer = self.dev.event_buffer.clone();
        let old_event_pending = self.dev.event_pending;
        let old_inspect = self.dev.inspect;
        let old_input_sent = self.dev.input_sent;
        let old_timer_armed_at = self.dev.timer_armed_at;

        // Remove any debugger int3s before applying target CPU/device state so
        // a failed debug ioctl cannot leave target registers paired with old RAM.
        // Snapshot the full breakpoint set (including any lifted breakpoint's
        // original instruction bytes) so rollback restores the exact pre-rewind
        // debugger state, including a failing `remove_int3` address and without
        // writing a trap over a previously lifted instruction (#3032).
        let saved_int3s: Vec<u64> = self.int3s.replaced.keys().copied().collect();
        let saved_lifted = self.int3s.lifted;
        let saved_lifted_orig = saved_lifted.and_then(|p| self.int3s.replaced.get(&p).copied());
        let restore_breakpoints = |m: &mut Machine| -> Result<()> {
            let mut first_err: Option<anyhow::Error> = None;
            for &p in &saved_int3s {
                if Some(p) == saved_lifted {
                    if let Some(orig) = saved_lifted_orig {
                        m.int3s.replaced.insert(p, orig);
                    }
                } else if let Err(e) = m.insert_int3(p)
                    && first_err.is_none()
                {
                    first_err = Some(e);
                }
            }
            m.int3s.lifted = saved_lifted;
            if let Err(e) = m.apply_guest_debug()
                && first_err.is_none()
            {
                first_err = Some(e);
            }
            match first_err {
                None => Ok(()),
                Some(e) => Err(e),
            }
        };
        if !saved_int3s.is_empty() {
            for &physical in &saved_int3s {
                if let Err(err) = self.remove_int3(physical) {
                    if let Err(re) = restore_breakpoints(self) {
                        let msg = format!(
                            "{REWIND_ROLLBACK_FAILED_MARKER} while restoring breakpoints: {re:#}"
                        );
                        self.dev.poisoned = Some(msg.clone());
                        return Err(err.context(msg));
                    }
                    return Err(err);
                }
            }
        }

        // Apply vCPU, IRQ chip, and device state BEFORE mutating guest RAM so
        // any hypervisor error leaves RAM completely untouched without copying
        // every overwritten page into a throwaway backup buffer.
        let checkpoint = self
            .checkpoints
            .taken
            .get(&id)
            .expect("checkpoint is live");
        let (
            cpu,
            irqchips,
            devices,
            io,
            switches,
            schedule,
            idle,
            net_rx_pending,
            stop,
            target_keyframe_dirty,
        ) = (
            checkpoint.cpu.clone(),
            checkpoint.irqchips.clone(),
            checkpoint.devices.clone(),
            checkpoint.io.clone(),
            checkpoint.switches.clone(),
            checkpoint.schedule.clone(),
            checkpoint.idle,
            checkpoint.net_rx_pending,
            checkpoint.stop,
            checkpoint.keyframe_dirty_pages.clone(),
        );
        let t_apply = prof.then(std::time::Instant::now);
        if let Err(apply_err) =
            self.apply_state_with_shared(&cpu, &irqchips, &devices, validated_shared)
        {
            let mut rb_err = self.apply_state(&old_cpu, &old_irqchips, &old_devices).err();
            self.dev.stop = old_stop;
            self.dev.tx_queue = old_tx_queue;
            self.dev.tx_pending = old_tx_pending;
            self.dev.idle = old_idle;
            self.dev.net_rx_pending = old_net_rx_pending;
            self.dev.monitor_dirty_pages = old_monitor_dirty;
            self.dev.record_buffer = old_record_buffer;
            self.dev.event_buffer = old_event_buffer;
            self.dev.event_pending = old_event_pending;
            self.dev.inspect = old_inspect;
            self.dev.input_sent = old_input_sent;
            self.dev.timer_armed_at = old_timer_armed_at;
            if !saved_int3s.is_empty()
                && let Err(e) = restore_breakpoints(self)
                && rb_err.is_none()
            {
                rb_err = Some(e);
            }
            return match rb_err {
                None => Err(apply_err),
                Some(re) => {
                    let msg = format!(
                        "{REWIND_ROLLBACK_FAILED_MARKER} (VM CPU/device state is inconsistent): {re:#}"
                    );
                    self.dev.poisoned = Some(msg.clone());
                    Err(apply_err.context(msg))
                }
            };
        }
        if let Some(t) = t_apply {
            crate::profile_stats::add(
                &crate::profile_stats::STATS.rewind_apply_state_ns,
                t.elapsed().as_nanos() as u64,
            );
        }

        // Everything below is infallible: guest RAM, device state, and dirty
        // tracking commit together without any partial failure path.
        let t_copy = prof.then(std::time::Instant::now);
        for &(page, source) in &planned {
            let at = page as usize * PAGE_SIZE;
            if source == Source::Origin && self.is_zero_origin_page(page) {
                self.dev.ram.as_mut_slice()[at..at + PAGE_SIZE].fill(0);
                self.dev.ram.mark_page(page as usize);
                self.dev.keyframe_dirty_pages.insert(page as usize);
                continue;
            }
            let kept = match source {
                Source::Checkpoint(from) => {
                    &self
                        .checkpoints
                        .taken
                        .get(&from)
                        .expect("ancestor checkpoint is live")
                        .pages
                }
                Source::Origin => &self.checkpoints.origin_pages,
            };
            let contents = kept
                .get(page)
                .expect("the page is kept where its source says");
            self.dev.ram.as_mut_slice()[at..at + PAGE_SIZE].copy_from_slice(contents);
            self.dev.ram.mark_page(page as usize);
            self.dev.keyframe_dirty_pages.insert(page as usize);
        }
        if let Some(t) = t_copy {
            crate::profile_stats::add(&crate::profile_stats::STATS.rewind_calls, 1);
            crate::profile_stats::add(&crate::profile_stats::STATS.rewind_pages, rewritten as u64);
            crate::profile_stats::add(
                &crate::profile_stats::STATS.rewind_copy_ns,
                t.elapsed().as_nanos() as u64,
            );
        }

        self.dev.io = io;
        self.dev.switches = switches;
        self.dev.schedule = schedule;
        self.dev.idle = idle;
        self.dev.net_rx_pending = net_rx_pending;
        self.dev.stop = stop;
        self.dev.tx_pending = None;
        self.dev.tx_queue.clear();
        let dax_dirty = std::mem::take(&mut self.dev.monitor_dirty_pages);
        self.dev.keyframe_dirty_pages.extend(dax_dirty);
        self.dev
            .keyframe_dirty_pages
            .union_with(&target_keyframe_dirty);
        self.checkpoints.since.clear();
        self.checkpoints.anchor = Some(id);
        Ok(rewritten)
    }

    /// Anchors a machine's memory origin to a just-captured full keyframe's
    /// non-zero pages (sorted by page index) when no debugger checkpoints are
    /// active, allowing subsequent [`Machine::restore_in_place`] calls to
    /// rewrite only the pages modified since that keyframe.
    pub(crate) fn set_keyframe_origin(&mut self, pages: Vec<(u32, [u8; 32])>) {
        if !self.has_checkpoints() {
            self.origin = Origin::Restored(pages);
            self.checkpoints.since.clear();
            self.cache_restored_origin_pages();
        }
    }

    /// Commits a previously prepared keyframe after all siblings and the page
    /// store have persisted it, clearing the retained dirty-page buffer and
    /// optionally anchoring `origin` (#1199).
    pub(crate) fn commit_prepared_keyframe(&mut self, origin: Option<Vec<(u32, [u8; 32])>>) {
        self.dev.monitor_dirty_pages.clear();
        self.dev.keyframe_dirty_pages.clear();
        if let Some(pages) = origin
            && self.dirty_log == crate::DirtyLog::On
        {
            self.set_keyframe_origin(pages);
        }
    }

    /// Whether [`Machine::restore_in_place`] can roll this machine back without
    /// rebuilding the VM from scratch.
    pub(crate) fn can_restore_in_place(&self) -> bool {
        self.dirty_log == crate::DirtyLog::On && matches!(self.origin, Origin::Restored(_))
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
    /// taken out. Fails on a machine that booted without an anchored keyframe
    /// origin, which has no keyframe memory to compare.
    pub fn restore_in_place(
        &mut self,
        chain: &[&crate::snapshot::Keyframe],
        pages: &(dyn Pages + Sync),
        trace: &[(u64, Vec<u8>)],
    ) -> Result<()> {
        let _ = self.restore_in_place_count(chain, pages, trace)?;
        Ok(())
    }

    /// Returns the unique non-zero page hashes that an in-place restore to
    /// `chain` actually needs to fetch from a [`Pages`] store (strictly
    /// O(dirty pages)), preserving drained dirty pages in `monitor_dirty_pages`
    /// so subsequent delta keyframes remain complete (#1128, #1130).
    pub(crate) fn needed_in_place_hashes(
        &mut self,
        chain: &[&crate::snapshot::Keyframe],
    ) -> Result<Vec<[u8; 32]>> {
        let last = chain.last().context("restoring from no keyframes")?;
        if chain[0].parent.is_some() {
            anyhow::bail!("a keyframe chain must start with a full keyframe");
        }
        if !matches!(self.origin, Origin::Restored(_)) {
            anyhow::bail!("a machine that booted cannot be restored in place");
        }
        self.validate_state(&last.cpu, &last.irqchips, &last.devices)?;
        let _ = self.dirty_pages()?;

        let mut written = self.checkpoints.since.clone();
        for stretch in self.checkpoints.tree.written.values() {
            written.extend(stretch);
        }
        self.dev.keyframe_dirty_pages.extend_pages(&mut written);
        written.extend(self.shared_page());
        written.extend(
            last.devices
                .shared
                .and_then(|s| s.checked_sub(RAM_BASE))
                .map(|off| (off as usize / PAGE_SIZE) as Page),
        );

        let ram_pages = self.dev.ram.len() / PAGE_SIZE;
        let new = crate::snapshot::final_pages(chain.iter().copied(), ram_pages)?;
        let Origin::Restored(old) = &self.origin else {
            unreachable!("checked to be restored above");
        };
        let rewrite = to_rewrite(old, &new, &written);
        let mut seen = std::collections::HashSet::new();
        let mut needed = Vec::new();
        for (_, hash) in rewrite {
            if let Some(h) = hash
                && h != crate::snapshot::ZERO_PAGE
                && seen.insert(h)
            {
                needed.push(h);
            }
        }
        Ok(needed)
    }

    /// Stages an incremental in-place restore reading strictly the O(dirty)
    /// pages that differ between the machine's current origin/dirty set and
    /// `chain`, without mutating guest RAM, CPU state, `origin`, or checkpoints.
    /// Pair with [`Machine::apply_staged_restore_in_place`] to commit.
    pub(crate) fn stage_restore_in_place(
        &mut self,
        chain: &[&crate::snapshot::Keyframe],
        pages: &(dyn Pages + Sync),
        trace: &[(u64, Vec<u8>)],
    ) -> Result<StagedInPlaceRestore> {
        let last = chain.last().context("restoring from no keyframes")?;
        if chain[0].parent.is_some() {
            anyhow::bail!("a keyframe chain must start with a full keyframe");
        }
        if !matches!(self.origin, Origin::Restored(_)) {
            anyhow::bail!("a machine that booted cannot be restored in place");
        }
        self.validate_state(&last.cpu, &last.irqchips, &last.devices)?;
        // Draining the hypervisor dirty log appends into `self.checkpoints.since`
        // and `self.dev.keyframe_dirty_pages`, so if staging fails or is
        // discarded, the next delta keyframe still captures every modified page (#1128).
        let _ = self.dirty_pages()?;

        let mut written = self.checkpoints.since.clone();
        for stretch in self.checkpoints.tree.written.values() {
            written.extend(stretch);
        }
        self.dev.keyframe_dirty_pages.extend_pages(&mut written);
        written.extend(self.shared_page());
        written.extend(
            last.devices
                .shared
                .and_then(|s| s.checked_sub(RAM_BASE))
                .map(|off| (off as usize / PAGE_SIZE) as Page),
        );

        let ram_pages = self.dev.ram.len() / PAGE_SIZE;
        let new = crate::snapshot::final_pages(chain.iter().copied(), ram_pages)?;
        let Origin::Restored(old) = &self.origin else {
            unreachable!("checked to be restored above");
        };
        let rewrite = to_rewrite(old, &new, &written);
        let rewritten = rewrite.len();
        let mut zero_pages: Vec<Page> = Vec::new();
        let mut read_pages_list: Vec<Page> = Vec::new();
        let mut read_work: Vec<(u32, &[u8; 32])> = Vec::new();
        for (page, hash) in &rewrite {
            match hash {
                Some(hash) => {
                    let slot_idx = read_pages_list.len() as u32;
                    read_pages_list.push(*page);
                    read_work.push((slot_idx, hash));
                }
                None => zero_pages.push(*page),
            }
        }
        let mut staged_bytes = vec![0u8; read_pages_list.len() * PAGE_SIZE];
        if !read_work.is_empty() {
            crate::snapshot::read_pages(&mut staged_bytes, &read_work, pages)?;
        }
        // Validate the guest PV interface version against the staged RAM view
        // BEFORE Phase 3 commit so incompatible snapshots fail in Phase 1b (#1151).
        if let Some(shared) = last.devices.shared {
            self.validate_staged_shared_interface(
                shared,
                &read_pages_list,
                &staged_bytes,
                &zero_pages,
            )?;
        }
        let new_origin: Vec<(Page, [u8; 32])> = new.into_iter().map(|(i, h)| (i, *h)).collect();
        Ok(StagedInPlaceRestore {
            zero_pages,
            read_pages: read_pages_list,
            staged_bytes,
            new_origin,
            cpu: last.cpu.clone(),
            irqchips: last.irqchips.clone(),
            devices: last.devices.clone(),
            trace: trace.to_vec(),
            schedule: None,
            rewritten,
        })
    }

    fn validate_staged_shared_interface(
        &self,
        shared: u64,
        read_pages: &[Page],
        staged_bytes: &[u8],
        zero_pages: &[Page],
    ) -> Result<()> {
        let base_off = shared
            .checked_sub(RAM_BASE)
            .and_then(|o| o.checked_add(crate::pv::SHARED_INTERFACE))
            .context("keyframe shared page address is outside guest RAM")?;
        let ram = self.dev.ram.as_slice();
        let end_off = base_off
            .checked_add(4)
            .context("keyframe shared interface offset overflow")?;
        if end_off as usize > ram.len() {
            bail!("keyframe shared interface offset {base_off:#x} exceeds guest RAM");
        }
        let mut ver = [0u8; 4];
        for (i, byte) in ver.iter_mut().enumerate() {
            let off = base_off as usize + i;
            let page = (off / PAGE_SIZE) as Page;
            let in_page = off % PAGE_SIZE;
            if let Ok(slot) = read_pages.binary_search(&page) {
                *byte = staged_bytes[slot * PAGE_SIZE + in_page];
            } else if zero_pages.binary_search(&page).is_ok() {
                *byte = 0;
            } else {
                *byte = ram[off];
            }
        }
        crate::pv::check_interface(u32::from_le_bytes(ver))
    }

    /// Commits a [`StagedInPlaceRestore`] prepared by
    /// [`Machine::stage_restore_in_place`] into live guest RAM and vCPU state,
    /// rolling back overwritten RAM, `origin`, `checkpoints`, CPU/device state,
    /// and transient flags if `apply_state` or `resume_records` fails (#1126,
    /// #1151, #1154). On success, returns `(pages_rewritten, InPlaceRollback)`
    /// so a multi-node cluster restore can still revert this node if a sibling
    /// fails commit.
    pub(crate) fn apply_staged_restore_in_place(
        &mut self,
        staged: StagedInPlaceRestore,
    ) -> Result<(usize, InPlaceRollback)> {
        self.validate_state(&staged.cpu, &staged.irqchips, &staged.devices)?;
        self.complete_pending_exit()?;
        let (old_cpu, old_irqchips, old_devices) = self.state()?;
        let old_io = self.dev.io.clone();
        let old_switches = self.dev.switches.clone();
        let old_schedule = self.dev.schedule.clone();
        let old_idle = self.dev.idle;
        let old_net_rx_pending = self.dev.net_rx_pending;
        let old_stop = self.dev.stop;
        let old_tx_queue = self.dev.tx_queue.clone();
        let old_tx_pending = self.dev.tx_pending.clone();
        let old_monitor_dirty = self.dev.monitor_dirty_pages.clone();
        let old_keyframe_dirty = self.dev.keyframe_dirty_pages.clone();
        let old_record_buffer = self.dev.record_buffer.clone();
        let old_event_buffer = self.dev.event_buffer.clone();
        let old_event_pending = self.dev.event_pending;
        let old_inspect = self.dev.inspect;
        let old_input_sent = self.dev.input_sent;
        let old_virtio_console_pending = self.dev.virtio_console_pending;
        let old_timer_armed_at = self.dev.timer_armed_at;
        let old_cluster_mode = self.dev.cluster_mode;
        let int3s: Vec<u64> = self.int3s.replaced.keys().copied().collect();
        for physical in int3s {
            self.remove_int3(physical)?;
        }

        // Snapshot only the O(dirty) pages about to be overwritten so a
        // hypervisor failure in `apply_state` or a sibling failure in Phase 3
        // rolls back guest RAM cleanly (#1126, #1151).
        let mut saved_zero_bytes = vec![0u8; staged.zero_pages.len() * PAGE_SIZE];
        let mut saved_read_bytes = vec![0u8; staged.read_pages.len() * PAGE_SIZE];
        {
            let ram = self.dev.ram.as_slice();
            for (i, &page) in staged.zero_pages.iter().enumerate() {
                let at = page as usize * PAGE_SIZE;
                saved_zero_bytes[i * PAGE_SIZE..(i + 1) * PAGE_SIZE]
                    .copy_from_slice(&ram[at..at + PAGE_SIZE]);
            }
            for (i, &page) in staged.read_pages.iter().enumerate() {
                let at = page as usize * PAGE_SIZE;
                saved_read_bytes[i * PAGE_SIZE..(i + 1) * PAGE_SIZE]
                    .copy_from_slice(&ram[at..at + PAGE_SIZE]);
            }
        }

        self.dev.monitor_dirty_pages.clear();
        self.dev.keyframe_dirty_pages.clear();
        for &page in &staged.zero_pages {
            self.dev.ram.mark_page(page as usize);
        }
        for &page in &staged.read_pages {
            self.dev.ram.mark_page(page as usize);
        }
        let ram = self.dev.ram.as_mut_slice();
        for &page in &staged.zero_pages {
            let at = page as usize * PAGE_SIZE;
            ram[at..at + PAGE_SIZE].fill(0);
        }
        for (i, &page) in staged.read_pages.iter().enumerate() {
            let at = page as usize * PAGE_SIZE;
            let src = i * PAGE_SIZE;
            ram[at..at + PAGE_SIZE].copy_from_slice(&staged.staged_bytes[src..src + PAGE_SIZE]);
        }

        let old_origin = std::mem::replace(&mut self.origin, Origin::Restored(staged.new_origin));
        let next_id = self.checkpoints.tree.next_id;
        let old_checkpoints = std::mem::take(&mut self.checkpoints);
        self.checkpoints.tree.next_id = next_id;

        let rollback = InPlaceRollback {
            zero_pages: staged.zero_pages,
            saved_zero_bytes,
            read_pages: staged.read_pages,
            saved_read_bytes,
            old_origin,
            old_checkpoints,
            old_cpu,
            old_irqchips,
            old_devices,
            old_io,
            old_switches,
            old_schedule,
            old_idle,
            old_net_rx_pending,
            old_stop,
            old_tx_queue,
            old_tx_pending,
            old_monitor_dirty,
            old_keyframe_dirty,
            old_record_buffer,
            old_event_buffer,
            old_event_pending,
            old_inspect,
            old_input_sent,
            old_virtio_console_pending,
            old_timer_armed_at,
            old_cluster_mode,
        };

        let apply_res = self
            .apply_state(&staged.cpu, &staged.irqchips, &staged.devices)
            .and_then(|()| self.resume_records(&staged.trace, staged.devices.step));
        if let Err(e) = apply_res {
            self.rollback_in_place(rollback);
            return Err(e);
        }
        if let Some(schedule) = staged.schedule {
            self.dev.schedule = schedule;
        }
        self.cache_restored_origin_pages();
        Ok((staged.rewritten, rollback))
    }

    /// Reverts a committed [`StagedInPlaceRestore`] back to the exact pre-call
    /// RAM, CPU, origin, checkpoint tree, and transient device flags (#1151, #1154).
    pub(crate) fn rollback_in_place(&mut self, rb: InPlaceRollback) {
        for &page in &rb.zero_pages {
            self.dev.ram.mark_page(page as usize);
        }
        for &page in &rb.read_pages {
            self.dev.ram.mark_page(page as usize);
        }
        let ram = self.dev.ram.as_mut_slice();
        for (i, &page) in rb.zero_pages.iter().enumerate() {
            let at = page as usize * PAGE_SIZE;
            ram[at..at + PAGE_SIZE]
                .copy_from_slice(&rb.saved_zero_bytes[i * PAGE_SIZE..(i + 1) * PAGE_SIZE]);
        }
        for (i, &page) in rb.read_pages.iter().enumerate() {
            let at = page as usize * PAGE_SIZE;
            ram[at..at + PAGE_SIZE]
                .copy_from_slice(&rb.saved_read_bytes[i * PAGE_SIZE..(i + 1) * PAGE_SIZE]);
        }
        self.origin = rb.old_origin;
        self.checkpoints = rb.old_checkpoints;
        let _ = self.apply_state(&rb.old_cpu, &rb.old_irqchips, &rb.old_devices);
        self.dev.io = rb.old_io;
        self.dev.switches = rb.old_switches;
        self.dev.schedule = rb.old_schedule;
        self.dev.idle = rb.old_idle;
        self.dev.net_rx_pending = rb.old_net_rx_pending;
        self.dev.stop = rb.old_stop;
        self.dev.tx_queue = rb.old_tx_queue;
        self.dev.tx_pending = rb.old_tx_pending;
        self.dev.monitor_dirty_pages = rb.old_monitor_dirty;
        self.dev.keyframe_dirty_pages = rb.old_keyframe_dirty;
        self.dev.record_buffer = rb.old_record_buffer;
        self.dev.event_buffer = rb.old_event_buffer;
        self.dev.event_pending = rb.old_event_pending;
        self.dev.inspect = rb.old_inspect;
        self.dev.input_sent = rb.old_input_sent;
        self.dev.virtio_console_pending = rb.old_virtio_console_pending;
        self.dev.timer_armed_at = rb.old_timer_armed_at;
        self.dev.cluster_mode = rb.old_cluster_mode;
    }

    /// Captures and extracts pure-Rust origin, checkpoint tree, and transient
    /// device state before dropping a macOS local VM during full restore (#1152, #1153).
    #[cfg(target_os = "macos")]
    pub(crate) fn take_local_backup_state(&mut self) -> LocalMachineBackupState {
        if self.dirty_log == crate::DirtyLog::On {
            let _ = self.dirty_pages();
        }
        LocalMachineBackupState {
            origin: std::mem::replace(&mut self.origin, Origin::Boot),
            checkpoints: std::mem::take(&mut self.checkpoints),
            io: self.dev.io.clone(),
            switches: self.dev.switches.clone(),
            schedule: self.dev.schedule.clone(),
            idle: self.dev.idle,
            net_rx_pending: self.dev.net_rx_pending,
            stop: self.dev.stop,
            tx_queue: self.dev.tx_queue.clone(),
            tx_pending: self.dev.tx_pending.clone(),
            monitor_dirty_pages: self.dev.monitor_dirty_pages.clone(),
            keyframe_dirty_pages: self.dev.keyframe_dirty_pages.clone(),
            record_buffer: self.dev.record_buffer.clone(),
            event_buffer: self.dev.event_buffer.clone(),
            event_pending: self.dev.event_pending,
            inspect: self.dev.inspect,
            input_sent: self.dev.input_sent,
            virtio_console_pending: self.dev.virtio_console_pending,
            timer_armed_at: self.dev.timer_armed_at,
            cluster_mode: self.dev.cluster_mode,
        }
    }

    /// Reinstalls a [`LocalMachineBackupState`] onto a VM recreated from a
    /// non-destructive backup snapshot so its original checkpoint tree and
    /// dirty-tracking state remain intact (#1152, #1153).
    #[cfg(target_os = "macos")]
    pub(crate) fn restore_local_backup_state(&mut self, state: LocalMachineBackupState) {
        self.origin = state.origin;
        self.checkpoints = state.checkpoints;
        self.dev.io = state.io;
        self.dev.switches = state.switches;
        self.dev.schedule = state.schedule;
        self.dev.idle = state.idle;
        self.dev.net_rx_pending = state.net_rx_pending;
        self.dev.stop = state.stop;
        self.dev.tx_queue = state.tx_queue;
        self.dev.tx_pending = state.tx_pending;
        self.dev.monitor_dirty_pages = state.monitor_dirty_pages;
        self.dev.keyframe_dirty_pages = state.keyframe_dirty_pages;
        self.dev.record_buffer = state.record_buffer;
        self.dev.event_buffer = state.event_buffer;
        self.dev.event_pending = state.event_pending;
        self.dev.inspect = state.inspect;
        self.dev.input_sent = state.input_sent;
        self.dev.virtio_console_pending = state.virtio_console_pending;
        self.dev.timer_armed_at = state.timer_armed_at;
        self.dev.cluster_mode = state.cluster_mode;
    }

    /// Same as [`Machine::restore_in_place`], returning how many guest pages
    /// were rewritten (read from `pages` or zeroed).
    pub(crate) fn restore_in_place_count(
        &mut self,
        chain: &[&crate::snapshot::Keyframe],
        pages: &(dyn Pages + Sync),
        trace: &[(u64, Vec<u8>)],
    ) -> Result<usize> {
        let staged = self.stage_restore_in_place(chain, pages, trace)?;
        let (rewritten, _rb) = self.apply_staged_restore_in_place(staged)?;
        Ok(rewritten)
    }

    /// Returns true if `page` is known to be all-zeros in the machine's origin
    /// (either absent from a restored keyframe's non-zero page list or never
    /// written by `write_boot_ram`).
    fn is_zero_origin_page(&self, page: Page) -> bool {
        match &self.origin {
            Origin::Restored(hashes) => hashes.binary_search_by_key(&page, |(p, _)| *p).is_err(),
            Origin::Boot => self
                .checkpoints
                .boot_written
                .as_ref()
                .is_none_or(|bits| !crate::memory::Mapping::page_in_bitmap(bits, page as usize)),
        }
    }

    /// Keeps page `page` as the machine's origin had it, once: from the
    /// keyframes it was restored from, read through `pages`, or directly from
    /// the boot spec without allocating a scratch copy of guest RAM.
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
            self.read_boot_page(page, &mut contents)?;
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
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn reads_a_child() -> bool {
    /// The lowest `ptrace_scope` that refuses a process its child.
    const ADMIN_ONLY: u32 = 2;
    let Ok(scope) = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope") else {
        return true;
    };
    scope.trim().parse::<u32>().is_ok_and(|s| s < ADMIN_ONLY)
}

#[cfg(all(test, not(target_os = "linux")))]
pub(crate) fn reads_a_child() -> bool {
    false
}

#[cfg(test)]
mod tests {
    // The checkpoints' bookkeeping on plain page numbers, with no VM: which
    // pages a rewind writes back, and where each one's contents come from.
    use super::*;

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
        let mut ram = crate::memory::Mapping::anonymous(4 * PAGE_SIZE).unwrap();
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

    /// A checkpoint can go once nothing kept depends on it: not while it
    /// is the anchor, nor while a checkpoint over it is kept.
    #[test]
    fn a_checkpoint_goes_once_nothing_kept_is_over_it() {
        let mut tree = Tree::default();
        let root = tree.add(None, pages(&[1]));
        let mid = tree.add(Some(root), pages(&[2]));
        let leaf = tree.add(Some(mid), pages(&[3]));
        assert!(!tree.releasable(leaf, Some(leaf)), "the anchor");
        assert!(!tree.releasable(mid, Some(root)), "under a kept checkpoint");
        assert!(tree.releasable(leaf, Some(root)));
        tree.release(leaf);
        assert!(!tree.releasable(leaf, Some(root)), "released already");
        assert!(tree.releasable(mid, Some(root)));
        tree.release(mid);
        // A rewind from the root to itself writes back nothing the released
        // checkpoints wrote.
        assert_eq!(tree.to_write_back(Some(root), &pages(&[]), root), pages(&[]));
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
        assert_eq!(tree.source_along(&line, 2), Source::Checkpoint(b));
        assert_eq!(tree.source_along(&line, 1), Source::Checkpoint(a));
        assert_eq!(tree.source_along(&line, 3), Source::Origin);
        let line = tree.line(Some(other));
        assert_eq!(tree.source_along(&line, 3), Source::Checkpoint(other));
    }

    #[test]
    fn tree_live_children_and_parked_anchor_folding() {
        let mut tree = Tree::default();
        let a = tree.add(None, pages(&[1]));
        let b = tree.add(Some(a), pages(&[2]));
        let c = tree.add(Some(a), pages(&[4]));
        assert_eq!(tree.live_children.get(&a), Some(&2));
        assert_eq!(tree.live_children.get(&b), Some(&0));
        assert_eq!(tree.live_children.get(&c), Some(&0));
        assert!(!tree.releasable(a, None), "parent still has live children");
        assert!(!tree.releasable(b, Some(b)), "active anchor cannot go");
        assert!(tree.releasable(b, None), "parked anchor leaf can go");

        // Releasing a parked anchor leaf folds its written set into `since`
        // and moves `anchor` to its parent so a later rewind to `c` still
        // writes back the exact same pages.
        let mut since = pages(&[3]);
        let before = tree.to_write_back(Some(b), &since, c);
        since.extend(tree.written[&b].iter().copied());
        let anchor = tree.parents[&b];
        tree.release(b);
        assert_eq!(tree.live_children.get(&a), Some(&1));
        assert!(!tree.parents.contains_key(&b));
        assert!(!tree.written.contains_key(&b));
        assert!(!tree.live_children.contains_key(&b));
        let after = tree.to_write_back(anchor, &since, c);
        assert_eq!(before, after);

        // Releasing the last child makes `a` releasable once not anchored.
        tree.release(c);
        assert_eq!(tree.live_children.get(&a), Some(&0));
        assert_eq!(tree.parents.len(), 1);
        assert!(tree.releasable(a, None));
        assert!(!tree.releasable(a, Some(a)));
    }

    #[test]
    fn sparse_tree_bounds_memory_and_rejects_released_ids() {
        let mut tree = Tree::default();
        let root = tree.add(None, pages(&[1]));
        let mut released = Vec::new();
        for i in 0..500u32 {
            let fork = tree.add(Some(root), pages(&[i + 2]));
            assert!(tree.releasable(fork, Some(root)));
            tree.release(fork);
            released.push(fork);
        }
        assert_eq!(tree.parents.len(), 1);
        assert_eq!(tree.written.len(), 1);
        assert_eq!(tree.live_children.len(), 1);
        assert_eq!(tree.live_children.get(&root), Some(&0));
        for old in released {
            assert!(!tree.releasable(old, Some(root)));
            assert!(!tree.parents.contains_key(&old));
        }
        let next = tree.add(Some(root), pages(&[999]));
        assert!(next.0 > 500, "monotonic id must never reuse released slots");
    }

    #[test]
    fn page_bitmap_tracks_sparse_boundaries_and_clears_in_place() {
        let mut bm = PageBitmap::default();
        assert!(bm.to_vec().is_empty());
        bm.extend([0, 63, 64, 65, 127, 128, 4096, 63, 0]);
        assert_eq!(bm.to_vec(), vec![0, 63, 64, 65, 127, 128, 4096]);
        let mut set = BTreeSet::new();
        bm.extend_pages(&mut set);
        assert_eq!(set, pages(&[0, 63, 64, 65, 127, 128, 4096]));
        bm.clear();
        assert!(bm.to_vec().is_empty());
        bm.insert(5);
        assert_eq!(bm.to_vec(), vec![5]);
    }
}
