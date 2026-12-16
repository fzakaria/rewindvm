//! Runs: executing a machine and keeping what it did.
//!
//! A run is a directory holding `manifest.json`, which says exactly what
//! was run and how it ended, and `trace.bin`, every event with its step.
//! A run's id is the hash of its inputs, so running the same inputs twice
//! lands in the same directory, and replaying a run means running its
//! inputs again and checking the trace comes out the same.

use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rewind_init::Job;
pub use rewind_store::Store;
use rewind_trace::lines::Reached;
use rewind_trace::schedule::{StallMax, Timer};
use rewind_trace::stop::StalledThread;
use rewind_trace::{Event, EventKind, Line, Records, Trace, TraceWriter};
pub use rewind_vmm::LateLimit;
use rewind_vmm::{Config, DirtyLog, Machine, Observer, Outcome, Preemption, Stop};
use serde::{Deserialize, Serialize};

use crate::cpio;
use crate::home::Home;

pub use rewind_trace::manifest::{
    BOOKMARKS, EXECUTING_LOCK, ID_LEN, MANIFEST, MANIFEST_VERSION, Manifest, Network, PEERS,
    Parent, Peer, PeerOf, RunId, RunOutcome, ScheduleSegment, Source, Spec, TRACE, TURNS,
    executing,
};
pub use rewind_trace::verdict::Verdict;

/// The kernel command line every guest boots with. The first two keep the
/// kernel from waiting on hardware time. loglevel=7 sends informational
/// messages to the console, and so into the trace, the segfault report
/// with its instruction pointer among them: a message reaches the console
/// only when its level is below the loglevel. mitigations=off because the
/// guest's processes need no protection from each other, KVM still guards
/// the host, and a kernel that picks mitigations by the CPU's bugs would
/// take different code paths on different hosts; with the fixed CPU model
/// the mitigations it picked more than doubled a build's time.
pub const BASE_CMDLINE: &str =
    "nolapic_timer lpj=1000000 panic=-1 rdinit=/init loglevel=7 mitigations=off";

/// The CPUs the guest tells user space it has unless asked otherwise: the
/// VM's one vCPU.
pub const DEFAULT_CORES: u32 = 1;

/// The most CPUs the guest can tell user space of: its kernel's affinity
/// mask is one 64-bit word.
pub const MAX_CORES: u32 = 64;

/// The guest kernel's command line parameter for the CPU count.
const CORES_PARAM: &str = "rewind.cpus";

/// Nanoseconds of virtual time per exit: about what a system call and a
/// context switch cost on current hardware, which is what an exit stands
/// for.
pub const DEFAULT_QUANTUM: u64 = 5000;

/// The guest's wall clock at boot when nothing else is asked for: the
/// start of the current day, UTC. Builds compare the clock against the
/// timestamps in source tarballs, so it must be later than those, and
/// certificates in test suites expire, so it should not be far later. The
/// value chosen is part of the run's inputs, so a replay uses it again.
pub fn default_epoch() -> u64 {
    const DAY: u64 = 24 * 60 * 60;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs();
    now - now % DAY
}

/// What only the engine does with a spec: hash it into a run id, build
/// the machine it describes, and tell how far two specs run alike.
pub trait SpecExt {
    /// The run's id: the BLAKE3 hash of every input, short enough to type.
    /// Files count by their contents, not their paths, so a run keeps its
    /// id on another machine or after an import moves its inputs.
    fn id(&self) -> RunId;

    /// The 32 bytes the guest kernel seeds its RNG with.
    fn rng_seed(&self) -> [u8; 32];

    /// The kernel's command line: the spec's, then the CPU count.
    fn boot_cmdline(&self) -> String;

    /// The machine config: the base initramfs with the job appended.
    fn config(&self) -> Result<Config>;

    /// The spec of peer `index` (0 is the first peer, machine 1 of the
    /// cluster): this spec's kernel, initramfs, images and CPU, with the
    /// peer's memory and a boot-only job that runs `peer.boot` as PID 1.
    /// The peer's seed comes from the run's seed and the index, so two
    /// peers do not share an RNG seed. A peer has no schedule
    /// perturbation: a replay of a peer gets the frames of the other
    /// machines from the recorded turns, and a schedule that changes when
    /// the peer sends a frame would change what the other machines get.
    /// The network of the peer spec is the peer's VLANs and MAC number in
    /// `network`, with no peers, as its replay gives them to the machine.
    fn peer(&self, index: usize, peer: &Peer, network: &Network) -> Spec;
}

impl SpecExt for Spec {
    fn id(&self) -> RunId {
        let mut inputs = self.clone();
        inputs.image = None;
        for layer in &mut inputs.layers {
            layer.path = PathBuf::new();
        }
        inputs.kernel_debug = None;
        let content =
            |p: &Path| crate::image::hash_file(p).unwrap_or_else(|_| p.display().to_string());
        inputs.kernel = PathBuf::from(content(&self.kernel));
        inputs.initrd = PathBuf::from(content(&self.initrd));
        let bytes = serde_json::to_vec(&inputs).expect("a spec always serializes");
        let hash = blake3::hash(&bytes).to_hex();
        RunId::of_hash(&hash).expect("a BLAKE3 hash in hex is longer than a run id")
    }

    fn rng_seed(&self) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new_derive_key("rewind-vm guest rng seed");
        hasher.update(&self.seed.to_le_bytes());
        *hasher.finalize().as_bytes()
    }

    fn boot_cmdline(&self) -> String {
        format!("{} {CORES_PARAM}={}", self.cmdline, self.cores)
    }

    fn config(&self) -> Result<Config> {
        // Imported recordings can come from a different CPU or boot.
        // An early overflow compensates for skid, never for miscounting.
        if self.preemption == Preemption::FixedV1 {
            let vendor = crate::pmu::Vendor::detect()?;
            if Some(self.clock) != vendor.event().map(rewind_vmm::ClockSource::Branches) {
                bail!("preemption needs the host branch event for {vendor}");
            }
            if vendor.needs_workaround() && !crate::pmu::workaround_known() {
                bail!(crate::pmu::branch_clock_refusal(&vendor));
            }
        }

        if self.job.layers as usize != self.layers.len() {
            bail!(
                "the job mounts {} store layers, and the run has {}",
                self.job.layers,
                self.layers.len()
            );
        }

        // Each store layer is the one the run was recorded with. A layer is
        // the user's file, outside the home, and the run names it by path:
        // a file rebuilt in place since would give the guest other bytes,
        // which a replay or a restored keyframe would read without a word.
        for layer in &self.layers {
            if crate::image::hash_file(&layer.path)? != layer.hash {
                bail!(
                    "store layer {} changed since the run was recorded; put back the layer \
                     the run used, or record the run again",
                    layer.path.display()
                );
            }
        }

        let mut initrd =
            fs::read(&self.initrd).with_context(|| format!("reading {}", self.initrd.display()))?;
        initrd.extend_from_slice(&job_archive(&self.job)?);
        Ok(Config {
            kernel: self.kernel.clone(),
            initrd,
            image: self.image.clone(),
            layers: self.layers.iter().map(|l| l.path.clone()).collect(),
            mem_bytes: self.mem_mib << 20,
            cmdline: self.boot_cmdline(),
            seed: self.rng_seed(),
            epoch: self.epoch,
            quantum: self.quantum,
            schedule: self.schedule(),
            cpu: self.cpu,
            clock: self.clock,
            preemption: self.preemption.clone(),
            extras: self.extras,
        })
    }

    fn peer(&self, index: usize, peer: &Peer, network: &Network) -> Spec {
        let mut hasher = blake3::Hasher::new_derive_key("rewind-vm peer seed");
        hasher.update(&self.seed.to_le_bytes());
        hasher.update(&(index as u64).to_le_bytes());
        let mut seed = [0; 8];
        seed.copy_from_slice(&hasher.finalize().as_bytes()[..8]);
        Spec {
            mem_mib: peer.mem_mib,
            seed: u64::from_le_bytes(seed),
            schedule: 0,
            schedule_from: 0,
            schedule_until: u64::MAX,
            stall_max: StallMax::default(),
            inherited_schedules: Vec::new(),
            reseeds: Vec::new(),
            job: Job {
                argv: Vec::new(),
                boot: Some(peer.boot.clone()),
                files: Vec::new(),
                outputs: Vec::new(),
                ..self.job.clone()
            },
            network: Some(Network {
                vlans: peer.vlans.clone(),
                number: u8::try_from(network.peer_number(index)).ok(),
                peers: Vec::new(),
                latency_ns: network.latency_ns,
            }),
            ..self.clone()
        }
    }
}

/// The per-run archive: the job itself, and any files it brings into
/// /build (Nix's passAsFile attributes).
fn job_archive(job: &Job) -> Result<Vec<u8>> {
    let mut a = cpio::Archive::new();
    a.dir("/rewind", 0o755);
    a.file(
        rewind_init::JOB_PATH,
        0o644,
        &serde_json::to_vec_pretty(job)?,
    );
    Ok(a.finish())
}

/// Where a run starts executing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Start {
    /// At boot.
    Boot,
    /// As a fork of `parent` at `step`: the parent's run up to the step,
    /// from the parent's latest keyframe among the steps the two share.
    Fork { parent: RunId, step: u64 },
    /// At the latest keyframe of this run, by id, among the steps the two
    /// share, without being its fork: the runs `rewind check` makes match
    /// its unperturbed run up to where their schedules start.
    After(RunId),
    /// As [`Start::After`], from a run still executing, as far as that
    /// run had got when it handed off: `rewind check` starts its other
    /// schedules while the unperturbed run goes on.
    Live(Arc<Live>),
}

/// How long a run may take on the host.
#[derive(Clone, Debug)]
pub enum TimeLimit {
    /// As long as it takes.
    None,
    /// Stop it after this much wall-clock time, however far it got. It
    /// then ends as [`Stop::TimedOut`], which is the host's doing: the same
    /// run may finish on a faster host.
    Wall(Duration),
    /// As [`TimeLimit::Wall`], with the time decided after the run
    /// started, by another thread: `rewind check` gives each other run a
    /// multiple of the unperturbed run's time, and starts some of them
    /// before the unperturbed run has finished.
    Late(LateLimit),
}

/// How to execute a run, none of which changes what the run is.
#[derive(Clone, Debug)]
pub struct Execution<'a> {
    pub echo: Echo,
    pub keyframes: Keyframes,
    pub limit: TimeLimit,
    pub store: RestoreStore<'a>,
    /// Where a run that takes keyframes hands the runs that start from it
    /// what they need, once it has it, while it goes on.
    pub handoff: Option<&'a Handoff>,
    /// Where the execution notes its run when it made the run's directory,
    /// rather than finding one there.
    pub created: Option<&'a Created>,
    /// What a run that takes its one keyframe at the job's exit does
    /// there in place of that keyframe.
    pub at_exit: Option<&'a dyn AtExit>,
}

/// What a run does on the machine at the job's exit in place of a keyframe
/// there, such as a copy of a build's outputs, which would otherwise fork
/// the run at that step later. The run puts the machine back after, and
/// goes on to its end as it would have.
pub trait AtExit: std::fmt::Debug + Sync {
    /// Called with the machine paused at `step`, where init reports that
    /// the job exited with `status`. The hook keeps what it found, a
    /// failure included, for its owner to read once the run is recorded:
    /// nothing the hook finds stops the run.
    fn at_exit(&self, machine: &mut Machine, step: u64, status: i32);
}

/// Runs `hook` on `machine`, paused where init reports that the job
/// exited with `status`, in place of a keyframe there. The machine is then
/// put back as the job left it. Pages from before the run come from
/// `store`. A forked child holds the job's pages, thus the checkpoint
/// copies none of them and the run needs no memory for a second copy.
/// A machine in a cluster runs the hook with no horizon, as no peer runs
/// while it does.
fn run_at_exit(machine: &mut Machine, hook: &dyn AtExit, store: &Store, status: i32) -> Result<()> {
    let step = machine.step();
    let (kept, held) = machine.checkpoint_forked()?;

    // A copy takes as much memory again as the job wrote, which a
    // builder may not have, so the build's log says when the run made
    // one.
    if let rewind_vmm::checkpoint::Held::Copied(why) = &held {
        eprintln!(
            "rewind: copying the job's pages at its exit, since no child process could hold \
             them: {why:#}"
        );
    }
    machine.end_replay();
    hook.at_exit(machine, step, status);
    machine.rewind(kept, &crate::keyframes::ReadPages(store))?;
    Ok(())
}

/// The runs whose directories executions made, rather than found already
/// there: `rewind check` deletes the runs of a batch it drops, and only
/// those it made. A run's id is the hash of its inputs, so a run the batch
/// executed may be one recorded before, which stays.
#[derive(Debug, Default)]
pub struct Created(std::sync::Mutex<Vec<RunId>>);

impl Created {
    pub fn new() -> Created {
        Created::default()
    }

    fn note(&self, id: &RunId) {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(id.clone());
    }

    /// The runs noted, in the order their directories were made.
    pub fn ids(&self) -> Vec<RunId> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// Where a run that takes keyframes sends the runs that start from it a
/// [`Live`] of itself, once it has passed the step they start perturbing
/// at: the step init reports the job's start at, or `from`, whichever is
/// later. A run that never reaches that step, or takes no keyframes,
/// sends nothing.
#[derive(Debug)]
pub struct Handoff {
    from: u64,
    to: mpsc::Sender<Arc<Live>>,
}

impl Handoff {
    pub fn new(from: u64, to: mpsc::Sender<Arc<Live>>) -> Handoff {
        Handoff { from, to }
    }
}

/// A run still executing, as the runs that start from it read it: its
/// manifest and directory, the step init reported the job's start at,
/// and the step it had reached, `past`. Every keyframe the run took
/// before `past` is listed, its pages durable, and `records` holds its
/// trace before `past`.
#[derive(Debug, PartialEq, Eq)]
pub struct Live {
    manifest: Manifest,
    dir: PathBuf,
    job_start: u64,
    past: u64,
    records: Arc<Vec<(u64, Vec<u8>)>>,
}

impl Live {
    pub fn id(&self) -> &RunId {
        &self.manifest.id
    }

    /// The step init reported the job's start at.
    pub fn job_start(&self) -> u64 {
        self.job_start
    }
}

/// The step a run writes the batch of context switches pending at step
/// `at` in: the first step of the next window.
fn switches_written_by(at: u64) -> u64 {
    const WINDOW: u64 = rewind_trace::switches::WINDOW;
    at.saturating_add(WINDOW - at % WINDOW)
}

/// The first step a run covers its forks at: forks that share its steps
/// through `through` and start from its keyframe at `base`, or from boot
/// without one. See [`live_covers`].
fn handoff_step(through: u64, base: Option<u64>) -> u64 {
    let past_shared = through.saturating_add(1);
    match base {
        Some(base) => past_shared.max(switches_written_by(base).saturating_add(1)),
        None => past_shared,
    }
}

/// Whether a run still executing at step `past` covers a fork that shares
/// its steps up to `through` and starts from its keyframe at `base`: the
/// run has listed every keyframe up to `through`, and recorded the batch
/// of switches pending at `base`.
fn live_covers(base: u64, through: u64, past: u64) -> bool {
    through < past && switches_written_by(base) < past
}

/// The page store a run reads the keyframe it starts from out of.
#[derive(Clone, Copy, Debug)]
pub enum RestoreStore<'a> {
    /// A store of the run's own, opened for the restore. A restore from a
    /// keyframe past the store's sorted segments reads the index's
    /// unsorted tail, up to a million entries, into a map the store holds:
    /// 160 ms and 49 MiB on this project's laptop.
    Own,
    /// A store already open, which the runs `rewind check` starts at once
    /// share: a restore only reads pages, which a store does from any
    /// number of threads. A run that takes keyframes still opens a store
    /// of its own to write them.
    Shared(&'a Store),
    /// Workers in one batch can also share their private recovery
    /// pages when their contents match.
    Batch(&'a Store, &'a rewind_vmm::checkpoint::RetryPool),
}

/// Whether a run takes keyframes as it executes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keyframes {
    /// Take them, so any step can be reached quickly later.
    Take,
    /// Skip them: the run is only being compared. Running the same spec
    /// again with [`Keyframes::Take`] adds them, since it is the same run.
    Skip,
    /// Take one only, of every page, where init reports the job's exit:
    /// the run is only being compared, by files it left that are read
    /// there afterwards, as `rewind check`'s junit and script properties
    /// read them. Reading them then restores that keyframe instead of
    /// replaying the run from boot.
    AtExit,
}

/// What happens to the guest's output while a run executes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Echo {
    /// Program output goes to the terminal as it arrives.
    Output,
    /// Nothing is printed.
    Quiet,
    /// No program output, but a status line on standard error with the
    /// step reached and the time taken, for a terminal that would
    /// otherwise show nothing while a long run executes.
    Progress,
}

/// How often the status line is drawn again, at most.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

/// What a terminal is sent to go back to the start of the line and clear
/// it, so the status line is drawn over itself and then taken away.
pub const CLEAR_LINE: &str = "\r\x1b[K";

/// The status line of an execution with `Echo::Progress`.
struct ProgressLine {
    started: Instant,
    drawn: Option<Instant>,
}

impl ProgressLine {
    fn new(started: Instant) -> ProgressLine {
        ProgressLine {
            started,
            drawn: None,
        }
    }

    /// The line to draw at `step` and `now`, or None when one was drawn
    /// less than PROGRESS_EVERY ago.
    fn at(&mut self, step: u64, now: Instant) -> Option<String> {
        if self
            .drawn
            .is_some_and(|drawn| now.duration_since(drawn) < PROGRESS_EVERY)
        {
            return None;
        }
        self.drawn = Some(now);
        let taken = now.duration_since(self.started).as_secs();
        Some(format!("rewind: step {step}, {taken}s"))
    }
}

/// Passes a replay's records on to `inner` and compares each with the
/// next record the run made, keeping the step of the first that differs:
/// a record with other bytes, at another step, or that the run never made.
/// A replay that went another way reaches its step in a different machine.
/// A record the run made and the replay did not is found once the replay
/// is where it got to ([`Checked::never_made`]).
struct Checked<'a> {
    inner: &'a mut dyn Observer,
    made: std::vec::IntoIter<(u64, Vec<u8>)>,
    differs_at: Option<u64>,
}

impl<'a> Checked<'a> {
    /// Checks against `made`, the run's records from where the replay
    /// starts.
    fn new(inner: &'a mut dyn Observer, made: Vec<(u64, Vec<u8>)>) -> Checked<'a> {
        Checked {
            inner,
            made: made.into_iter(),
            differs_at: None,
        }
    }

    /// The step of the first record the run made at or before `through`
    /// that the replay has not made, when the replay has made every record
    /// of the steps through `through` it will make: a run whose replay left
    /// one out went another way there. None when `through` names no step.
    fn never_made(&self, through: Option<u64>) -> Option<u64> {
        let (next, _) = self.made.as_slice().first()?;
        through.is_some_and(|t| *next <= t).then_some(*next)
    }
}

/// Retry a late overflow from the recording's most recent stop, the
/// last compared replay keyframe, or the original starting state.
/// The VMM reports skid before emitting anything for the missed step.
/// Replay the prefix silently so the observer sees each record once.
pub(crate) fn replay_to(
    machine: &mut Machine,
    until: Option<u64>,
    obs: &mut dyn Observer,
    mut restart: impl FnMut() -> Result<Machine>,
) -> Result<Outcome> {
    let mut result = machine.run_once(until, obs);
    let mut delivered = 0;
    let mut restarted = false;
    while let Err(error) = &result {
        let Some(skid) = error.downcast_ref::<rewind_vmm::Skid>() else {
            break;
        };

        // Even the silent prefix can overshoot an earlier interrupt.
        delivered = delivered.max(skid.step - 1);
        // Only widen the timer that missed. An early wakeup for every
        // interrupt in the silent prefix makes long restarts expensive.
        if !machine.recover_preemption(skid)? {
            let mut next = restart()?;
            next.retry_fixed_preemption(machine, skid)?;
            *machine = next;
            restarted = true;
        }
        result = machine.run_once(Some(delivered), &mut rewind_vmm::Ignore);
        if result.is_err() {
            continue;
        }
        if machine.step() != delivered {
            bail!(
                "retrying preemption after step {delivered} stopped at step {}",
                machine.step()
            );
        }
        machine.advance_preemption_point()?;
        result = machine.run_once(until, obs);
    }

    // Retain the recorder's rolling point. A replay from the caller's
    // restart closure only needs the extra copy during the retry loop.
    if restarted {
        machine.discard_preemption_point();
    }
    result
}

/// Without intermediate keyframes, use the same guest work intervals
/// to refresh the one point kept in memory for a late interrupt.
fn record_to_exit(
    machine: &mut Machine,
    obs: &mut dyn Observer,
    mut restart: impl FnMut() -> Result<Machine>,
) -> Result<Outcome> {
    use crate::keyframes::{Progress, Spacing};
    if machine.config().preemption != Preemption::FixedV1 {
        return replay_to(machine, None, obs, restart);
    }

    let mut spacing = Spacing::default();
    loop {
        let from = Progress::of(machine);
        let until = spacing.next_stop(from.step);
        let outcome = replay_to(machine, Some(until), obs, &mut restart)?;
        if !matches!(outcome, Outcome::Paused) || obs.stop() {
            return Ok(outcome);
        }
        spacing.ran(from, Progress::of(machine));
        if spacing.due() {
            machine.keep_preemption_point(None)?;
            spacing.kept();
        }
    }
}

/// Where a replay toward a step of a run got to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arrival {
    /// At the step.
    Reached,
    /// Paused short of the step, which only its observer asks for.
    Cancelled,
    /// Short of the step for good: its machine stopped there.
    StoppedShort,
}

impl Arrival {
    /// How a replay toward step `target` that ended as `outcome` with its
    /// machine at step `at` arrived.
    fn of(outcome: Outcome, at: u64, target: u64) -> Arrival {
        if at == target {
            return Arrival::Reached;
        }
        match outcome {
            Outcome::Paused | Outcome::Interrupted => Arrival::Cancelled,
            Outcome::Stopped(_) | Outcome::Debug(_) => Arrival::StoppedShort,
        }
    }
}

impl Observer for Checked<'_> {
    fn record(&mut self, step: u64, record: &[u8]) {
        self.inner.record(step, record);
        if self.differs_at.is_some() {
            return;
        }
        match self.made.next() {
            Some((made_step, made)) if made_step == step && made == record => {}
            _ => self.differs_at = Some(step),
        }
    }

    fn serial(&mut self, step: u64, byte: u8) {
        self.inner.serial(step, byte);
    }

    /// A replay that went another way stops there: what it does after is
    /// not the run's, and running on to the step asked for would only
    /// delay saying so.
    fn stop(&self) -> bool {
        self.differs_at.is_some() || self.inner.stop()
    }
}

/// Collects the trace as it arrives and echoes output if asked.
struct Recorder<'a> {
    trace: TraceWriter<fs::File>,
    echo: Echo,
    progress: ProgressLine,
    status: Option<i32>,
    /// Finds init's marks among the events.
    init_marks: rewind_trace::InitMarks,
    error: Option<anyhow::Error>,
    /// Whether the machine pauses once init reports the job's exit.
    pause_at_exit: bool,
    /// The hook to run where a machine in a cluster pauses at the job's
    /// exit, inside its turn, and the home with the store of the pages
    /// from before the run.
    exit_hook: Option<(&'a dyn AtExit, &'a Home)>,
    /// A handoff still to come, and what the recorder keeps for it.
    handing: Option<Handing<'a>>,
    /// The machine's cluster turns, in a run with a network: a replay
    /// gives them back to the machine in place of its peers.
    turns: Vec<rewind_vmm::TurnRecord>,
}

/// What a recorder keeps for a handoff still to come: the trace's records
/// so far, the step init reported the job's start at once it has, and the
/// step of the last record.
struct Handing<'a> {
    to: &'a Handoff,
    records: Vec<(u64, Vec<u8>)>,
    job_start: Option<u64>,
    last_step: u64,
    /// The step to hand off at, once the run has passed the step its
    /// forks start perturbing at and knows the keyframe they start from.
    at: Option<u64>,
}

impl<'a> Handing<'a> {
    fn new(to: &'a Handoff) -> Handing<'a> {
        Handing {
            to,
            records: Vec::new(),
            job_start: None,
            last_step: 0,
            at: None,
        }
    }

    /// The last step the forks share with the run, once the job has
    /// started: the step before the later of the job's start and `from`.
    fn through(&self) -> Option<u64> {
        let start = self.job_start?.max(self.to.from);
        Some(start.saturating_sub(1))
    }
}

impl Recorder<'_> {
    /// Whether the machine has passed init's report of the job's exit,
    /// where it pauses for a keyframe there.
    fn exit_due(&self) -> bool {
        self.pause_at_exit && self.status.is_some()
    }

    /// Whether the machine, at step `at`, has passed the last step the
    /// forks share with the run, with no step to hand off at yet: every
    /// keyframe they may start from is taken by then.
    fn aim_due(&self, at: u64) -> bool {
        self.handing
            .as_ref()
            .is_some_and(|h| h.at.is_none() && h.through().is_some_and(|through| at > through))
    }

    /// The step the machine pauses at for the handoff: the step to hand
    /// off at, once known, or the step after the last the forks share,
    /// once the job has started. The trace's records reach the recorder in
    /// batches, so the step of the last record lags the machine's.
    fn pause_at(&self) -> Option<u64> {
        let handing = self.handing.as_ref()?;
        handing
            .at
            .or_else(|| handing.through().map(|t| t.saturating_add(1)))
    }

    /// Sets the step to hand off at from the steps of every keyframe the
    /// run has taken, once the machine has passed the steps the forks
    /// share with the run.
    fn aim_handoff(&mut self, keyframes: &[u64]) {
        let Some(handing) = &mut self.handing else {
            return;
        };
        let Some(through) = handing.through() else {
            return;
        };
        let base = fork_base(keyframes, through, None);
        handing.at = Some(handoff_step(through, base));
    }

    /// Whether the machine, at step `at`, has reached the step it hands
    /// off at.
    fn handoff_due(&self, at: u64) -> bool {
        self.handing
            .as_ref()
            .is_some_and(|h| h.at.is_some_and(|handoff| at >= handoff))
    }

    /// Sends the handoff a [`Live`] of the run in `dir`, which `manifest`
    /// describes, with its machine at step `past`; once only. The caller
    /// has listed every keyframe the run took and made it durable.
    fn hand_off(&mut self, manifest: &Manifest, dir: &Path, past: u64) {
        let Some(handing) = self.handing.take() else {
            return;
        };
        let Some(job_start) = handing.job_start else {
            return;
        };
        let mut records = handing.records;
        records.retain(|(step, _)| *step < past);
        let live = Live {
            manifest: manifest.clone(),
            dir: dir.to_path_buf(),
            job_start,
            past,
            records: Arc::new(records),
        };

        // A search that has stopped listening has no use for the run.
        let _ = handing.to.to.send(Arc::new(live));
    }
}

impl Observer for Recorder<'_> {
    fn record(&mut self, step: u64, record: &[u8]) {
        if let Err(e) = self.trace.record(step, record) {
            self.error.get_or_insert(e.into());
        }
        if let Some(handing) = &mut self.handing {
            handing.records.push((step, record.to_vec()));
            handing.last_step = step;
        }
        if self.echo == Echo::Progress
            && let Some(line) = self.progress.at(step, Instant::now())
        {
            eprint!("{CLEAR_LINE}{line}");
        }
        let Ok(event) = Event::decode(step, record) else {
            return;
        };
        match &event.kind {
            EventKind::Output { fd, bytes } if self.echo == Echo::Output => {
                use std::io::Write;
                let _ = match fd {
                    2 => std::io::stderr().write_all(bytes),
                    _ => std::io::stdout().write_all(bytes),
                };
            }
            EventKind::Mark { .. } => match self.init_marks.mark(&event) {
                Some(rewind_init::Mark::Exit { status }) => self.status = Some(status),
                Some(rewind_init::Mark::Start) => {
                    if let Some(handing) = &mut self.handing {
                        handing.job_start.get_or_insert(step);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    /// The machine stops at init's report of the job's exit, when asked
    /// to, and at init's report of the job's start, when the forks to hand
    /// off to share no step after it.
    fn stop(&self) -> bool {
        let last_step = self.handing.as_ref().map_or(0, |h| h.last_step);
        self.exit_due() || self.aim_due(last_step)
    }

    /// A machine in a cluster pauses at the job's exit inside its turn:
    /// the hook runs there, and the turn goes on.
    fn paused(&mut self, machine: &mut Machine) -> Result<()> {
        if !self.exit_due() {
            return Ok(());
        }
        self.pause_at_exit = false;
        let Some((hook, home)) = self.exit_hook.take() else {
            return Ok(());
        };
        let status = self
            .status
            .expect("an exit is due only once init reports it");
        let store = Store::open(&home.store())?;
        run_at_exit(machine, hook, &store, status)
    }

    fn turn(&mut self, step: u64, horizon: Option<u64>, frames: &[rewind_vmm::cluster::Frame]) {
        push_turn(
            &mut self.turns,
            rewind_vmm::TurnRecord {
                step,
                horizon,
                frames: frames.to_vec(),
            },
        );
    }
}

/// At which of a run's keyframes a replay compares the whole machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompareMachine {
    /// At every keyframe after where the replay starts.
    Every,
    /// Only at the last: the replay takes no capture before it, so it
    /// runs as the recording would have without keyframes, which shows
    /// that taking them changes nothing the guest sees.
    Last,
    /// Nowhere: only the events and records are compared.
    Never,
}

/// A replay of a run, as [`Run::replay_machine`] made it.
#[derive(Debug)]
pub struct Replayed {
    /// The step of the keyframe it started from, or None from boot.
    pub keyframe: Option<u64>,
    /// The run's events from where the replay started, and the replay's.
    pub original: Trace,
    pub again: Trace,
    /// Where the replay first differed from the run, events or read and
    /// write records; None when it made the same records.
    pub divergence: Option<rewind_trace::Divergence>,
    /// What comparing the whole machine at the run's keyframes found.
    pub machine: crate::state::Compared,
}

fn write_manifest(home: &Home, dir: &Path, manifest: &Manifest) -> Result<()> {
    crate::image::write_atomic(&dir.join(MANIFEST), &serde_json::to_vec_pretty(manifest)?)?;
    crate::run_index::note(home, dir)
}

/// A trace an execution writes beside the run's recorded one. The new
/// trace takes the recording's place only through `keep`, once the
/// execution has finished; dropped before then, as when the execution
/// fails, it is removed and the recording stays as it was.
struct NewTrace {
    path: PathBuf,
    tmp: PathBuf,
    kept: bool,
}

impl NewTrace {
    /// A new trace for the run in `dir`, and the file to write it to. The
    /// caller holds the run's executing lock, so a new trace already here
    /// is one an execution that was killed left, and goes.
    fn create(dir: &Path) -> Result<(NewTrace, fs::File)> {
        let path = dir.join(TRACE);
        for entry in fs::read_dir(dir)? {
            let left = entry?.path();
            if crate::image::is_temp_beside(&path, &left) {
                fs::remove_file(&left)?;
            }
        }

        let tmp = crate::image::temp_beside(&path);
        let file = fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        let new = NewTrace {
            path,
            tmp,
            kept: false,
        };
        Ok((new, file))
    }

    /// Where the new trace is until it is kept.
    fn tmp(&self) -> &Path {
        &self.tmp
    }

    /// Puts the new trace in the recording's place.
    fn keep(mut self) -> Result<()> {
        fs::rename(&self.tmp, &self.path)
            .with_context(|| format!("renaming {} into place", self.tmp.display()))?;
        self.kept = true;
        Ok(())
    }
}

impl Drop for NewTrace {
    fn drop(&mut self) {
        if !self.kept {
            let _ = fs::remove_file(&self.tmp);
        }
    }
}

/// What a replay's trace is named after in the run's directory, before
/// `temp_beside` makes the name its own.
const REPLAY_TRACE: &str = "replay.bin";

/// The file in a run's directory that says a replay found the run's
/// machine different from its recording at a keyframe.
const MACHINE_DIFFERS: &str = "machine-differs.json";

/// What [`MACHINE_DIFFERS`] holds: the step of the keyframe that differed,
/// and of the last one before it that matched.
#[derive(Debug, Serialize, Deserialize)]
struct MachineMark {
    step: u64,
    matched: Option<u64>,
}

/// A trace a replay writes to compare with the recording. Each replay
/// gets its own file, so replays of one run can run at once, and the
/// file is removed when the replay drops it, whether it finished or
/// failed.
struct ReplayTrace {
    path: PathBuf,
}

impl ReplayTrace {
    /// A new replay trace in the run directory `dir`, and the file to
    /// write it to.
    fn create(dir: &Path) -> Result<(ReplayTrace, fs::File)> {
        let path = crate::image::temp_beside(&dir.join(REPLAY_TRACE));
        let file =
            fs::File::create(&path).with_context(|| format!("creating {}", path.display()))?;
        Ok((ReplayTrace { path }, file))
    }

    /// Where the replay's trace is.
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ReplayTrace {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// The recording an execution kept the keyframes of: its trace's hash and
/// the build of rewind that recorded it.
struct Kept<'a> {
    hash: &'a str,
    recorded_by: &'a str,
}

/// Whether a new execution of run `id` by the build `this_build`, its
/// trace hashed `new`, may replace the run's recording. An execution that
/// kept an earlier one's keyframes may replace it only with the same
/// trace: those keyframes are of the earlier execution, and seeking with
/// them in another trace goes another way. A different trace from the
/// build that made the recording means the run is not deterministic on
/// this host; from another build, the run or the builds may be the cause.
fn replaces(id: &RunId, kept: Option<Kept>, new: &str, this_build: &str) -> Result<()> {
    let Some(kept) = kept else {
        return Ok(());
    };
    if kept.hash == new {
        return Ok(());
    }
    let cause = another_way_cause(kept.recorded_by, this_build);
    let next = match Builds::of(kept.recorded_by, this_build) {
        Builds::Same => another_way_next(id, kept.recorded_by, this_build),
        Builds::Other => "Remove the run to record it with this build".to_string(),
    };
    bail!(
        "executing run {id}'s inputs again made a different trace than its recording: \
         {cause}. The recording and its keyframes stay as they were. {next}"
    )
}

/// Whether a new execution of a run keeps the keyframes of the recording
/// that ended as `previous`, and so must make the same trace. A recording
/// stopped at its wall-clock limit does not bind it: where it stopped was
/// the host's doing, and this execution may go further. Its keyframes are
/// of the same steps this one makes, and this one's land beside them.
fn keeps_recording(previous: Option<&RunOutcome>) -> bool {
    previous.is_some_and(|p| p.stop.timeout().is_none())
}

/// How long taking a run's executing lock waits out a hold before refusing.
/// A process spawned while the lock is held keeps a copy of it until it
/// starts its program, a moment after the holder gave it up; an execution
/// holds it far longer, and is still refused.
const LOCK_PATIENCE: Duration = Duration::from_millis(250);
const LOCK_RETRY: Duration = Duration::from_millis(1);

/// Takes `dir`'s executing lock, held until the file is dropped. Refused
/// while another execution of the same run holds it.
pub(crate) fn lock_executing(dir: &Path) -> Result<fs::File> {
    let path = dir.join(EXECUTING_LOCK);
    let file =
        rewind_store::open_lock(&path).with_context(|| format!("creating {}", path.display()))?;
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) if start.elapsed() < LOCK_PATIENCE => {
                std::thread::sleep(LOCK_RETRY);
            }
            Err(fs::TryLockError::WouldBlock) => bail!(
                "run {} is executing in another process",
                dir.file_name().unwrap_or_default().to_string_lossy()
            ),
            Err(fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", path.display()));
            }
        }
    }
}

/// Refuses to register a fork whose parent is gone: a removal took the
/// parent after the fork's machine was built from its keyframes. A run
/// with no parent registers whatever is there.
fn parent_present(home: &Home, manifest: &Manifest) -> Result<()> {
    let Some(parent) = &manifest.parent else {
        return Ok(());
    };
    if home.runs().join(&parent.run).is_dir() {
        return Ok(());
    }
    bail!(
        "run {}, which this fork is forked from, has been removed",
        parent.run
    )
}

/// Whether bringing a machine to a step of a run keeps a keyframe there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    /// Keep one when the keyframe restored is far enough back, for a fork
    /// that looks inside the run, which is often followed by more forks
    /// at the same step or near it.
    Keyframe,
    Nothing,
}

/// What the next keyframe a replay keeps is a delta from: the keyframe
/// the machine was restored from or last kept, or boot when None; the
/// memory that keyframe holds; and the page store, open from the restore
/// or the first keyframe kept until the replay is done.
struct Base {
    step: Option<u64>,
    /// Memory as of that keyframe, built from the machine's restored
    /// pages the first time a keyframe is kept: a table of every page,
    /// which most forks never need.
    memory: Option<crate::keyframes::Memory>,
    store: Option<Store>,
}

/// A run on disk.
#[derive(Debug)]
pub struct Run {
    pub dir: PathBuf,
    pub manifest: Manifest,
    /// The trace file's records and the trace decoded from them, read the
    /// first time either is asked for. A Run is opened on a finished run,
    /// or made when its execution has finished writing the file, so this
    /// process never sees the file change; another process executing the
    /// run meanwhile is seen as of the first read.
    records: OnceLock<Vec<(u64, Vec<u8>)>>,
    trace: OnceLock<Trace>,
}

impl Run {
    pub fn open(dir: &Path) -> Result<Run> {
        let path = dir.join(MANIFEST);

        // A manifest that does not read is, most often, one another build
        // of rewind wrote, in another format or with other fields.
        let manifest = Manifest::parse(
            &fs::read(&path).with_context(|| format!("reading {}", path.display()))?,
        )
        .with_context(|| {
            format!(
                "run {} was recorded by another build of rewind, and this one cannot read \
                 its manifest; record it again with this build to replay it",
                dir.display()
            )
        })?;
        Ok(Run {
            dir: dir.to_path_buf(),
            manifest,
            records: OnceLock::new(),
            trace: OnceLock::new(),
        })
    }

    /// The run's last step: where the machine stopped, for a finished run,
    /// else its last event.
    pub fn last_step(&self) -> Result<u64> {
        match &self.manifest.outcome {
            Some(o) => Ok(o.step),
            None => Ok(self.trace()?.last_step()),
        }
    }

    /// `step`, when the run reached it. A step past the end is refused
    /// rather than taken as the end: a fork there would be the run again.
    pub fn check_step(&self, step: u64) -> Result<u64> {
        self.check_step_by(step, self.last_step()?)
    }

    /// `step`, when a run whose last step is `last` reached it.
    fn check_step_by(&self, step: u64, last: u64) -> Result<u64> {
        if step > last {
            bail!(
                "run {} ends at step {last}, so step {step} is past its end",
                self.manifest.id
            );
        }
        Ok(step)
    }

    /// Whether a process is executing this run now. A run with no outcome
    /// that is not executing was interrupted.
    pub fn executing(&self) -> bool {
        executing(&self.dir)
    }

    /// The run's trace, read once.
    pub fn trace(&self) -> Result<&Trace> {
        if let Some(trace) = self.trace.get() {
            return Ok(trace);
        }
        let path = self.dir.join(TRACE);
        let trace = Trace::decode(self.records()?)
            .with_context(|| format!("reading {}", path.display()))?;
        Ok(self.trace.get_or_init(|| trace))
    }

    /// Hands `emit` the run's output lines that are complete by the step
    /// `until`, or with none all of them, each as soon as the trace
    /// file's records complete it ([`rewind_trace::lines::read`]). The
    /// file is read only as far as the first event past `until`, and
    /// neither its records nor the lines are kept: a long run's first
    /// lines cost reading its first records, and a whole log takes the
    /// memory of one line at a time. A step past the run's end is
    /// refused, as [`Run::check_step`] refuses it.
    pub fn output_lines(&self, until: Option<u64>, emit: &mut impl FnMut(Line)) -> Result<()> {
        // A finished run's manifest has its last step, so a step past
        // the end is refused before anything is read.
        let finished = self.manifest.outcome.as_ref();
        if let (Some(step), Some(outcome)) = (until, finished) {
            self.check_step_by(step, outcome.step)?;
        }

        let path = self.dir.join(TRACE);
        let mut read = || -> std::io::Result<Reached> {
            let file = BufReader::new(fs::File::open(&path)?);
            rewind_trace::lines::read(Records::new(file)?, until.unwrap_or(u64::MAX), emit)
        };
        let reached = read().with_context(|| format!("reading {}", path.display()))?;

        // An unfinished run ends at its last event, which only the end
        // of its records gives. An event past the step proves the run
        // reached the step without the rest being read.
        if finished.is_some() {
            return Ok(());
        }
        if let (Some(step), Reached::End(last)) = (until, reached) {
            self.check_step_by(step, last)?;
        }
        Ok(())
    }

    /// The step process `pid`'s memory began at by `step`: its last exec
    /// by then, else the step it was forked on. Before then its memory was
    /// another program's, so a search back for who wrote it stops there.
    pub fn process_began(&self, pid: u32, step: u64) -> Result<u64> {
        let process = self
            .trace()?
            .process_at(pid, step)
            .filter(|p| p.start <= step)
            .with_context(|| format!("the run has no process {pid} by step {step}"))?;
        Ok(process.memory_began(step))
    }

    /// The run's read and write records, decoded from its trace. A run
    /// whose guest kernel buffered none, as every run recorded before
    /// rewind made them, has an empty log.
    pub fn io(&self) -> Result<rewind_trace::io_records::IoLog> {
        let path = self.dir.join(TRACE);
        rewind_trace::io_records::decode(self.records()?)
            .with_context(|| format!("reading the read and write records of {}", path.display()))
    }

    /// The run's records as the guest wrote them, each with its step,
    /// read once.
    pub fn records(&self) -> Result<&[(u64, Vec<u8>)]> {
        if let Some(records) = self.records.get() {
            return Ok(records);
        }
        let path = self.dir.join(TRACE);
        let records =
            rewind_trace::records(&path).with_context(|| format!("reading {}", path.display()))?;
        Ok(self.records.get_or_init(|| records))
    }

    /// Executes a spec, writing the run into the home's runs directory. A
    /// fork of a run on this machine starts from the parent's latest
    /// keyframe in the steps the two share, and reads the parent's
    /// keyframes for those steps instead of taking its own. A run started
    /// after another starts the same way without being its fork.
    pub fn execute(
        home: &Home,
        name: String,
        source: Source,
        spec: Spec,
        start: Start,
        how: Execution,
    ) -> Result<Run> {
        let (parent, start_from) = match start {
            Start::Boot => (None, StartFrom::Parent),
            Start::Fork { parent, step } => (Some(Parent { run: parent, step }), StartFrom::Parent),
            Start::After(run) => (None, StartFrom::Recorded(run)),
            Start::Live(live) => (None, StartFrom::Live(live)),
        };
        let manifest = Manifest {
            version: MANIFEST_VERSION,
            id: spec.id(),
            name,
            created: now(),
            source,
            spec,
            parent,
            shared_keyframes: None,
            outcome: None,
            verdict: Verdict::Unfinished,
            trace_hash: None,
            first_difference: None,
            recorded_by: crate::VERSION.to_string(),
            peer_of: None,
        };
        Run::execute_manifest(home, manifest, &start_from, how)
    }

    /// Executes the run `manifest` describes, filling in how it ended,
    /// starting from `start_from`'s keyframes or else its parent's.
    fn execute_manifest(
        home: &Home,
        mut manifest: Manifest,
        start_from: &StartFrom,
        how: Execution,
    ) -> Result<Run> {
        let Execution {
            echo,
            keyframes,
            limit,
            store: restore_store,
            handoff,
            created,
            at_exit,
        } = how;
        let dir = home.runs().join(&manifest.id);
        if manifest.peer_of.is_some() {
            bail!("a peer of a run executes only with its run");
        }

        // A run with a network takes no keyframes and starts from no other
        // run's: a keyframe or a restore holds only this machine, not its
        // peers, and a pause to take a keyframe would end a cluster turn at
        // a step where a replay of the turns does not pause.
        let network = manifest.spec.network.clone();
        let cluster_hook = at_exit.filter(|_| network.is_some() && keyframes == Keyframes::AtExit);
        let keyframes = match network {
            Some(_) => Keyframes::Skip,
            None => keyframes,
        };

        // The machine is built before anything of the run is written: a
        // run whose config does not read, or whose machine this host
        // cannot boot or restore, as when it lacks the recorded CPU model
        // or a keyframe's pages, never started, and leaves no directory to
        // be listed as interrupted. Building reads only the spec, the run
        // it starts from and the page store, none of which the run's
        // executing lock guards, so a second execution of the same run is
        // still refused below, only after building its machine.
        let start = Instant::now();
        let config = manifest.spec.config()?;
        let shortcut = Shortcut::find(home, &manifest, start_from).filter(|_| network.is_none());

        // A run that shares its start with its parent is restored at the
        // parent's keyframe, and replays the parent's events up to there
        // into its trace further down. The restored machine's read and
        // write records and switches go on from the parent's trace at
        // that step.
        // A store a restore opened of its own stays open until this
        // execution knows whether it takes keyframes.
        // Ask for the log when taking keyframes, or when a hook at the
        // exit needs it to put the machine back. Fixed preemption enables
        // the log in the VMM even when skipping keyframes.
        let dirty_log = match keyframes {
            Keyframes::Take | Keyframes::AtExit => DirtyLog::On,
            Keyframes::Skip if cluster_hook.is_some() => DirtyLog::On,
            Keyframes::Skip => DirtyLog::Off,
        };
        // A late overflow in the inherited prefix needs the same starting
        // state and wall-clock deadline as the first attempt.
        let launch = |own: &mut Option<Store>| -> Result<Machine> {
            let mut machine = match &shortcut {
                Some(s) => {
                    let read = match restore_store {
                        RestoreStore::Shared(shared) | RestoreStore::Batch(shared, _) => shared,
                        RestoreStore::Own => own.insert(Store::open(&home.store())?),
                    };
                    Machine::restore(
                        &config,
                        &s.chain,
                        &crate::keyframes::ReadPages(read),
                        &s.records,
                        dirty_log,
                    )?
                }
                None => Machine::boot(&config, dirty_log)?,
            };
            if let RestoreStore::Batch(_, pool) = restore_store {
                machine.share_retry_pages(pool);
            }
            match limit.clone() {
                TimeLimit::None => {}
                TimeLimit::Wall(limit) => machine.set_deadline(Some(start + limit)),
                TimeLimit::Late(limit) => machine.set_late_deadline(start, limit),
            }
            Ok(machine)
        };
        let mut store = None;
        let mut machine = launch(&mut store)?;
        let restart = || launch(&mut None);

        // The run is registered, its directory, its executing lock and its
        // manifest, with the runs held, so a removal lists it or finds it
        // not yet there, never a directory with no manifest naming its
        // parent. A parent a removal took meanwhile is seen here.
        let registering = home.registering()?;
        parent_present(home, &manifest)?;
        if make_run_dir(&dir)? == RunDir::Made
            && let Some(created) = created
        {
            created.note(&manifest.id);
        }
        let _executing = lock_executing(&dir)?;

        // Keyframes a finished earlier execution of the same run took as
        // it executed stay, since other runs may read them, and this
        // execution takes none. Unreadable ones, from an older format, are
        // replaced. Ones left by an execution that never finished, or kept
        // where something looked inside the run, are as good as new ones,
        // which land beside them.
        let previous = Run::open(&dir).ok();
        let own = crate::keyframes::own_state(&dir);
        let keep = keyframes == Keyframes::Take
            && own == crate::keyframes::Own::Readable
            && crate::keyframes::taken(&dir)
            && keeps_recording(previous.as_ref().and_then(|p| p.manifest.outcome.as_ref()));
        if own == crate::keyframes::Own::Unreadable {
            fs::remove_dir_all(dir.join(crate::keyframes::DIR))?;
        }

        // A finished earlier execution's recording, trace and manifest,
        // stays in place until this execution finishes and replaces it. When
        // this one keeps that one's keyframes, its trace must hash the same.
        let recorded = previous
            .as_ref()
            .is_some_and(|p| p.manifest.outcome.is_some());
        let kept_by = previous.as_ref().filter(|_| keep).and_then(|p| {
            Some((
                p.manifest.trace_hash.clone()?,
                p.manifest.recorded_by.clone(),
            ))
        });

        // A run that takes no keyframes of its own replays from boot, so it
        // reads none of another run's either: starting from them only made
        // this execution shorter, and removing that run takes nothing from
        // this one.
        let keyframes = if keep {
            manifest.shared_keyframes = previous.and_then(|p| p.manifest.shared_keyframes);
            Keyframes::Skip
        } else {
            manifest.shared_keyframes = shortcut
                .as_ref()
                .filter(|_| keyframes == Keyframes::Take)
                .map(|s| s.shared.clone());
            keyframes
        };

        // A run that takes no keyframes needed the store only to restore,
        // so the store closes now.
        if keyframes != Keyframes::Take {
            store = None;
        }

        // A run executing for the first time, or again after an execution
        // that never finished, is listed while it executes, with no outcome
        // and no verdict yet. A run with a recording goes on showing that
        // recording.
        manifest.outcome = None;
        manifest.verdict = Verdict::Unfinished;
        manifest.trace_hash = None;
        if !recorded {
            write_manifest(home, &dir, &manifest)?;
        }
        drop(registering);

        // A run that keeps an earlier execution's keyframes takes none,
        // so it hands off nothing: the runs that start from it read those
        // keyframes once it has finished.
        let (new_trace, trace_file) = NewTrace::create(&dir)?;
        let mut recorder = Recorder {
            init_marks: Default::default(),
            trace: TraceWriter::new(trace_file),
            echo,
            progress: ProgressLine::new(start),
            status: None,
            error: None,
            pause_at_exit: false,
            exit_hook: None,
            handing: handoff
                .filter(|_| keyframes == Keyframes::Take)
                .map(Handing::new),
            turns: Vec::new(),
        };

        // A run restored at its parent's keyframe begins its trace with
        // the parent's records up to the keyframe.
        if let Some(s) = &shortcut {
            for (step, record) in &s.records[..s.prefix] {
                recorder.record(*step, record);
            }
        }

        let mut peers = Vec::new();
        let outcome = match (&network, keyframes) {
            (Some(net), _) => {
                // The hook runs at the job's exit inside node 0's turn, as
                // a pause there would end the turn where a replay of the
                // turns does not.
                if let Some(hook) = cluster_hook {
                    recorder.pause_at_exit = true;
                    recorder.exit_hook = Some((hook, home));
                }
                let (node, outcome, ran) =
                    run_cluster(&manifest.spec, net, machine, &mut recorder, &dir)?;
                machine = node;
                peers = ran;
                outcome
            }
            (None, Keyframes::Take) => {
                let store = match &mut store {
                    Some(s) => s,
                    None => store.insert(Store::open(&home.store())?),
                };
                let mut parent = shortcut.as_ref().map(|s| s.base);
                let mut memory = shortcut
                    .as_ref()
                    .map(|s| crate::keyframes::Memory::of(&s.chain, machine.ram_pages()))
                    .transpose()?
                    .unwrap_or_else(|| crate::keyframes::Memory::new(machine.ram_pages()));

                // A keyframe at the last shared step goes to the run that
                // owns it, where every fork made at this step finds it, and
                // this run's own keyframes hold only what it wrote after.
                // The owner's recording did not take the keyframe, so the
                // owner keeps it beside its own and exports it only with
                // the runs that part from it there.
                if let Some(s) = shortcut.as_ref().filter(|s| s.base < s.shared.through)
                    && let Outcome::Paused =
                        replay_to(&mut machine, Some(s.shared.through), &mut recorder, restart)?
                {
                    let mut kf =
                        machine.keyframe(&mut crate::keyframes::StorePages(store), parent)?;
                    machine.keep_preemption_point(Some(&kf))?;
                    memory.trim(kf.parent, &mut kf.pages)?;

                    // The pages first, durably, then the keyframe naming
                    // them.
                    store.sync()?;
                    if crate::keyframes::keep(&s.owner, &kf).is_err() {
                        crate::keyframes::save(&dir, &kf)?;
                    }
                    parent = Some(kf.step);
                }

                // Keyframes spaced by the guest's work, and one more where
                // init reports the job's exit, so a replay compares the
                // whole machine after the job ran even when the job was too
                // short for a second keyframe by its work. A run whose job
                // exited before the shared step has passed its exit.
                let mut taking = crate::keyframes::Taking::new(&dir, parent, memory)?;
                recorder.pause_at_exit = recorder.status.is_none();
                let pause_at = recorder.pause_at();
                let mut outcome = crate::keyframes::run_with_keyframes(
                    &mut machine,
                    &mut recorder,
                    &dir,
                    store,
                    &mut taking,
                    pause_at,
                    restart,
                )?;
                while let Outcome::Paused = outcome {
                    let exit = recorder.exit_due();
                    let aim = recorder.aim_due(machine.step());
                    if !exit && !aim && !recorder.handoff_due(machine.step()) {
                        break;
                    }

                    // The keyframe where init reports the job's exit.
                    if exit {
                        recorder.pause_at_exit = false;
                        if taking.parent != Some(machine.step()) {
                            taking.take(&mut machine, &dir, store)?;
                        }
                    }

                    // Past the steps the runs that start from this one
                    // share with it, every keyframe they may start from is
                    // taken: listed, they say where to hand off.
                    if aim {
                        taking.flush(store)?;
                        let listed = crate::keyframes::Layers::open(
                            &dir,
                            manifest.shared_keyframes.as_ref(),
                        )?;
                        recorder.aim_handoff(&listed.steps());
                    }

                    // The runs that start from this one, once every
                    // keyframe they may start from is listed and durable,
                    // and the switches pending at the one they start from
                    // are recorded.
                    if recorder.handoff_due(machine.step()) {
                        taking.flush(store)?;
                        recorder.hand_off(&manifest, &dir, machine.step());
                    }
                    let pause_at = recorder.pause_at();
                    outcome = crate::keyframes::run_with_keyframes(
                        &mut machine,
                        &mut recorder,
                        &dir,
                        store,
                        &mut taking,
                        pause_at,
                        restart,
                    )?;
                }

                // The last keyframes, and the marker only once every one
                // of them is listed.
                taking.flush(store)?;
                crate::keyframes::mark_taken(&dir)?;
                outcome
            }
            (None, Keyframes::Skip) => record_to_exit(&mut machine, &mut recorder, restart)?,

            // To the step where init reports the job's exit, a keyframe
            // there holding every page, or the run's hook there in its place,
            // and on to the end as the run would have gone. A run that stops
            // first takes none.
            (None, Keyframes::AtExit) => {
                recorder.pause_at_exit = true;
                match record_to_exit(&mut machine, &mut recorder, restart)? {
                    Outcome::Paused => {
                        recorder.pause_at_exit = false;
                        // Both the hook's checkpoint and the final keyframe
                        // clear the dirty log. Align recovery with that stop.
                        machine.keep_preemption_point(None)?;
                        let store = match &mut store {
                            Some(s) => s,
                            None => store.insert(Store::open(&home.store())?),
                        };
                        if let Some(hook) = at_exit {
                            let status = recorder
                                .status
                                .expect("a run pauses at the exit only once init reports it");
                            run_at_exit(&mut machine, hook, store, status)?;
                        } else {
                            let kf =
                                machine.keyframe(&mut crate::keyframes::StorePages(store), None)?;

                            // The pages first, durably, then the keyframe
                            // naming them.
                            store.sync()?;
                            crate::keyframes::save(&dir, &kf)?;
                        }
                        replay_to(&mut machine, None, &mut recorder, restart)?
                    }
                    stopped => stopped,
                }
            }
        };

        let wall = start.elapsed();
        if echo == Echo::Progress {
            eprint!("{CLEAR_LINE}");
        }
        if let Some(e) = recorder.error {
            return Err(e.context("writing the trace"));
        }
        let trace = recorder.trace.finish()?;
        if rewind_store::durable() {
            trace.sync_all()?;
        }

        // The turns of a run with a network, which a replay of the run
        // gives back to the machine in place of its peers.
        if network.is_some() {
            crate::image::write_atomic(&dir.join(TURNS), &encode_turns(&recorder.turns)?)?;
        }

        // How the machine stopped, with the thread a run computing in user
        // space stopped in, read from the VM's kernel while the machine is
        // here.
        let outcome = RunOutcome {
            stop: stop_of(outcome, &manifest.spec.kernel, || thread_on_cpu(&machine))?,
            step: machine.step(),
            virtual_ns: machine.now(),
            status: recorder.status,
            wall_ms: wall.as_millis() as u64,
        };

        // The run is judged here, once, over the trace it made: every
        // reader takes the verdict from the manifest.
        let ours = Trace::read(new_trace.tmp())?;
        manifest.verdict = Verdict::judge(
            &outcome.stop,
            outcome.status,
            &manifest.spec.job.outputs,
            &ours,
        );
        let wall_ms = outcome.wall_ms;
        manifest.outcome = Some(outcome);

        // The peers, each a run of its own beside this one, before this
        // run is finished: a finished run has its peers.
        for (i, peer) in peers.into_iter().enumerate() {
            finish_peer(&manifest, i, peer, wall_ms)?;
        }

        // The new trace replaces the recording, if it may.
        let trace_hash = crate::image::hash_file(new_trace.tmp())?;
        let kept = kept_by
            .as_ref()
            .map(|(hash, recorded_by)| Kept { hash, recorded_by });
        replaces(&manifest.id, kept, &trace_hash, crate::VERSION)?;
        new_trace.keep()?;

        // What a replay found of the recording this one replaces is not
        // this one's.
        if !keep {
            let _ = fs::remove_file(dir.join(MACHINE_DIFFERS));
        }
        manifest.trace_hash = Some(trace_hash);

        // Where a fork parts from its parent, while the parent is here to
        // compare with; otherwise what an earlier execution found stays.
        if let Some(parent) = manifest
            .parent
            .as_ref()
            .and_then(|p| Run::open(&home.runs().join(&p.run)).ok())
        {
            manifest.first_difference = parent.trace()?.divergence(&ours).map(|d| d.right_step);
        }
        write_manifest(home, &dir, &manifest)?;
        Ok(Run {
            dir,
            manifest,
            records: OnceLock::new(),
            trace: OnceLock::new(),
        })
    }

    /// Runs the same inputs again and compares traces, events first and
    /// then read and write records. None when the new trace is identical,
    /// which is the claim every run makes.
    pub fn replay(&self) -> Result<Option<rewind_trace::Divergence>> {
        let original = self.trace()?;
        let (tmp, file) = ReplayTrace::create(&self.dir)?;
        let mut recorder = Recorder {
            init_marks: Default::default(),
            trace: TraceWriter::new(file),
            echo: Echo::Quiet,
            progress: ProgressLine::new(Instant::now()),
            status: None,
            error: None,
            pause_at_exit: false,
            exit_hook: None,
            handing: None,
            turns: Vec::new(),
        };
        let boot = || self.boot();
        let mut machine = boot()?;
        replay_to(&mut machine, self.replay_end(), &mut recorder, boot)?;
        self.end_replay(&mut machine, &mut recorder);
        recorder.trace.finish()?;
        let records = rewind_trace::records(tmp.path())?;
        let again = Trace::decode(&records)?;
        Ok(original
            .divergence(&again)
            .or_else(|| rewind_trace::io_records::divergence(self.records().ok()?, &records)))
    }

    /// The step a replay of the run stops at: the step its recording
    /// stopped at when something outside the guest stopped it, its
    /// wall-clock limit or the end of its network, since the guest went on
    /// only in the replay and the recording has nothing past that step to
    /// compare. None for a run whose guest stopped by itself.
    fn replay_end(&self) -> Option<u64> {
        self.manifest
            .outcome
            .as_ref()
            .filter(|o| o.stop.stopped_outside())
            .map(|o| o.step)
    }

    /// Ends the trace of a replay as the recording's ended, when `machine`
    /// is paused at the step where the wall-clock limit stopped the
    /// recording: the recording wrote its pending context switches there,
    /// and the replay's guest, which did not stop, has not written the
    /// replay's. A replay whose guest stopped by itself has ended its own
    /// trace.
    fn end_replay(&self, machine: &mut Machine, obs: &mut dyn Observer) {
        if self.replay_end() != Some(machine.step()) {
            return;
        }
        machine.finish_switches(obs);
    }

    /// Where the run's keyframes are, its own and the ones it shares.
    pub fn keyframes(&self) -> Result<crate::keyframes::Layers> {
        crate::keyframes::Layers::open(&self.dir, self.manifest.shared_keyframes.as_ref())
    }

    /// Whether the run has keyframes to seek from.
    pub fn has_keyframes(&self) -> bool {
        self.keyframes().is_ok_and(|k| !k.steps().is_empty())
    }

    /// Executes this run's spec again, taking keyframes, unless it has
    /// keyframes of its own already. The run is the same, so its trace and
    /// manifest come out as they were. A run that timed out gets as long as
    /// it had, and may stop at another step.
    pub fn add_keyframes(&self, home: &Home) -> Result<Run> {
        // A run that took readable keyframes as it executed has them
        // already, and executing it again would keep those and take none.
        // One with keyframes only where something looked inside it, as
        // `rewind check`'s runs have where their job exited, executes
        // again and takes the rest.
        if crate::keyframes::taken(&self.dir)
            && crate::keyframes::own_state(&self.dir) == crate::keyframes::Own::Readable
        {
            return Run::open(&self.dir);
        }

        let limit = match &self.manifest.outcome {
            Some(o) if o.stop.timeout().is_some() => {
                TimeLimit::Wall(Duration::from_millis(o.wall_ms))
            }
            _ => TimeLimit::None,
        };
        let manifest = Manifest {
            created: now(),
            recorded_by: crate::VERSION.to_string(),
            peer_of: None,
            ..self.manifest.clone()
        };
        let how = Execution {
            echo: Echo::Quiet,
            keyframes: Keyframes::Take,
            limit,
            store: RestoreStore::Own,
            handoff: None,
            created: None,
            at_exit: None,
        };
        Run::execute_manifest(home, manifest, &StartFrom::Parent, how)
    }

    /// Whether the exit that made `step` armed the guest's timer, which
    /// the trace does not say: a schedule's late timer at that step changes
    /// the run only if it did. The run is brought to the step before and
    /// made to take that one exit, so the monitor sees it.
    pub fn armed_timer_at(&self, home: &Home, step: u64) -> Result<Timer> {
        let before = step.saturating_sub(1);
        let mut machine = self.machine_at(home, before, Keep::Nothing, &mut rewind_vmm::Ignore)?;
        machine.run(Some(step), &mut rewind_vmm::Ignore)?;
        Ok(if machine.timer_armed_at() == Some(step) {
            Timer::Armed
        } else {
            Timer::NotArmed
        })
    }

    /// What held the CPU over the steps `from..=to`, a slice per stretch
    /// one task held, from the run's context switches, each of which the
    /// guest kernel recorded as a step of its own, with a task renamed at
    /// its execs. A window past the run's end stops there. Nothing is
    /// replayed.
    pub fn threads_through(&self, from: u64, to: u64) -> Result<Vec<crate::threads::Slice>> {
        if from > to {
            bail!("the window starts at step {from}, after its end at step {to}");
        }
        let to = to.min(self.last_step()?);
        let trace = self.trace()?;
        if trace.switches.is_empty() {
            bail!(
                "run {} was recorded by a guest kernel that did not record context switches; \
                 record it again with this rewind",
                self.manifest.id
            );
        }
        let execs = rewind_trace::slices::execs(&trace.events);
        Ok(crate::threads::held_over(&trace.switches, &execs, from, to))
    }

    /// The error for a replay of this run that made a record other than
    /// the run's at step `differs`.
    fn went_another_way(&self, differs: u64) -> anyhow::Error {
        WentAnotherWay::new(&self.manifest.id, differs, &self.manifest.recorded_by).into()
    }

    /// Puts `machine`, restored from this run's keyframes, at the run's
    /// keyframe at `step`, in place (see [`Machine::restore_in_place`]),
    /// with keyframes read through `loaded` and pages from `store`. Much
    /// cheaper than a new machine there when the two keyframes are near.
    pub fn restore_in_place(
        &self,
        machine: &mut Machine,
        step: u64,
        store: &Store,
        loaded: &mut crate::keyframes::Loaded,
    ) -> Result<()> {
        let layers = self.keyframes()?;
        let chain = layers.chain_loaded(step, loaded)?;
        machine.restore_in_place(&chain, &crate::keyframes::ReadPages(store), self.records()?)
    }

    /// The last step whose records a replay paused at `step` has made in
    /// full, None when that is no step. A triple fault and the wall-clock
    /// limit end a run after its last step without a step of their own,
    /// and so does a stall: the monitor decides a guest idle for good on
    /// the way back into it, after the idle exit. What the trace takes
    /// then, its pending context switches among them, is written at the
    /// last step, where a paused replay has not ended.
    fn made_by(&self, step: u64) -> Option<u64> {
        use rewind_trace::stop::Stop as Stopped;
        let ended_between_steps_at = self
            .manifest
            .outcome
            .as_ref()
            .filter(|o| {
                matches!(
                    o.stop,
                    Stopped::TripleFault | Stopped::TimedOut(_) | Stopped::Idle
                )
            })
            .map(|o| o.step);
        if ended_between_steps_at == Some(step) {
            return step.checked_sub(1);
        }
        Some(step)
    }

    /// Boots the run's machine to replay the run from its start. A run
    /// with a network also gets its NICs and the recorded turns of its
    /// cluster (see [`replay_network`]).
    pub fn boot(&self) -> Result<Machine> {
        let mut machine = Machine::boot(&self.manifest.spec.config()?, DirtyLog::On)?;
        replay_network(&mut machine, &self.dir, &self.manifest.spec)?;
        Ok(machine)
    }

    /// A machine at `step` of this run: the latest keyframe at or before
    /// it, restored, and run forward to the step. Events on the way go to
    /// `obs`, and a replay `obs` stops on the way gives the machine where
    /// it got to. A replay that ends before the step any other way is an
    /// error, as is one that left out a record the run made on the way.
    /// With `Keep::Keyframe`, keyframes are kept on the way, each
    /// after [`crate::keyframes::KEEP_EVERY`] of the guest's work, so a
    /// later look anywhere on the stretch replays little of it, and one at
    /// the step when the last one is far enough back (see
    /// [`crate::keyframes::worth_keeping`]), so the next fork there
    /// restores it instead of replaying.
    pub fn machine_at(
        &self,
        home: &Home,
        step: u64,
        keep: Keep,
        obs: &mut dyn Observer,
    ) -> Result<Machine> {
        let config = self.manifest.spec.config()?;
        let keyframes = self.keyframes()?;
        // A run with a network replays from boot only: the machine takes
        // the turns of the cluster from boot, and a keyframe does not hold
        // the horizon of the turn it is in.
        let keep = match self.manifest.spec.network {
            Some(_) => Keep::Nothing,
            None => keep,
        };
        let from = keyframes.steps().into_iter().rfind(|s| *s <= step);

        // The store stays open until a kept keyframe's pages are written
        // and the keyframe names them: `rewind gc` refuses while it is.
        let (mut machine, mut base) = match from {
            Some(kf) => {
                let store = Store::open(&home.store())?;
                let chain = keyframes.chain(kf)?;
                let machine = Machine::restore(
                    &config,
                    &chain,
                    &crate::keyframes::ReadPages(&store),
                    self.records()?,
                    DirtyLog::On,
                )?;
                let base = Base {
                    step: Some(kf),
                    memory: None,
                    store: Some(store),
                };
                (machine, base)
            }
            None => {
                let machine = self.boot()?;
                let base = Base {
                    step: None,
                    memory: Some(crate::keyframes::Memory::new(machine.ram_pages())),
                    store: None,
                };
                (machine, base)
            }
        };

        // On the way to the step, the replay must make the records the run
        // made after where it starts. One that differs means this build of
        // rewind runs the inputs another way than the build that recorded
        // them, and the machine at the step is not the run's.
        let made: Vec<(u64, Vec<u8>)> = self
            .records()?
            .iter()
            .filter(|(s, _)| from.is_none_or(|kf| *s > kf))
            .cloned()
            .collect();
        let mut checked = Checked::new(obs, made);

        // To the step in stretches, saying how far the replay got after
        // each, and keeping a keyframe at the end of one when enough
        // replay has passed since the last, when asked to.
        let mut pace = crate::keyframes::Pace::default();
        let mut reports = crate::progress::Reports::start(
            crate::progress::listener().map(|l| l.as_ref()),
            self.manifest.id.as_str(),
            (machine.step(), step),
            Instant::now(),
        );
        let outcome = loop {
            let at = crate::keyframes::Progress::of(&machine);
            let stop = pace.next_stop(at.step, step);
            let outcome = replay_to(&mut machine, Some(stop), &mut checked, || {
                match (base.step, &base.store) {
                    (Some(kf), Some(store)) => Machine::restore(
                        &config,
                        &keyframes.chain(kf)?,
                        &crate::keyframes::ReadPages(store),
                        self.records()?,
                        DirtyLog::On,
                    ),
                    _ => self.boot(),
                }
            })?;
            pace.ran(at, crate::keyframes::Progress::of(&machine));
            if let Some(differs) = checked.differs_at {
                return Err(self.went_another_way(differs));
            }
            let paused = matches!(outcome, Outcome::Paused) && machine.step() == stop;
            if !paused || stop == step {
                reports.ended(machine.step(), Instant::now());
                break outcome;
            }
            reports.reached(stop, Instant::now());
            if keep == Keep::Keyframe
                && pace.keep_at(stop, step)
                && self.keep_keyframe(home, &mut machine, &mut base)?
            {
                pace.kept();
            }
        };

        // A replay stopped between two instructions is at no step.
        if let Outcome::Interrupted = outcome {
            bail!(
                "replaying run {} to step {step} was interrupted at step {}",
                self.manifest.id,
                machine.step()
            );
        }

        // Every record the run made through the step the replay got to
        // must have come: one left out means the replay went another way,
        // as one that differs does.
        if let Some(left_out) = checked.never_made(self.made_by(machine.step())) {
            return Err(self.went_another_way(left_out));
        }

        // A machine that stopped before the step is not the machine asked
        // for: the step is past the run's end, or the replay ended where
        // the recording went on.
        if Arrival::of(outcome, machine.step(), step) == Arrival::StoppedShort {
            self.check_step(step)?;
            return Err(self.went_another_way(machine.step()));
        }

        // A keyframe at the step, when asked for, the machine got there,
        // and the keyframe it started from or last kept, or boot, is far
        // enough back.
        if keep == Keep::Nothing {
            return Ok(machine);
        }
        let reached = matches!(outcome, Outcome::Paused) && machine.step() == step;
        let last = base.step.map_or(Vec::new(), |s| vec![s]);
        if reached && crate::keyframes::worth_keeping(&last, step) {
            self.keep_keyframe(home, &mut machine, &mut base)?;
        }
        Ok(machine)
    }

    /// Saves a keyframe of `machine`, at a step of this run it reached
    /// from the keyframe `base` names, or from boot, among the kept
    /// keyframes of the run that owns the step, where every fork made
    /// there finds it (see [`crate::keyframes::Layers::owner`]) and no
    /// export of the run carries it (see [`crate::keyframes::KEPT`]). Its pages are the ones
    /// written since that keyframe, or from boot every non-zero page, put
    /// in the page store, which `base` opens if it has not yet. True when
    /// the keyframe was kept, and `base` then names it.
    ///
    /// The owner's executing lock is held meanwhile, so `rewind gc`, which
    /// refuses while a run is executing, does not collect the pages
    /// between their writing and the keyframe that names them, and two
    /// forks at nearby steps do not both keep one. Nothing is kept while
    /// another process holds the lock, executing the run or keeping a
    /// keyframe of its own, when a keyframe near the step appeared since
    /// this fork chose where to start, or when the owner cannot read the
    /// keyframe `base` names (see
    /// [`crate::keyframes::Layers::owner_reads`]). The machine's dirty log
    /// is read only for a keyframe that is kept, so the next delta from
    /// `base` still holds every page written since.
    ///
    /// A keyframe added to a run changes no fork's restored state. A fork
    /// sees a run's keyframes only up to the last step the two share,
    /// where the runs are the same machine, and each keyframe names the
    /// step of its parent, so the chains of keyframes already written
    /// resolve as before. Only the step a fork near the new keyframe
    /// replays from moves, as it does when an execution keeps the
    /// keyframe at the step where it parts from its parent.
    fn keep_keyframe(&self, home: &Home, machine: &mut Machine, base: &mut Base) -> Result<bool> {
        let step = machine.step();
        let layers = self.keyframes()?;
        let owner = layers.owner(step).to_path_buf();
        let Ok(_executing) = lock_executing(&owner) else {
            return Ok(false);
        };
        if !crate::keyframes::worth_keeping(&layers.steps(), step)
            || !layers.owner_reads(step, base.step)
        {
            return Ok(false);
        }

        // The pages first, durably, then the keyframe naming them.
        let store = match &mut base.store {
            Some(store) => store,
            None => base.store.insert(Store::open(&home.store())?),
        };
        let memory = match &mut base.memory {
            Some(memory) => memory,
            None => base.memory.insert(crate::keyframes::Memory::from_pages(
                machine.restored_pages().unwrap_or(&[]),
                machine.ram_pages(),
            )?),
        };
        let mut kf = machine.keyframe(&mut crate::keyframes::StorePages(store), base.step)?;
        memory.trim(kf.parent, &mut kf.pages)?;
        store.sync()?;
        crate::keyframes::keep(&owner, &kf)
            .with_context(|| format!("keeping a keyframe at step {step} in {}", owner.display()))?;
        base.step = Some(step);
        Ok(true)
    }

    /// The records the run made after `step`, with their steps: what a
    /// fork at `step` should make again.
    pub fn records_after(&self, step: u64) -> Result<Vec<(u64, Vec<u8>)>> {
        let records = self.records()?;
        let after = records.partition_point(|(s, _)| *s <= step);
        Ok(records[after..].to_vec())
    }

    /// Runs the same inputs again, from boot or from the keyframe at or
    /// before `from`, to where the recording ended, and compares: the
    /// events and read and write records with the run's, and at each
    /// keyframe of the run after the start the whole machine with the
    /// keyframe's (see [`crate::state`]). The claim every run and every
    /// keyframe makes is that both come out the same.
    pub fn replay_machine(
        &self,
        home: &Home,
        from: Option<u64>,
        compare: CompareMachine,
    ) -> Result<Replayed> {
        let original = self.trace()?;
        let layers = self.keyframes()?;
        let steps = layers.steps();
        let start = match from {
            None => None,
            Some(step) => Some(
                steps
                    .iter()
                    .copied()
                    .rfind(|s| *s <= step)
                    .context("the run has no keyframe at or before that step")?,
            ),
        };
        let (tmp, file) = ReplayTrace::create(&self.dir)?;
        let mut recorder = Recorder {
            init_marks: Default::default(),
            trace: TraceWriter::new(file),
            echo: Echo::Quiet,
            progress: ProgressLine::new(Instant::now()),
            status: None,
            error: None,
            pause_at_exit: false,
            exit_hook: None,
            handing: None,
            turns: Vec::new(),
        };
        let restart = |from| match from {
            Some(kf) => self.machine_at(home, kf, Keep::Nothing, &mut rewind_vmm::Ignore),
            None => self.boot(),
        };
        let mut machine = restart(start)?;

        // To each keyframe after the start, comparing the machine there,
        // then to the end. The recording's pages are read from the store
        // to show the bytes that differ, when it still has them.
        let store = Store::open(&home.store()).ok();
        let system_map =
            fs::read_to_string(self.manifest.spec.kernel.with_file_name(SYSTEM_MAP)).ok();
        let mut watch = crate::state::Watch::new(
            &layers,
            store.as_ref(),
            system_map,
            start,
            machine.ram_pages(),
        )?;
        let after: Vec<u64> = steps
            .iter()
            .copied()
            .filter(|s| start.is_none_or(|kf| *s > kf))
            .collect();
        let at = match compare {
            CompareMachine::Every => after,
            CompareMachine::Last => after.last().copied().into_iter().collect(),
            CompareMachine::Never => Vec::new(),
        };
        let mut base = start;
        for step in at {
            let outcome = replay_to(&mut machine, Some(step), &mut recorder, || restart(base))?;
            if !matches!(outcome, Outcome::Paused) || machine.step() != step {
                break;
            }
            watch.at_keyframe(&mut machine)?;
            base = Some(step);
        }
        replay_to(&mut machine, self.replay_end(), &mut recorder, || {
            restart(base)
        })?;
        self.end_replay(&mut machine, &mut recorder);
        recorder.trace.finish()?;
        // The replay's own records, read against the run's up to the
        // keyframe, and both sides' switches after it: the replay writes
        // the switches pending at the keyframe again, in its first batch.
        let records = rewind_trace::records(tmp.path())?;
        let (original, again) = match start {
            Some(kf) => {
                let decoder = rewind_trace::switches::Decoder::resume(self.records()?, kf)
                    .context("reading the context switches up to the keyframe")?;
                (
                    original.after(kf),
                    Trace::decode_from(&records, decoder)?.after(kf),
                )
            }
            None => (original.clone(), Trace::decode(&records)?),
        };

        // The events first, then the read and write records.
        let made = match start {
            Some(kf) => self.records_after(kf)?,
            None => self.records()?.to_vec(),
        };
        let divergence = original
            .divergence(&again)
            .or_else(|| rewind_trace::io_records::divergence(&made, &records));
        Ok(Replayed {
            keyframe: start,
            original,
            again,
            divergence,
            machine: watch.finish(),
        })
    }

    /// Notes in the run's directory that a replay found its machine
    /// different from the recording at the keyframe `difference` names,
    /// so a later look between the last keyframe that matched and that one
    /// warns (see [`Run::machine_warning`]).
    pub fn note_machine_difference(
        &self,
        difference: &crate::state::MachineDifference,
    ) -> Result<()> {
        let mark = MachineMark {
            step: difference.step,
            matched: difference.matched,
        };
        crate::image::write_atomic(
            &self.dir.join(MACHINE_DIFFERS),
            &serde_json::to_vec_pretty(&mark)?,
        )
    }

    /// What a look inside the run at `step` should warn of: a replay
    /// found the machine at a later keyframe different from the
    /// recording, and a look before that keyframe starts from an earlier
    /// one and replays the stretch where it changed, so it can show
    /// values the recording never had. None for a step no replay has
    /// found such a stretch around.
    pub fn machine_warning(&self, step: u64) -> Option<String> {
        let bytes = fs::read(self.dir.join(MACHINE_DIFFERS)).ok()?;
        let mark: MachineMark = serde_json::from_slice(&bytes).ok()?;
        let after = mark.matched.unwrap_or(0);
        if step <= after || step >= mark.step {
            return None;
        }
        let since = match mark.matched {
            Some(matched) => format!("matched at step {matched}"),
            None => "had matched at no keyframe before it".to_string(),
        };
        Some(format!(
            "a replay of run {} found its machine at the keyframe at step {} different from \
             the recording, and it {since}: step {step} is replayed through that stretch, and \
             what it shows there can be values the recording never had",
            self.manifest.id, mark.step
        ))
    }

    /// The runs in a home, newest first.
    pub fn list(home: &Home) -> Result<Vec<Run>> {
        Ok(Run::list_all(home)?.runs)
    }

    /// The runs in a home, newest first, and the directories beside them
    /// whose manifests do not read. A directory a process is executing a
    /// run into may not have its manifest yet, and is in neither.
    pub fn list_all(home: &Home) -> Result<Listing> {
        let mut listing = Listing::default();
        for dir in Run::dirs_starting(home, "")? {
            if !dir.is_dir() {
                continue;
            }
            match Run::open(&dir) {
                Ok(run) => listing.runs.push(run),
                Err(_) if executing(&dir) => {}
                Err(e) => listing.unreadable.push(Unreadable::of(&dir, &e)),
            }
        }
        listing
            .runs
            .sort_by_cached_key(|r| newest_first(r.manifest.created, &r.dir));
        listing
            .unreadable
            .sort_by_key(|u| std::cmp::Reverse(u.written));
        Ok(listing)
    }

    /// The directory whose manifest does not read that `what` names, by
    /// its id or the start of the one id it begins.
    pub fn find_unreadable(home: &Home, what: &str) -> Option<Unreadable> {
        let mut matches: Vec<Unreadable> = Run::list_all(home)
            .ok()?
            .unreadable
            .into_iter()
            .filter(|u| u.id.starts_with(what))
            .collect();
        if let Some(exact) = matches.iter().position(|u| u.id == what) {
            return Some(matches.swap_remove(exact));
        }
        match matches.len() {
            1 => matches.pop(),
            _ => None,
        }
    }

    /// Finds a run by path, id, `@`, name, or id prefix. A path to a run's
    /// directory, or a run's full id, opens that run without reading any
    /// other. `@` is the newest run, as `rewind ls` lists them first, and
    /// `@N` the Nth newest. Otherwise the newest run named exactly `what`
    /// wins over ids that start with it, so a run named `a` is found even
    /// when another run's id starts with an `a`. `@` and names are
    /// answered from the home's index of runs (see [`crate::run_index`]),
    /// so no manifest but the run's own is read. `<run>/peers/<i>` is peer
    /// `i` of the run that `<run>` finds, in a run of more than one
    /// machine.
    pub fn find(home: &Home, what: &str) -> Result<Run> {
        let path = Path::new(what);
        if path.join(MANIFEST).exists() {
            return Run::open(path);
        }
        let dir = home.runs().join(what);
        let is_id = path.components().count() == 1 && dir.join(MANIFEST).exists();
        if is_id {
            return Run::open(&dir);
        }
        if let Some((run, index)) = what.rsplit_once(&format!("/{PEERS}/"))
            && let Ok(index) = index.parse::<usize>()
        {
            let run = Run::find(home, run)?;
            let dir = peer_dir(&run.dir, index);
            if !dir.join(MANIFEST).exists() {
                bail!("run {} has no peer {index}", run.manifest.id);
            }
            return Run::open(&dir);
        }

        // `@` and `@N`: the runs in the order `rewind ls` prints them.
        if let Some(nth) = newest_index(what)? {
            let newest = crate::run_index::Index::load(home)?.newest_first();
            let Some(dir) = newest.get(nth - 1) else {
                bail!(
                    "there are {} runs, so {what} is past the oldest; see `rewind ls`",
                    newest.len()
                );
            };
            return Run::open(dir);
        }

        // The newest run named `what`. The index may name a run under a
        // name its manifest no longer has, when a writer that does not
        // know the index replaced the manifest; the run is then looked
        // for again in an index rebuilt from the manifests.
        for rebuild in [
            crate::run_index::Rebuild::IfStale,
            crate::run_index::Rebuild::Now,
        ] {
            let index = crate::run_index::Index::load_with(home, rebuild)?;
            let Some(dir) = index.named(what) else {
                break;
            };
            let run = Run::open(&dir)?;
            if run.manifest.name == what {
                return Ok(run);
            }
        }

        // Else the runs whose id starts with `what`. Ones whose manifests
        // do not read are left out, as `Run::list` leaves them out.
        let mut matches: Vec<Run> = Run::dirs_starting(home, what)?
            .iter()
            .filter_map(|dir| Run::open(dir).ok())
            .collect();
        match matches.len() {
            0 => Err(Run::unreadable(home, what)
                .unwrap_or_else(|| anyhow::anyhow!("no run matches {what:?}; see `rewind ls`"))),
            1 => Ok(matches.remove(0)),
            n => {
                matches.sort_by_cached_key(|r| newest_first(r.manifest.created, &r.dir));
                let mut message = format!("{n} runs match {what:?}; give more of the id:");
                for run in matches.iter().take(CANDIDATES_SHOWN) {
                    message.push_str(&format!("\n  {}  {}", run.manifest.id, run.manifest.name));
                }
                if n > CANDIDATES_SHOWN {
                    message.push_str(&format!("\n  and {} more", n - CANDIDATES_SHOWN));
                }
                Err(anyhow::anyhow!(message))
            }
        }
    }

    /// The directories in the home's runs directory whose names start with
    /// `prefix`, without reading what is in them.
    fn dirs_starting(home: &Home, prefix: &str) -> Result<Vec<PathBuf>> {
        let Ok(entries) = fs::read_dir(home.runs()) else {
            return Ok(Vec::new());
        };
        let mut dirs = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry.file_name().to_string_lossy().starts_with(prefix) {
                continue;
            }
            dirs.push(entry.path());
        }
        Ok(dirs)
    }

    /// Why a run whose id starts with `what` could not be opened, when one
    /// is there that `Run::list` left out.
    fn unreadable(home: &Home, what: &str) -> Option<anyhow::Error> {
        let dir = fs::read_dir(home.runs())
            .ok()?
            .filter_map(|e| Some(e.ok()?.path()))
            .find(|d| {
                d.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with(what))
            })?;
        Run::open(&dir).err()
    }
}

/// Every run in a home, and the directories beside them whose manifests
/// do not read.
#[derive(Default, Debug)]
pub struct Listing {
    pub runs: Vec<Run>,
    pub unreadable: Vec<Unreadable>,
}

/// A run directory whose manifest does not read, most often because
/// another build of rewind wrote it with other fields.
#[derive(Clone, Debug)]
pub struct Unreadable {
    /// The directory's name, which is the run's id.
    pub id: String,
    pub dir: PathBuf,
    /// Why, in the words of the manifest's parser or the file system.
    pub reason: String,
    /// When the directory last changed, in seconds since the Unix epoch.
    pub written: u64,
}

impl Unreadable {
    fn of(dir: &Path, error: &anyhow::Error) -> Unreadable {
        let written = fs::metadata(dir)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        Unreadable {
            id: dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            dir: dir.to_path_buf(),
            reason: error.root_cause().to_string(),
            written,
        }
    }
}

/// How many runs an ambiguous id prefix lists.
const CANDIDATES_SHOWN: usize = 5;

/// What a run argument starts with to name a run by how new it is.
const NEWEST: char = '@';

/// The order `rewind ls` lists runs in, as a sort key: the newest first,
/// and of runs made in the same second the one whose manifest was written
/// last, as when `rewind check` makes several at once.
fn newest_first(
    created: u64,
    dir: &Path,
) -> (std::cmp::Reverse<u64>, std::cmp::Reverse<SystemTime>) {
    let written = fs::metadata(dir.join(MANIFEST))
        .and_then(|m| m.modified())
        .unwrap_or(UNIX_EPOCH);
    (std::cmp::Reverse(created), std::cmp::Reverse(written))
}

/// Which run, counting from the newest as 1, `@` (the newest) or `@N`
/// names; None when `what` is neither.
fn newest_index(what: &str) -> Result<Option<usize>> {
    let Some(count) = what.strip_prefix(NEWEST) else {
        return Ok(None);
    };
    if count.is_empty() {
        return Ok(Some(1));
    }
    if !count.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    match count.parse::<usize>() {
        Ok(nth) if nth >= 1 => Ok(Some(nth)),
        _ => bail!("{what} names no run: @ or @1 is the newest, @2 the one before it"),
    }
}

/// Seconds since the Unix epoch.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

/// Whether an execution made its run's directory or found one there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunDir {
    Made,
    Found,
}

/// Makes the run directory `dir`, and the runs directory it is in. Of two
/// executions making the same directory at once, from two processes or
/// two threads, exactly one makes it and the other finds it, since making
/// a directory fails when one is there: a listing taken before and after
/// would credit both.
fn make_run_dir(dir: &Path) -> Result<RunDir> {
    if let Some(runs) = dir.parent() {
        fs::create_dir_all(runs).with_context(|| format!("creating {}", runs.display()))?;
    }
    match fs::create_dir(dir) {
        Ok(()) => Ok(RunDir::Made),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(RunDir::Found),
        Err(e) => Err(e).with_context(|| format!("creating {}", dir.display())),
    }
}

/// The run an execution starts from, when it shares its start with one:
/// its parent, if it is a fork, or a run it was told to start from,
/// recorded or still executing.
enum StartFrom {
    Parent,
    Recorded(RunId),
    Live(Arc<Live>),
}

/// How a run starts at the keyframe of a run it shares its start with, its
/// parent or one it was told to start from, rather than at boot.
struct Shortcut {
    /// The parent's keyframes this run reads: up to the last step the two
    /// runs share.
    shared: crate::keyframes::Shared,
    /// The parent's latest keyframe at or before that step, and the chain
    /// that restores it.
    base: u64,
    chain: Vec<rewind_vmm::snapshot::Keyframe>,
    /// The parent's trace, record by record, and how many of its records
    /// are at or before the keyframe: the prefix this run's trace begins
    /// with.
    records: Arc<Vec<(u64, Vec<u8>)>>,
    prefix: usize,
    /// The directory a keyframe at the last shared step belongs in.
    owner: PathBuf,
}

impl Shortcut {
    /// The shortcut for the run `manifest` describes, when `start_from`,
    /// or else its parent, is here, shares steps with it, and has a
    /// keyframe among them. Anything missing or unreadable means starting
    /// from boot, which is never wrong.
    fn find(home: &Home, manifest: &Manifest, start_from: &StartFrom) -> Option<Shortcut> {
        let parent_id = match start_from {
            StartFrom::Live(live) => return Shortcut::of_live(manifest, live),
            StartFrom::Recorded(id) => id,
            StartFrom::Parent => &manifest.parent.as_ref()?.run,
        };
        if *parent_id == manifest.id {
            return None;
        }
        let parent = Run::open(&home.runs().join(parent_id)).ok()?;

        // A parent still running has a trace that may lag its keyframes.
        parent.manifest.outcome.as_ref()?;
        let through = parent.manifest.spec.same_through(&manifest.spec)?;

        // The same spec is the same run, whose keyframes are its own.
        if through == u64::MAX {
            return None;
        }
        let layers = parent.keyframes().ok()?;
        let base = fork_base(&layers.steps(), through, parent.replay_end())?;
        let chain = layers.chain(base).ok()?;
        let records = Arc::new(rewind_trace::records(&parent.dir.join(TRACE)).ok()?);
        let prefix = records.partition_point(|(step, _)| *step <= base);
        Some(Shortcut {
            shared: crate::keyframes::Shared {
                run: parent.manifest.id.clone(),
                through,
            },
            base,
            chain,
            records,
            prefix,
            owner: layers.owner(through).to_path_buf(),
        })
    }

    /// The shortcut for the run `manifest` describes from `live`, a run
    /// still executing, when the two share steps and `live` covers them:
    /// the keyframe they start from is listed, and so is every record up
    /// to it and the switches pending there. A run `live` does not cover
    /// starts from boot, which is never wrong.
    fn of_live(manifest: &Manifest, live: &Live) -> Option<Shortcut> {
        let through = live.manifest.spec.same_through(&manifest.spec)?;
        if through == u64::MAX {
            return None;
        }
        let layers =
            crate::keyframes::Layers::open(&live.dir, live.manifest.shared_keyframes.as_ref())
                .ok()?;
        let base = fork_base(&layers.steps(), through, None)?;
        if !live_covers(base, through, live.past) {
            return None;
        }
        let chain = layers.chain(base).ok()?;
        let prefix = live.records.partition_point(|(step, _)| *step <= base);
        Some(Shortcut {
            shared: crate::keyframes::Shared {
                run: live.manifest.id.clone(),
                through,
            },
            base,
            chain,
            records: Arc::clone(&live.records),
            prefix,
            owner: layers.owner(through).to_path_buf(),
        })
    }
}

/// The keyframe a run starts from, among its parent's keyframes at
/// `steps`: the latest at or before `through`, the last step the two
/// share. `host_stopped_at` is the step the wall-clock limit stopped the
/// parent's recording at, if the limit did, and no keyframe from that step
/// on is taken. The parent's trace ends its context switches there, and a
/// run that goes on from that step has them still pending, which
/// [`rewind_trace::switches::Encoder::resume`] reads only from a batch
/// written after the keyframe.
fn fork_base(steps: &[u64], through: u64, host_stopped_at: Option<u64>) -> Option<u64> {
    steps
        .iter()
        .copied()
        .rfind(|s| *s <= through && host_stopped_at.is_none_or(|end| *s < end))
}

/// A peer of a run with a network, as the run left it: its spec, its
/// machine, how it stopped, and what it recorded into its directory.
struct PeerRun<'a> {
    spec: Spec,
    machine: Machine,
    /// None when the peer did not stop: the run stopped it.
    stop: Option<Stop>,
    recorder: Recorder<'a>,
    trace: NewTrace,
    dir: PathBuf,
}

/// The directory of peer `index` of the run in `run_dir`.
pub fn peer_dir(run_dir: &Path, index: usize) -> PathBuf {
    run_dir.join(PEERS).join(index.to_string())
}

/// Runs `machine` as node 0 of the cluster that `network` gives, with
/// `recorder` as its observer, until it stops. The peers boot from the
/// spec's peers and stop with the cluster. Each peer records its trace
/// and turns into its directory under `dir`, as [`peer_dir`] gives it.
/// Gives back node 0's machine, how it stopped, and the peers: a cluster
/// where no machine can run on stops node 0 as stalled.
fn run_cluster<'r>(
    spec: &Spec,
    network: &Network,
    mut machine: Machine,
    recorder: &mut Recorder<'r>,
    dir: &Path,
) -> Result<(Machine, Outcome, Vec<PeerRun<'r>>)> {
    use rewind_vmm::Member;
    use rewind_vmm::cluster::{Cluster, Switch};
    use rewind_vmm::net::Nic;

    // MACs as QEMU gives them in a NixOS test, from the number of each
    // machine.
    let mut switch = Switch::new(1 + network.peers.len(), network.latency_ns, 0, spec.seed)?;
    machine.set_network(
        network
            .vlans
            .iter()
            .map(|&v| Nic::qemu(v, network.number()))
            .collect(),
    )?;
    for &vlan in &network.vlans {
        switch.connect(vlan, 0);
    }
    let mut machines = Vec::new();
    let mut peers = Vec::new();
    for (i, peer) in network.peers.iter().enumerate() {
        let spec = spec.peer(i, peer, network);
        let mut machine = Machine::boot(&spec.config()?, DirtyLog::Off)?;
        machine.set_network(
            peer.vlans
                .iter()
                .map(|&v| Nic::qemu(v, network.peer_number(i)))
                .collect(),
        )?;
        for &vlan in &peer.vlans {
            switch.connect(vlan, i + 1);
        }
        let dir = peer_dir(dir, i);
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let (trace, file) = NewTrace::create(&dir)?;
        machines.push(machine);
        peers.push((
            spec,
            Recorder {
                init_marks: Default::default(),
                trace: TraceWriter::new(file),
                echo: Echo::Quiet,
                progress: ProgressLine::new(Instant::now()),
                status: None,
                error: None,
                pause_at_exit: false,
                exit_hook: None,
                handing: None,
                turns: Vec::new(),
            },
            trace,
            dir,
        ));
    }

    let mut members = vec![Member::new(machine, Some(recorder))];
    for (machine, (_, recorder, _, _)) in machines.into_iter().zip(&mut peers) {
        members.push(Member::new(machine, Some(recorder)));
    }
    let mut cluster = Cluster::new(members, switch);
    let stop = loop {
        if let Some(stop) = cluster.nodes[0].stop {
            break stop;
        }
        if cluster.step()?.is_none() {
            break Stop::Stalled;
        }
    };
    let mut nodes = std::mem::take(&mut cluster.nodes)
        .into_iter()
        .map(|n| (n.machine, n.stop));
    let (node, _) = nodes.next().expect("node 0");
    let stopped: Vec<_> = nodes.collect();
    let peers = stopped
        .into_iter()
        .zip(peers)
        .map(|((machine, stop), (spec, recorder, trace, dir))| PeerRun {
            spec,
            machine,
            stop,
            recorder,
            trace,
            dir,
        })
        .collect();
    Ok((node, Outcome::Stopped(stop), peers))
}

/// Writes peer `index` of the run `run` describes as a run of its own,
/// in the peer's directory: its trace, its turns, and a manifest that
/// names the run in `peer_of`. A peer the run stopped ended where the run
/// stopped, with the switches pending there written. The manifest is not
/// in the index of runs: the peer is a part of the run.
fn finish_peer(run: &Manifest, index: usize, peer: PeerRun<'_>, wall_ms: u64) -> Result<()> {
    let PeerRun {
        spec,
        mut machine,
        stop,
        mut recorder,
        trace,
        dir,
    } = peer;
    let stop = match stop {
        Some(stop) => stop_of(Outcome::Stopped(stop), &spec.kernel, || {
            thread_on_cpu(&machine)
        })?,
        None => {
            machine.finish_switches(&mut recorder);
            rewind_trace::stop::Stop::Ended
        }
    };
    if let Some(e) = recorder.error {
        return Err(e.context(format!("writing the trace of peer {index}")));
    }
    recorder.trace.finish()?.sync_all()?;
    crate::image::write_atomic(&dir.join(TURNS), &encode_turns(&recorder.turns)?)?;
    let outcome = RunOutcome {
        stop,
        step: machine.step(),
        virtual_ns: machine.now(),
        status: recorder.status,
        wall_ms,
    };
    let verdict = Verdict::judge(
        &outcome.stop,
        outcome.status,
        &[],
        &Trace::read(trace.tmp())?,
    );
    let trace_hash = crate::image::hash_file(trace.tmp())?;
    trace.keep()?;
    let manifest = Manifest {
        version: MANIFEST_VERSION,
        id: spec.id(),
        name: format!("{}-peer{index}", run.name),
        created: now(),
        source: run.source.clone(),
        spec,
        parent: None,
        shared_keyframes: None,
        outcome: Some(outcome),
        verdict,
        trace_hash: Some(trace_hash),
        first_difference: None,
        recorded_by: crate::VERSION.to_string(),
        peer_of: Some(PeerOf {
            run: run.id.clone(),
            index,
        }),
    };
    crate::image::write_atomic(&dir.join(MANIFEST), &serde_json::to_vec_pretty(&manifest)?)
}

/// Adds `turn` to `turns`. A turn at the step of the last one replaces it:
/// the last one ended at once, and this one is the turn that ran. Thus the
/// steps increase, as a replay looks a turn up by its step.
fn push_turn(turns: &mut Vec<rewind_vmm::TurnRecord>, turn: rewind_vmm::TurnRecord) {
    if turns.last().is_some_and(|t| t.step == turn.step) {
        turns.pop();
    }
    turns.push(turn);
}

/// The turns of a run with a network, as [`TURNS`] holds them.
fn encode_turns(turns: &[rewind_vmm::TurnRecord]) -> Result<Vec<u8>> {
    Ok(bincode::serialize(turns)?)
}

/// The turns a run with a network recorded, for a replay of its machine.
/// None for a run with no network.
fn read_turns(dir: &Path, spec: &Spec) -> Result<Option<Vec<rewind_vmm::TurnRecord>>> {
    if spec.network.is_none() {
        return Ok(None);
    }
    let path = dir.join(TURNS);
    let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(Some(
        bincode::deserialize(&bytes).with_context(|| format!("reading {}", path.display()))?,
    ))
}

/// Gives `machine` its NICs and the recorded turns of a run with a network,
/// so that it replays the run without its peers. Nothing for a run with no
/// network.
pub(crate) fn replay_network(machine: &mut Machine, dir: &Path, spec: &Spec) -> Result<()> {
    use rewind_vmm::net::Nic;
    let (Some(network), Some(turns)) = (&spec.network, read_turns(dir, spec)?) else {
        return Ok(());
    };
    machine.set_network(
        network
            .vlans
            .iter()
            .map(|&v| Nic::qemu(v, network.number()))
            .collect(),
    )?;
    machine.set_turns(turns)
}

/// A guest that went this long without an exit before its time limit was
/// computing, not making system calls, and where it was is worth saying.
const COMPUTING_AFTER: Duration = Duration::from_secs(1);

/// The thread on `machine`'s CPU, when its kernel says where its tasks
/// are.
fn thread_on_cpu(machine: &Machine) -> Option<StalledThread> {
    let layout = machine.task_layout().ok().flatten()?;
    let (pid, thread) = crate::threads::Tasks::new(machine, layout)
        .current_thread()
        .ok()?;
    Some(StalledThread {
        pid,
        tid: thread.tid,
        name: thread.name,
    })
}

/// The kernel's symbol table, beside its vmlinux.
pub(crate) const SYSTEM_MAP: &str = "System.map";

/// `addr` as `symbol+0xoffset`, from the System.map text `map`: the symbol
/// at the highest address not above it.
pub(crate) fn kernel_symbol(map: &str, addr: u64) -> Option<String> {
    map.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let start = u64::from_str_radix(fields.next()?, 16).ok()?;
            let name = fields.nth(1)?;
            Some((start, name))
        })
        .filter(|(start, _)| *start <= addr)
        .max_by_key(|(start, _)| *start)
        .map(|(start, name)| format!("{name}+{:#x}", addr - start))
}

/// A kernel address as `symbol+0xoffset`, from the System.map beside the
/// guest kernel `kernel`.
pub fn kernel_symbol_at(kernel: &Path, address: u64) -> Option<String> {
    let map = fs::read_to_string(kernel.with_file_name(SYSTEM_MAP)).ok()?;
    kernel_symbol(&map, address)
}

/// The address of the symbol `name` in the System.map text `map`.
pub(crate) fn kernel_symbol_address(map: &str, name: &str) -> Option<u64> {
    map.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let start = fields.next()?;
        (fields.nth(1)? == name).then(|| u64::from_str_radix(start, 16).ok())?
    })
}

/// How a run stopped, for its manifest. `kernel` is the guest kernel the
/// run booted, whose System.map names a kernel address a timeout stopped
/// at, and `thread` reads the thread on the CPU, asked only for a run that
/// timed out computing in user space.
fn stop_of(
    outcome: Outcome,
    kernel: &Path,
    thread: impl FnOnce() -> Option<StalledThread>,
) -> Result<rewind_trace::stop::Stop> {
    use rewind_trace::stop::{Doing, Stop as Stopped, Timeout};
    let Outcome::Stopped(stop) = outcome else {
        if let Outcome::Interrupted = outcome {
            bail!("the run was interrupted");
        }
        return Err(crate::internal_error(
            "a run that should have stopped",
            outcome,
        ));
    };
    Ok(match stop {
        Stop::Guest(rewind_vmm::pv::GuestExit::PowerOff) => Stopped::PoweredOff,
        Stop::Guest(rewind_vmm::pv::GuestExit::Restart) => Stopped::Restarted,
        Stop::Guest(rewind_vmm::pv::GuestExit::Halt) => Stopped::Halted,
        Stop::TripleFault => Stopped::TripleFault,
        Stop::Stalled => Stopped::Idle,
        Stop::TimedOut(stall) => {
            let doing = match stall.mode {
                _ if stall.since_exit < COMPUTING_AFTER => Doing::MakingExits,
                rewind_vmm::CpuMode::User => Doing::User {
                    rip: stall.rip,
                    thread: thread(),
                },
                rewind_vmm::CpuMode::Kernel => Doing::Kernel {
                    rip: stall.rip,
                    symbol: fs::read_to_string(kernel.with_file_name(SYSTEM_MAP))
                        .ok()
                        .and_then(|text| kernel_symbol(&text, stall.rip)),
                },
            };
            Stopped::TimedOut(Timeout {
                since_exit_ms: stall.since_exit.as_millis() as u64,
                doing,
            })
        }
    })
}

/// The build of rewind replaying a run, beside the one that recorded it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Builds {
    /// The build that recorded the run: a replay that differs read
    /// something from the host.
    Same,
    /// Another build, which may run the same inputs another way.
    Other,
}

impl Builds {
    /// Whether `this_build` is the build `recorded_by` names.
    pub fn of(recorded_by: &str, this_build: &str) -> Builds {
        if recorded_by == this_build {
            return Builds::Same;
        }
        Builds::Other
    }
}

/// Why a replay by `this_build` of a run `recorded_by` recorded can
/// differ from the recording, for a person. The same build running the
/// same inputs another way means the run read something from this host
/// that its inputs do not decide. Under another build either the run or
/// the builds may be the cause, and only a replay by the recording build
/// tells which.
pub fn another_way_cause(recorded_by: &str, this_build: &str) -> String {
    match Builds::of(recorded_by, this_build) {
        Builds::Same => format!(
            "the same build of rewind, {this_build}, recorded the run, so the run is not \
             deterministic on this host: something it read came from the host rather than \
             from its inputs"
        ),
        Builds::Other => format!(
            "rewind {recorded_by} recorded the run, and this is rewind {this_build}; another \
             build may run the same inputs another way"
        ),
    }
}

/// What to do about a replay of run `id` that differs, for a person:
/// under the recording build, `rewind replay --bisect` finds the
/// instruction that read the host. Under another, --bisect would compare
/// two replays by this build, which agree when the builds are the cause,
/// so the reader is sent to the recording build instead.
pub fn another_way_next(id: &RunId, recorded_by: &str, this_build: &str) -> String {
    match Builds::of(recorded_by, this_build) {
        Builds::Same => format!(
            "`rewind replay {id} --bisect` finds the instruction that read it, and `rewind \
             bugreport {id}` gathers what a bug report needs"
        ),
        Builds::Other => format!(
            "Replay the run with rewind {recorded_by} to tell whether the run or the builds \
             differ, or record the run again with this one"
        ),
    }
}

/// A replay of a run that made a record other than its recording's: the
/// error the engine gives for it, which `rewind --errors json` reports by
/// its kind, so a program need not read its words.
#[derive(Debug)]
pub struct WentAnotherWay {
    pub run: RunId,
    /// The step the replay first made another record at.
    pub step: u64,
    words: String,
}

impl WentAnotherWay {
    /// The error for a replay by this build of run `run`, which
    /// `recorded_by` recorded, that went another way at `step`.
    pub fn new(run: &RunId, step: u64, recorded_by: &str) -> WentAnotherWay {
        WentAnotherWay {
            run: run.clone(),
            step,
            words: went_another_way_words(run, step, recorded_by, crate::VERSION),
        }
    }
}

impl std::fmt::Display for WentAnotherWay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.words)
    }
}

impl std::error::Error for WentAnotherWay {}

/// Why a replay of run `id` made a record other than the run's at step
/// `differs`, by the build `this_build`, of a run `recorded_by` recorded,
/// and what to do about it.
pub fn went_another_way_words(
    id: &RunId,
    differs: u64,
    recorded_by: &str,
    this_build: &str,
) -> String {
    let went = rewind_trace::WENT_ANOTHER_WAY;
    format!(
        "replaying run {id} {went} {differs} than when it was recorded: {}. {}",
        another_way_cause(recorded_by, this_build),
        another_way_next(id, recorded_by, this_build)
    )
}

#[cfg(test)]
pub(crate) mod tests {
    // Specs and manifests without running anything: how far two schedules
    // agree, which decides what a fork may share with its parent, and the
    // manifest fields the desktop app reads by name.
    use super::*;

    #[test]
    fn a_lock_given_up_is_taken_again_while_processes_are_spawned() {
        // A process another thread spawns holds a copy of every open file
        // until it starts its program, a held executing lock among them, so
        // the lock outlasts its File by a moment. Taking it again right
        // after giving it up waits that out rather than refusing, the way
        // an import of a run already here takes it twice.
        let dir = std::env::temp_dir().join(format!("rewind-relock-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let spawning = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    std::process::Command::new("true").status().unwrap();
                }
            })
        };
        let refused = (0..20_000)
            .filter(|_| lock_executing(&dir).is_err())
            .count();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        spawning.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(refused, 0);
    }

    #[test]
    fn a_config_refuses_a_layer_changed_since_the_run_was_recorded() {
        // A run names its store layers by path, and a layer is the user's
        // file, outside the home. A machine built for the run reads the
        // layer the run was recorded with, or none: the spec's layer is
        // hashed as a recording does, its config builds, and once the
        // file is written over in place the config is refused, naming the
        // layer.
        let dir = std::env::temp_dir().join(format!("rewind-layer-check-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let initrd = dir.join("initrd");
        fs::write(&initrd, b"initramfs").unwrap();
        let layer = dir.join("base.erofs");
        fs::write(&layer, b"the layer the run was recorded with").unwrap();

        let mut spec = spec();
        spec.initrd = initrd;
        spec.job.layers = 1;
        spec.layers = vec![rewind_trace::manifest::Layer {
            path: layer.clone(),
            hash: crate::image::hash_file(&layer).unwrap(),
        }];
        spec.config().unwrap();

        fs::write(&layer, b"another layer, rebuilt in place").unwrap();
        let refused = format!("{:#}", spec.config().unwrap_err());
        fs::remove_dir_all(&dir).unwrap();
        assert!(refused.contains(&layer.display().to_string()), "{refused}");
        assert!(
            refused.contains("changed since the run was recorded"),
            "{refused}"
        );
    }

    #[test]
    fn a_guest_that_powered_off_stopped_cleanly() {
        // A guest that powered off is the clean stop the CLI and the app
        // recognize; a machine that never stopped has no stop to record.
        let stopped = Outcome::Stopped(Stop::Guest(rewind_vmm::pv::GuestExit::PowerOff));
        let stop = stop_of(stopped, Path::new("/k"), || None).unwrap();
        assert!(stop.is_clean());
        assert!(stop_of(Outcome::Paused, Path::new("/k"), || None).is_err());
    }

    #[test]
    fn a_status_line_is_drawn_a_few_times_a_second() {
        // The first record draws the line; one PROGRESS_EVERY later draws
        // it again with the step and the whole seconds taken; any sooner
        // draws nothing.
        let started = Instant::now();
        let mut line = ProgressLine::new(started);
        assert_eq!(line.at(10, started).as_deref(), Some("rewind: step 10, 0s"));
        assert_eq!(line.at(20, started + PROGRESS_EVERY / 2), None);
        let later = started + Duration::from_secs(3);
        assert_eq!(line.at(30, later).as_deref(), Some("rewind: step 30, 3s"));
    }

    #[test]
    fn a_new_trace_replaces_the_recording_only_when_kept() {
        // A run directory with a recorded trace, one a killed execution
        // left beside it, and a new trace written there: the killed one's
        // goes when the new one starts; the new one dropped, as when its
        // execution fails, goes too and the recording stays byte for byte;
        // kept, it takes the recording's place and nothing else is left in
        // the directory.
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("rewind-new-trace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(TRACE), b"recorded").unwrap();
        fs::write(crate::image::temp_beside(&dir.join(TRACE)), b"killed").unwrap();
        let names = || {
            let mut names: Vec<String> = fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };

        let (new, mut file) = NewTrace::create(&dir).unwrap();
        file.write_all(b"half").unwrap();
        drop(new);
        assert_eq!(fs::read(dir.join(TRACE)).unwrap(), b"recorded");
        assert_eq!(names(), [TRACE]);

        let (new, mut file) = NewTrace::create(&dir).unwrap();
        file.write_all(b"whole").unwrap();
        file.sync_all().unwrap();
        new.keep().unwrap();
        assert_eq!(fs::read(dir.join(TRACE)).unwrap(), b"whole");
        assert_eq!(names(), [TRACE]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn replays_of_one_run_write_their_own_traces() {
        // Two replays of a run at once each get their own trace file, so
        // neither truncates or removes the other's, and each file goes
        // when its replay is done with it.
        let dir = std::env::temp_dir().join(format!("rewind-replay-trace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let (first, _) = ReplayTrace::create(&dir).unwrap();
        let (second, _) = ReplayTrace::create(&dir).unwrap();
        assert_ne!(first.path(), second.path());

        let (first_path, second_path) = (first.path().to_owned(), second.path().to_owned());
        drop(first);
        assert!(!first_path.exists());
        assert!(second_path.exists());
        drop(second);
        assert!(!second_path.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_trace_that_differs_from_its_kept_keyframes_recording_is_refused() {
        // A new execution that kept the keyframes of an earlier one may
        // replace that one's trace only with the same trace; with none
        // kept, any trace replaces it. A different trace from the build
        // that recorded the run blames the host, and from another build
        // blames the builds.
        let id = id("a");
        let by = |recorded_by| Kept {
            hash: "aa",
            recorded_by,
        };
        assert!(replaces(&id, Some(by("0.9.0 (x)")), "aa", "0.9.0 (x)").is_ok());
        assert!(replaces(&id, None, "bb", "0.9.0 (x)").is_ok());
        let same = replaces(&id, Some(by("0.9.0 (x)")), "bb", "0.9.0 (x)")
            .unwrap_err()
            .to_string();
        assert!(same.contains("not deterministic on this host"), "{same}");
        assert!(same.contains("--bisect"), "{same}");
        let other = replaces(&id, Some(by("0.8.0 (y)")), "bb", "0.9.0 (x)")
            .unwrap_err()
            .to_string();
        assert!(
            other.contains("Remove the run to record it with this build"),
            "{other}"
        );
    }

    #[test]
    fn only_a_recording_that_ended_by_itself_binds_the_next_execution() {
        // A run executed again keeps an earlier recording's keyframes, and
        // must make the same trace, only when that recording ended by
        // itself. One that reached its wall-clock limit stopped where this
        // host's speed left it: the same run with another limit, as
        // `rewind check` gives schedule 0 after `rewind run --timeout`,
        // goes on further, and that is no sign the run is not
        // deterministic.
        let ended = |stop| RunOutcome {
            stop,
            step: 9,
            virtual_ns: 0,
            status: None,
            wall_ms: 0,
        };
        let timed_out = rewind_trace::stop::Stop::TimedOut(rewind_trace::stop::Timeout {
            since_exit_ms: 0,
            doing: rewind_trace::stop::Doing::MakingExits,
        });
        assert!(keeps_recording(Some(&ended(
            rewind_trace::stop::Stop::PoweredOff
        ))));
        assert!(!keeps_recording(Some(&ended(timed_out))));
        assert!(!keeps_recording(None));
    }

    #[test]
    fn a_fork_starts_before_the_step_a_time_limit_stopped_its_parent_at() {
        // Keyframes at 100, 200 and 300. A fork sharing 250 steps starts
        // at 200 and one sharing every step at 300. With the parent
        // stopped by its time limit at 300, a fork sharing every step
        // starts at 200, and one sharing fewer steps starts where it did.
        const STEPS: [u64; 3] = [100, 200, 300];
        assert_eq!(fork_base(&STEPS, 250, None), Some(200));
        assert_eq!(fork_base(&STEPS, u64::MAX - 1, None), Some(300));
        assert_eq!(fork_base(&STEPS, u64::MAX - 1, Some(300)), Some(200));
        assert_eq!(fork_base(&STEPS, 250, Some(300)), Some(200));
        assert_eq!(fork_base(&STEPS, 50, None), None);
        assert_eq!(fork_base(&STEPS, 300, Some(100)), None);
    }

    #[test]
    fn a_live_run_covers_a_fork_once_past_its_keyframes_and_pending_switches() {
        // A run still executing, at step `past`, has listed every keyframe
        // before `past` and recorded its trace before `past`. A fork that
        // shares steps up to `through`, from the keyframe at `base`, needs
        // the keyframes up to `through` and the switch batch written at the
        // first window boundary after `base`.
        const WINDOW: u64 = rewind_trace::switches::WINDOW;
        assert!(live_covers(100, 200, WINDOW + 1));
        assert!(!live_covers(100, 200, WINDOW));
        assert!(!live_covers(100, 5000, 5000));
        assert!(live_covers(WINDOW, WINDOW + 10, 2 * WINDOW + 1));
        assert!(!live_covers(WINDOW, WINDOW + 10, 2 * WINDOW));
    }

    #[test]
    fn a_run_hands_off_at_the_first_step_that_covers_its_forks() {
        // A run's forks share its steps through `through` and start from
        // its latest keyframe at or before then, or from boot without one.
        // The run hands off at the first step that covers them: past
        // `through`, and past the switch batch pending at the keyframe. A
        // step earlier does not cover them.
        const WINDOW: u64 = rewind_trace::switches::WINDOW;
        for through in [5, WINDOW - 1, WINDOW, 3 * WINDOW + 7] {
            for base in [0, through / 2, through] {
                let at = handoff_step(through, Some(base));
                assert!(live_covers(base, through, at), "{through} {base}");
                assert!(!live_covers(base, through, at - 1), "{through} {base}");
            }
            assert_eq!(handoff_step(through, None), through + 1);
        }
    }

    #[test]
    fn a_replay_that_goes_another_way_is_caught() {
        // Records fed to the check as a replay would make them: the same
        // ones pass, and the first that differs in bytes or step, or that
        // the run never made, is where the replay went another way, and
        // where the check asks the machine to stop.
        let made = vec![(3, vec![1u8]), (5, vec![2]), (9, vec![3])];
        let feed = |replayed: &[(u64, Vec<u8>)]| {
            let mut ignore = rewind_vmm::Ignore;
            let mut check = Checked::new(&mut ignore, made.clone());
            for (step, record) in replayed {
                check.record(*step, record);
            }
            assert_eq!(check.stop(), check.differs_at.is_some());
            check.differs_at
        };
        assert_eq!(feed(&made), None);
        assert_eq!(feed(&made[..2]), None);
        assert_eq!(feed(&[(3, vec![1]), (5, vec![7])]), Some(5));
        assert_eq!(feed(&[(3, vec![1]), (4, vec![2])]), Some(4));
        assert_eq!(
            feed(&[(3, vec![1]), (5, vec![2]), (9, vec![3]), (11, vec![4])]),
            Some(11)
        );
    }

    #[test]
    fn a_record_the_replay_never_made_is_caught() {
        // The run made records at steps 3, 5, 5 and 9. A replay that made
        // the first two and got to step 4 has made every record through
        // there. One that got to step 5 or 8 never made the second record
        // of step 5, and the record at step 9 is still ahead of both. A
        // replay that made all four has none left at any step.
        let made = vec![(3, vec![1u8]), (5, vec![2]), (5, vec![3]), (9, vec![4])];
        let never_made = |replayed: usize, through: Option<u64>| {
            let mut ignore = rewind_vmm::Ignore;
            let mut check = Checked::new(&mut ignore, made.clone());
            for (step, record) in &made[..replayed] {
                check.record(*step, record);
            }
            assert_eq!(check.differs_at, None);
            check.never_made(through)
        };
        assert_eq!(never_made(2, Some(4)), None);
        assert_eq!(never_made(2, Some(5)), Some(5));
        assert_eq!(never_made(2, Some(8)), Some(5));
        assert_eq!(never_made(3, Some(8)), None);
        assert_eq!(never_made(3, Some(9)), Some(9));
        assert_eq!(never_made(4, Some(u64::MAX)), None);
        assert_eq!(never_made(0, None), None);
    }

    #[test]
    fn a_replay_stopped_short_of_its_step_has_not_arrived() {
        // A replay toward step 9: paused at 9 or stopped at 9, as at the
        // run's last step, it reached the step. Paused at 7 its observer
        // asked it to stop. Stopped at 7 its machine ended before the
        // step.
        const TARGET: u64 = 9;
        let stopped = Outcome::Stopped(Stop::Stalled);
        assert_eq!(Arrival::of(Outcome::Paused, 9, TARGET), Arrival::Reached);
        assert_eq!(Arrival::of(stopped, 9, TARGET), Arrival::Reached);
        assert_eq!(Arrival::of(Outcome::Paused, 7, TARGET), Arrival::Cancelled);
        assert_eq!(Arrival::of(stopped, 7, TARGET), Arrival::StoppedShort);
    }

    #[test]
    fn the_records_of_an_end_between_steps_are_not_a_paused_replays() {
        // A run that a triple fault, its time limit or a stall ended at
        // step 40: a replay paused at step 40 has not ended, and has made
        // every record through step 39. At an earlier step, and at any
        // step of a run that a step ended, a paused replay has made the
        // records of its step.
        let ended = |stop: rewind_trace::stop::Stop| {
            let mut m = manifest("aaaa", "faulted", 1);
            m.outcome = Some(RunOutcome {
                stop,
                step: 40,
                virtual_ns: 0,
                status: None,
                wall_ms: 0,
            });
            Run {
                dir: PathBuf::new(),
                manifest: m,
                records: OnceLock::new(),
                trace: OnceLock::new(),
            }
        };
        let faulted = ended(rewind_trace::stop::Stop::TripleFault);
        assert_eq!(faulted.made_by(40), Some(39));
        assert_eq!(faulted.made_by(39), Some(39));
        let limited = ended(rewind_trace::stop::Stop::TimedOut(
            rewind_trace::stop::Timeout {
                since_exit_ms: 0,
                doing: rewind_trace::stop::Doing::MakingExits,
            },
        ));
        assert_eq!(limited.made_by(40), Some(39));
        let idle = ended(rewind_trace::stop::Stop::Idle);
        assert_eq!(idle.made_by(40), Some(39));
        assert_eq!(idle.made_by(39), Some(39));
        let powered_off = ended(rewind_trace::stop::Stop::PoweredOff);
        assert_eq!(powered_off.made_by(40), Some(40));
    }

    #[test]
    fn a_timeout_says_where_the_guest_was() {
        // A run stopped while it was still making exits says only that. One
        // stopped after a long stretch without exits says for how long and
        // where the vCPU was: a user-space address with the thread on the
        // CPU, a kernel one by its symbol in the System.map beside the
        // kernel.
        use rewind_trace::stop::{Doing, Stop as Stopped, Timeout};
        use rewind_vmm::{CpuMode, Stall};
        let dir = std::env::temp_dir().join(format!("rewind-timeout-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("System.map"),
            "ffffffff81000000 T _text\nffffffff81285080 t rewind_clock_read\nffffffff812850c0 T rewind_yield\n",
        )
        .unwrap();
        let kernel = dir.join("vmlinux");
        let worker = StalledThread {
            pid: 34,
            tid: 36,
            name: "worker".into(),
        };
        let timed_out = |rip, mode, since_exit_ms| {
            let stall = Stall {
                rip,
                mode,
                since_exit: Duration::from_millis(since_exit_ms),
            };
            stop_of(Outcome::Stopped(Stop::TimedOut(stall)), &kernel, || {
                Some(worker.clone())
            })
            .unwrap()
        };
        let timeout = |since_exit_ms, doing| {
            Stopped::TimedOut(Timeout {
                since_exit_ms,
                doing,
            })
        };

        assert_eq!(
            timed_out(0x55ce_d9ab_18a7, CpuMode::User, 12_300),
            timeout(
                12_300,
                Doing::User {
                    rip: 0x55ce_d9ab_18a7,
                    thread: Some(worker.clone()),
                }
            )
        );
        assert_eq!(
            timed_out(0xffff_ffff_8128_5085, CpuMode::Kernel, 2_000),
            timeout(
                2_000,
                Doing::Kernel {
                    rip: 0xffff_ffff_8128_5085,
                    symbol: Some("rewind_clock_read+0x5".into()),
                }
            )
        );
        assert_eq!(
            timed_out(0xffff_ffff_8128_5085, CpuMode::Kernel, 3),
            timeout(3, Doing::MakingExits)
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_fork_of_a_removed_run_is_refused_as_it_registers() {
        // A fork is registered after its parent was removed, which can
        // happen when the removal ran between the fork's machine being
        // built and its directory being made: the registration names the
        // parent and refuses. With the parent there, or no parent, the
        // registration goes ahead.
        let root = std::env::temp_dir().join(format!("rewind-register-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = Home::at(root.clone()).unwrap();
        let parent = manifest("0000000000000001", "parent", 1);
        let mut fork = manifest("0000000000000002", "fork", 2);
        fork.parent = Some(Parent {
            run: RunId::parse(&parent.id).unwrap(),
            step: 7,
        });

        let err = parent_present(&home, &fork).unwrap_err();
        assert_eq!(
            err.to_string(),
            "run 0000000000000001, which this fork is forked from, has been removed"
        );
        fs::create_dir_all(home.runs().join(&parent.id)).unwrap();
        parent_present(&home, &fork).unwrap();
        parent_present(&home, &parent).unwrap();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_run_is_executing_while_its_lock_is_held() {
        // The lock an execution takes marks the run as executing until it
        // is dropped, as it is when the process dies; a second execution
        // of the same run meanwhile is refused. A run dir without the lock
        // file was never executed by this build, and is not executing.
        let dir = std::env::temp_dir().join(format!("rewind-executing-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(!executing(&dir));

        let held = lock_executing(&dir).unwrap();
        assert!(executing(&dir));
        assert!(lock_executing(&dir).is_err());
        drop(held);

        // A program another test started may hold a copy of the lock until
        // it execs, so the run stops executing soon after the drop rather
        // than at once (see `crate::settle`).
        crate::settle::settle("the run to stop executing", || {
            (!executing(&dir)).then_some(())
        });
        fs::remove_dir_all(&dir).unwrap();
    }

    /// An unperturbed spec; tests change the schedule fields.
    pub(crate) fn spec() -> Spec {
        Spec {
            kernel: "/k".into(),
            initrd: "/i".into(),
            kernel_debug: None,
            image: None,
            image_hash: None,
            layers: Vec::new(),
            mem_mib: 1024,
            cores: DEFAULT_CORES,
            seed: 0,
            epoch: 0,
            quantum: DEFAULT_QUANTUM,
            schedule: 0,
            schedule_from: 0,
            schedule_until: u64::MAX,
            stall_max: StallMax::default(),
            inherited_schedules: Vec::new(),
            reseeds: Vec::new(),
            cpu: rewind_vmm::CpuModel::V3,
            clock: rewind_vmm::ClockSource::Exits,
            preemption: Preemption::AtExits,
            extras: rewind_vmm::Extras::Reserved,
            cmdline: BASE_CMDLINE.into(),
            network: None,
            job: Job {
                argv: vec!["true".into()],
                program: None,

                env: Vec::new(),
                cwd: "/".into(),
                uid: 0,
                gid: 0,
                hostname: "localhost".into(),
                root: rewind_init::Root::Initramfs,
                files: Vec::new(),
                outputs: Vec::new(),
                output: rewind_init::Output::Plain,
                sandbox: rewind_init::Sandbox::Shared,
                layers: 0,
                boot: None,
            },
        }
    }

    /// `spec()` perturbed by `seed` over `from..until`.
    fn perturbed(seed: u64, from: u64, until: u64) -> Spec {
        Spec {
            schedule: seed,
            schedule_from: from,
            schedule_until: until,
            ..spec()
        }
    }

    #[test]
    fn preemption_requires_the_host_branch_event_before_opening_the_image() {
        // Give a recording an instruction counter and nonexistent guest
        // files. The counter check should fail before loading the guest.
        let mut spec = spec();
        spec.clock = rewind_vmm::ClockSource::Branches(rewind_vmm::CounterEvent::Instructions);
        spec.preemption = Preemption::FixedV1;
        let error = spec.config().err().unwrap();
        assert!(error.to_string().contains("host branch event"), "{error}");
    }

    #[test]
    #[ignore = "needs nix develop, KVM and an exact guest branch counter"]
    fn a_late_counter_interrupt_retries_without_repeating_records() {
        // Run an awk loop, then arm at the exact count to force skid.
        // Reboot on retry and compare every record with the first execution.
        let guest = crate::Guest::from_env().unwrap();
        let mut spec = spec();
        spec.kernel = guest.kernel;
        spec.initrd = guest.initrd;
        // Zen 3 hosts without ERMS need the compatibility model.
        spec.cpu = rewind_vmm::CpuModel::V3Compat;
        spec.clock = rewind_vmm::ClockSource::Branches(
            crate::pmu::Vendor::detect().unwrap().event().unwrap(),
        );
        spec.job.argv = vec![
            "/rewind/tools/busybox".into(),
            "awk".into(),
            "BEGIN { for (i=0; i<500000; i++) s+=i; print s }".into(),
        ];

        #[derive(Default)]
        struct Captured(Vec<(u64, Vec<u8>)>);
        impl Observer for Captured {
            fn record(&mut self, step: u64, record: &[u8]) {
                self.0.push((step, record.to_vec()));
            }
        }

        spec.preemption = Preemption::FixedV1;
        let config = spec.config().unwrap();
        let boot = || Machine::boot(&config, DirtyLog::On);
        let mut original = boot().unwrap();
        let mut expected = Captured::default();
        replay_to(&mut original, None, &mut expected, boot).unwrap();

        // Force every timer to miss on its first attempt, even after
        // reboot. Later misses must reuse the prefix already replayed.
        let forced = || -> Result<Machine> {
            let mut machine = boot()?;
            machine.set_preemption_margin(0);
            Ok(machine)
        };
        let mut replay = forced().unwrap();
        let mut actual = Captured::default();
        let mut retries = 0;
        let restart = || {
            retries += 1;
            forced()
        };
        replay_to(&mut replay, None, &mut actual, restart).unwrap();
        assert_eq!(retries, 1);
        assert_eq!(actual.0, expected.0);
        assert_eq!(replay.branches(), original.branches());

        // Miss again after two keyframes. The retry must use the latest
        // saved memory and encoder state, without going back to boot.
        const FIRST: u64 = 256;
        const SECOND: u64 = 512;
        let mut recording = boot().unwrap();
        let mut memory = crate::keyframes::Memory::new(recording.ram_pages());
        let mut observed = Captured::default();
        for (step, parent) in [(FIRST, None), (SECOND, Some(FIRST))] {
            replay_to(&mut recording, Some(step), &mut observed, boot).unwrap();
            let frame = recording
                .keyframe(&mut crate::state::HashPages, parent)
                .unwrap();
            memory.apply(parent, &frame.pages).unwrap();
            recording.keep_preemption_point(Some(&frame)).unwrap();
        }
        recording.set_preemption_margin(0);
        replay_to(&mut recording, None, &mut observed, || {
            bail!("restarted from boot after taking keyframes")
        })
        .unwrap();
        assert_eq!(observed.0, expected.0);
        assert_eq!(recording.branches(), original.branches());

        // Reconstruct RAM from the final delta. A temporary retry
        // point must not swallow writes since the second keyframe.
        let delta = recording
            .keyframe(&mut crate::state::HashPages, Some(SECOND))
            .unwrap();
        memory.apply(delta.parent, &delta.pages).unwrap();
        let full = original
            .keyframe(&mut crate::state::HashPages, None)
            .unwrap();
        let reference =
            crate::keyframes::Memory::from_pages(&full.pages, original.ram_pages()).unwrap();
        assert!(memory.differing(&reference).is_empty());

        // A recording without keyframes must have a recent stop too.
        let mut unsaved = boot().unwrap();
        unsaved.set_preemption_margin(0);
        let mut observed = Captured::default();
        record_to_exit(&mut unsaved, &mut observed, || {
            bail!("restarted from boot without intermediate keyframes")
        })
        .unwrap();
        assert_eq!(observed.0, expected.0);
        assert_eq!(unsaved.branches(), original.branches());

        // The debugger and inspectors run a live machine directly.
        // Force misses and check that the observer sees each record once.
        let mut live = boot().unwrap();
        live.set_preemption_margin(0);
        let mut observed = Captured::default();
        live.run(None, &mut observed).unwrap();
        assert_eq!(observed.0, expected.0);
        assert_eq!(live.branches(), original.branches());
    }

    #[test]
    fn a_fork_inherits_fixed_preemption() {
        // Fork a fixed run, then compare identities with a run that only
        // delivers timers at exits. Only the fork can share keyframes.
        const STEP: u64 = 10;
        const SEED: u64 = 3;
        let exits = spec();
        let mut fixed = exits.clone();
        fixed.preemption = Preemption::FixedV1;
        let child = fixed.fork(STEP, SEED);
        assert_eq!(child.preemption, Preemption::FixedV1);
        assert_eq!(fixed.same_through(&child), Some(STEP - 1));
        assert_ne!(fixed.id(), exits.id());
        assert_eq!(fixed.same_through(&exits), None);
    }

    #[test]
    fn a_fork_agrees_with_an_unperturbed_parent_until_its_step() {
        // The perturbation can act at the fork step itself, so the last
        // shared step is the one before.
        let parent = spec();
        let fork = perturbed(3, 4855, u64::MAX);
        assert_eq!(parent.same_through(&fork), Some(4854));
        assert_eq!(fork.same_through(&parent), Some(4854));
    }

    #[test]
    fn the_kernel_is_told_the_cpu_count() {
        // The guest kernel reads how many CPUs to report to user space
        // from rewind.cpus= on its command line, after the spec's own.
        let spec = Spec { cores: 4, ..spec() };
        assert_eq!(spec.boot_cmdline(), format!("{BASE_CMDLINE} rewind.cpus=4"));
    }

    #[test]
    fn a_fork_of_an_unperturbed_run_inherits_nothing() {
        // A first-level fork has no earlier perturbation to carry, so its
        // spec is the parent's with only its own schedule and window set.
        let fork = spec().fork(4855, 10);
        assert_eq!(fork, perturbed(10, 4855, u64::MAX));
    }

    #[test]
    fn a_fork_of_a_fork_keeps_its_parents_perturbation_until_its_step() {
        // The parent was forked at 2000 with seed 3; its fork at 4000 with
        // seed 5 carries seed 3 over 2000..4000, so the two are the same
        // run through 3999.
        let parent = spec().fork(2000, 3);
        let child = parent.fork(4000, 5);
        assert_eq!(
            child.inherited_schedules,
            vec![ScheduleSegment {
                seed: 3,
                from: 2000,
                until: 4000,
                stall_max: StallMax::default(),
            }]
        );
        assert_eq!(parent.same_through(&child), Some(3999));
        let grandchild = child.fork(6000, 9);
        assert_eq!(grandchild.inherited_schedules.len(), 2);
        assert_eq!(child.same_through(&grandchild), Some(5999));
        assert_eq!(parent.same_through(&grandchild), Some(3999));
    }

    #[test]
    fn a_fork_before_its_parents_window_inherits_nothing() {
        // Forked at 1000, before the parent's perturbation starts at 2000,
        // the child has no part of it; a parent's narrowed window that ended
        // before the fork step is carried whole.
        let parent = spec().fork(2000, 3);
        let early = parent.fork(1000, 5);
        assert!(early.inherited_schedules.is_empty());
        assert_eq!(parent.same_through(&early), Some(999));
        let narrowed = perturbed(10, 4855, 4918).fork(5000, 2);
        assert_eq!(
            narrowed.inherited_schedules,
            vec![ScheduleSegment {
                seed: 10,
                from: 4855,
                until: 4918,
                stall_max: StallMax::default(),
            }]
        );
    }

    #[test]
    fn a_fork_of_a_fork_agrees_only_until_either_is_perturbed() {
        // A fork of a fork at a later step runs unperturbed until its own
        // step, so it parts from its parent where the parent's
        // perturbation started.
        let parent = perturbed(3, 2000, u64::MAX);
        let later = perturbed(5, 4000, u64::MAX);
        assert_eq!(parent.same_through(&later), Some(1999));
        let earlier = perturbed(5, 1000, u64::MAX);
        assert_eq!(parent.same_through(&earlier), Some(999));
    }

    #[test]
    fn one_seed_over_windows_with_one_start_agrees_until_one_ends() {
        // A seed's choices are a function of the step, so two windows that
        // start together agree until the shorter one ends.
        let narrow = perturbed(3, 2000, 2500);
        let wide = perturbed(3, 2000, u64::MAX);
        assert_eq!(narrow.same_through(&wide), Some(2499));
    }

    #[test]
    fn schedules_that_perturb_nothing_agree_everywhere() {
        // Seed 0 and an empty window are both the unperturbed run.
        assert_eq!(spec().same_through(&spec()), Some(u64::MAX));
        assert_eq!(spec().same_through(&perturbed(3, 10, 10)), Some(u64::MAX));
    }

    #[test]
    fn a_spec_with_no_network_keeps_its_id() {
        // A spec with no network writes no network field, so a run
        // recorded before networks existed keeps its id. A spec with a
        // network writes it, reads back as itself and has another id.
        let plain = spec();
        let json = serde_json::to_value(&plain).unwrap();
        assert!(json.get("network").is_none());
        let mut networked = spec();
        networked.network = Some(Network {
            vlans: vec![1],
            peers: vec![Peer {
                boot: "/nix/store/x-system/init".into(),
                mem_mib: 512,
                vlans: vec![1],
                number: Some(3),
            }],
            number: Some(2),
            latency_ns: Network::DEFAULT_LATENCY_NS,
        });
        let read: Spec = serde_json::from_value(serde_json::to_value(&networked).unwrap()).unwrap();
        assert_eq!(read, networked);
        assert_ne!(networked.id(), plain.id());
    }

    #[test]
    fn a_peer_boots_its_own_program_with_its_own_seed() {
        // A peer runs from the image and kernel of machine 0 but boots its
        // own program as PID 1, with no job of its own. Its network is its
        // own VLANs and number, with no peers. Its seed comes from the
        // run's seed and its index, so two peers differ and the same peer
        // is the same each time.
        let mut run = spec();
        run.seed = 7;
        let peer = Peer {
            boot: "/nix/store/x-system/init".into(),
            mem_mib: 512,
            vlans: vec![1],
            number: None,
        };
        let network = Network {
            vlans: vec![1],
            peers: vec![peer.clone(), peer.clone()],
            number: None,
            latency_ns: Network::DEFAULT_LATENCY_NS,
        };
        let first = run.peer(0, &peer, &network);
        assert_eq!(first.mem_mib, 512);
        assert_eq!(first.kernel, run.kernel);
        assert_eq!(first.job.boot.as_deref(), Some("/nix/store/x-system/init"));
        assert!(first.job.argv.is_empty());
        assert!(first.job.outputs.is_empty());
        let own = first.network.as_ref().expect("a network");
        assert_eq!(own.vlans, vec![1]);
        assert_eq!(own.number(), 2);
        assert!(own.peers.is_empty());
        assert_eq!(run.peer(1, &peer, &network).network.unwrap().number(), 3);
        assert_eq!(first.schedule, 0);
        assert_eq!(first.seed, run.peer(0, &peer, &network).seed);
        assert_ne!(first.seed, run.peer(1, &peer, &network).seed);
        assert_ne!(first.seed, run.seed);
    }

    #[test]
    fn a_turn_at_the_last_step_replaces_it_and_turns_round_trip() {
        // A turn that ended at once is replaced by the turn after it at
        // the same step, so the steps increase. The turns read back from
        // their encoding as they were written.
        let turn = |step, horizon: Option<u64>, frames: usize| rewind_vmm::TurnRecord {
            step,
            horizon,
            frames: (0..frames)
                .map(|seq| rewind_vmm::cluster::Frame {
                    arrival: 1000 + seq as u64,
                    sender: 1,
                    seq: seq as u64,
                    vlan: 1,
                    data: vec![seq as u8; 60],
                })
                .collect(),
        };
        let mut turns = Vec::new();
        push_turn(&mut turns, turn(10, Some(500), 0));
        push_turn(&mut turns, turn(10, Some(900), 2));
        push_turn(&mut turns, turn(20, None, 1));
        assert_eq!(turns.len(), 2);
        assert_eq!((turns[0].step, turns[0].horizon), (10, Some(900)));
        assert_eq!(turns[0].frames.len(), 2);
        assert_eq!(turns[1].step, 20);

        let dir = std::env::temp_dir().join(format!("rewind-turns-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(TURNS), encode_turns(&turns).unwrap()).unwrap();
        assert!(read_turns(&dir, &spec()).unwrap().is_none());
        let mut networked = spec();
        networked.network = Some(Network {
            vlans: vec![1],
            number: None,
            peers: Vec::new(),
            latency_ns: Network::DEFAULT_LATENCY_NS,
        });
        let read = read_turns(&dir, &networked).unwrap().unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(read, turns);
    }

    #[test]
    fn a_spec_at_the_default_stall_max_writes_back_unchanged() {
        // A spec at the default longest stall, a fork's included, writes
        // its stall_max_ns like any other field, reads back as itself and
        // writes back as the same bytes.
        let fork = spec().fork(4855, 10).fork(6000, 3);
        for s in [spec(), fork] {
            let bytes = serde_json::to_vec_pretty(&s).unwrap();
            assert!(String::from_utf8_lossy(&bytes).contains("stall_max_ns"));
            let read: Spec = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(read, s);
            assert_eq!(serde_json::to_vec_pretty(&read).unwrap(), bytes);
        }
    }

    #[test]
    fn a_spec_with_a_stall_max_round_trips_and_forks_inherit_it() {
        // A perturbed spec given a longest stall writes it in nanoseconds,
        // reads back as itself and has another id. Schedule 0 never
        // stalls, so an unperturbed spec stays at the default. A fork's
        // own window takes the default unless given another, as its seed
        // does, while the window it inherits keeps its maximum, and two
        // forks at one step under different maxima part where their
        // windows start.
        let max: StallMax = "50ms".parse().unwrap();
        let long = perturbed(3, 2000, u64::MAX).with_stall_max(max);
        let json = serde_json::to_value(&long).unwrap();
        assert_eq!(json["stall_max_ns"], 50_000_000);
        let read: Spec = serde_json::from_value(json).unwrap();
        assert_eq!(read, long);
        assert_ne!(long.id(), perturbed(3, 2000, u64::MAX).id());
        assert!(spec().with_stall_max(max).stall_max.is_default());

        // A fork inherits the parent's window with its maximum.
        let short = long.fork(4000, 5);
        assert!(short.stall_max.is_default());
        assert_eq!(short.inherited_schedules[0].stall_max, max);
        assert_eq!(long.same_through(&short), Some(3999));
        let json = serde_json::to_value(&short).unwrap();
        assert_eq!(json["inherited_schedules"][0]["stall_max_ns"], 50_000_000);
        assert_eq!(serde_json::from_value::<Spec>(json).unwrap(), short);

        // Forks at one step under two maxima part there.
        let also_long = long.fork(4000, 5).with_stall_max(max);
        assert_eq!(also_long.stall_max, max);
        assert_eq!(short.same_through(&also_long), Some(3999));
    }

    #[test]
    fn other_inputs_never_agree() {
        // A different RNG seed is a different run from boot.
        let other = Spec { seed: 1, ..spec() };
        assert_eq!(spec().same_through(&other), None);
    }

    /// The id a test gives the run it calls `name`: `name` itself when it
    /// is an id, else its bytes in hex, padded to an id's length.
    pub(crate) fn id(name: &str) -> RunId {
        RunId::parse(name).unwrap_or_else(|| {
            let hex: String = name.bytes().map(|b| format!("{b:02x}")).collect();
            RunId::parse(&format!("{hex:0>width$}", width = ID_LEN))
                .expect("a test run's name is at most 8 bytes")
        })
    }

    /// A manifest for run `id` named `name`, made at `created`.
    pub(crate) fn manifest(id: &str, name: &str, created: u64) -> Manifest {
        Manifest {
            version: MANIFEST_VERSION,
            id: self::id(id),
            name: name.into(),
            created,
            source: Source::Image { root: "/".into() },
            spec: spec(),
            parent: None,
            shared_keyframes: None,
            outcome: None,
            verdict: Verdict::Unfinished,
            trace_hash: None,
            first_difference: None,
            recorded_by: crate::VERSION.into(),
            peer_of: None,
        }
    }

    /// A run directory under `runs` holding `manifest` and a trace of one
    /// write of `text` at each of `steps`.
    fn write_run(runs: &Path, manifest: &Manifest, steps: &[u64], text: &[u8]) -> PathBuf {
        let dir = runs.join(&manifest.id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(MANIFEST), serde_json::to_vec(manifest).unwrap()).unwrap();
        write_trace(&dir, steps, text);
        dir
    }

    /// Writes `dir`'s trace: one write of `text` at each of `steps`, each
    /// stamped with a clock one past its step.
    fn write_trace(dir: &Path, steps: &[u64], text: &[u8]) {
        const OUTPUT: u16 = 2;
        const STDOUT: u32 = 1;
        let len = (rewind_trace::HEADER_LEN + text.len()) as u32;
        let mut record = Vec::new();
        record.extend_from_slice(&len.to_le_bytes());
        record.extend_from_slice(&OUTPUT.to_le_bytes());
        record.extend_from_slice(&0u16.to_le_bytes());
        record.extend_from_slice(&7u32.to_le_bytes());
        record.extend_from_slice(&7u32.to_le_bytes());
        record.extend_from_slice(&STDOUT.to_le_bytes());
        record.extend_from_slice(text);
        let mut writer = TraceWriter::new(fs::File::create(dir.join(TRACE)).unwrap());
        for step in steps {
            let stamped = rewind_trace::stamped(&record, *step + 1);
            writer.record(*step, &stamped).unwrap();
        }
        writer.finish().unwrap();
    }

    /// A fresh runs directory for one test.
    fn runs_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rewind-run-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A finished run in a fresh home named `name`, with a keyframe of its
    /// own at step 4, and the home.
    fn run_with_a_keyframe(name: &str) -> (PathBuf, Home, PathBuf, Manifest) {
        let root = runs_dir(name);
        let home = Home::at(root.clone()).unwrap();
        let mut m = manifest("abc", "r", 0);
        m.outcome = Some(RunOutcome {
            stop: rewind_trace::stop::Stop::PoweredOff,
            step: 9,
            virtual_ns: 0,
            status: Some(0),
            wall_ms: 0,
        });
        let dir = write_run(&home.runs(), &m, &[3, 5, 9], b"a");
        let mut kf = rewind_vmm::snapshot::Keyframe::default();
        kf.step = 4;
        crate::keyframes::save(&dir, &kf).unwrap();
        (root, home, dir, m)
    }

    #[test]
    fn keyframes_are_added_only_to_a_run_without_them() {
        // A finished run that took keyframes as it executed: adding
        // keyframes runs nothing, which this spec, with no kernel to boot,
        // would fail at, and leaves the run as it was.
        let (root, home, dir, m) = run_with_a_keyframe("add-keyframes");
        crate::keyframes::mark_taken(&dir).unwrap();
        let trace = fs::read(dir.join(TRACE)).unwrap();

        let run = Run::open(&dir).unwrap().add_keyframes(&home).unwrap();
        assert_eq!(run.manifest, m);
        assert_eq!(fs::read(dir.join(TRACE)).unwrap(), trace);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn keyframes_are_added_to_a_run_with_one_kept_where_it_was_looked_inside() {
        // A finished run whose one keyframe was kept where something looked
        // inside it, as at a check run's job exit: adding keyframes
        // executes the run again, which this spec, with no kernel to boot,
        // fails at, and the run's trace stays as it was.
        let (root, home, dir, _) = run_with_a_keyframe("add-keyframes-kept");
        let trace = fs::read(dir.join(TRACE)).unwrap();

        assert!(Run::open(&dir).unwrap().add_keyframes(&home).is_err());
        assert_eq!(fs::read(dir.join(TRACE)).unwrap(), trace);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_run_reads_its_trace_once() {
        // A run's trace file is read the first time trace(), records() or
        // records_after() needs it. Writes a trace of three events, reads
        // it, replaces the file with another, and checks the open Run
        // still answers from the first while a Run opened anew reads the
        // second.
        let runs = runs_dir("trace-once");
        let dir = write_run(&runs, &manifest("r", "r", 0), &[3, 5, 9], b"a");
        let run = Run::open(&dir).unwrap();
        assert_eq!(run.trace().unwrap().events.len(), 3);
        assert_eq!(run.records_after(4).unwrap().len(), 2);

        write_trace(&dir, &[1], b"b");
        assert_eq!(run.trace().unwrap().events.len(), 3);
        assert_eq!(run.records().unwrap().len(), 3);
        assert_eq!(run.records_after(4).unwrap().len(), 2);
        assert_eq!(Run::open(&dir).unwrap().trace().unwrap().events.len(), 1);
        fs::remove_dir_all(&runs).unwrap();
    }

    #[test]
    fn a_run_reads_its_output_lines_from_its_trace_file() {
        // Tests that output_lines() reads a run's lines from its trace
        // file up to a step. Writes a trace of three one-line writes,
        // then asks for the lines up to the second write's step and for
        // them all.
        let runs = runs_dir("output-lines");
        let dir = write_run(&runs, &manifest("r", "r", 0), &[3, 5, 9], b"a\n");
        let run = Run::open(&dir).unwrap();
        let steps_until = |until: Option<u64>| {
            let mut steps = Vec::new();
            run.output_lines(until, &mut |line| steps.push(line.step))
                .unwrap();
            steps
        };

        assert_eq!(steps_until(Some(5)), [3, 5]);
        assert_eq!(steps_until(None), [3, 5, 9]);
        fs::remove_dir_all(&runs).unwrap();
    }

    #[test]
    fn a_finished_run_s_log_goes_to_the_step_its_machine_stopped_on() {
        // Tests that output_lines() takes a finished run's end from its
        // outcome and not from its last event. The run's last write is at
        // step 9 and its machine stopped at step 10: the lines up to step
        // 10 are all three, and step 11 is refused with nothing read.
        const STOPPED_AT: u64 = 10;
        let runs = runs_dir("output-lines-finished");
        let mut finished = manifest("r", "r", 0);
        finished.outcome = Some(RunOutcome {
            stop: rewind_trace::stop::Stop::PoweredOff,
            step: STOPPED_AT,
            virtual_ns: 0,
            status: Some(0),
            wall_ms: 0,
        });
        let dir = write_run(&runs, &finished, &[3, 5, 9], b"a\n");
        let run = Run::open(&dir).unwrap();

        let mut steps = Vec::new();
        run.output_lines(Some(STOPPED_AT), &mut |line| steps.push(line.step))
            .unwrap();
        assert_eq!(steps, [3, 5, 9]);

        let mut lines_read = 0;
        let past = run.output_lines(Some(STOPPED_AT + 1), &mut |_| lines_read += 1);
        assert!(past.is_err());
        assert_eq!(lines_read, 0);
        fs::remove_dir_all(&runs).unwrap();
    }

    #[test]
    fn an_unfinished_run_s_first_lines_are_read_without_its_whole_trace() {
        // Tests that output_lines() up to a step of a run with no outcome,
        // one still executing or interrupted, reads the trace file as far
        // as the step and does not decode the trace to learn where the
        // run ends. The run has writes at steps 3, 5 and 9: the lines up
        // to step 5 come, and the run holds neither its trace nor its
        // records after. A step past the last event is refused once the
        // records run out.
        let runs = runs_dir("output-lines-unfinished");
        let dir = write_run(&runs, &manifest("r", "r", 0), &[3, 5, 9], b"a\n");
        let run = Run::open(&dir).unwrap();
        assert!(run.manifest.outcome.is_none());

        let mut steps = Vec::new();
        run.output_lines(Some(5), &mut |line| steps.push(line.step))
            .unwrap();
        assert_eq!(steps, [3, 5]);
        assert!(run.trace.get().is_none() && run.records.get().is_none());

        let past = run.output_lines(Some(10), &mut |_| {}).unwrap_err();
        assert_eq!(
            past.to_string(),
            format!(
                "run {} ends at step 9, so step 10 is past its end",
                run.manifest.id
            )
        );
        assert!(run.trace.get().is_none() && run.records.get().is_none());
        fs::remove_dir_all(&runs).unwrap();
    }

    #[test]
    fn a_run_is_found_by_path_id_prefix_or_name() {
        // find() over a home of runs: 8fd5 named mylib, 8f00 named 8f,
        // a1b2 named a, and b000 named with 8fd5's id. A path, a full id or a unique prefix finds
        // its run; a name finds its run over the ids it starts; a prefix
        // two ids share, or one nothing has, is an error. A full id finds
        // its own run even when b000 is named with it.
        let root = runs_dir("find");
        let home = Home::at(root.clone()).unwrap();
        let runs = home.runs();
        let id = |run: Result<Run>| run.unwrap().manifest.id;
        write_run(&runs, &manifest("8fd5378ddf70075e", "mylib", 1), &[3], b"a");
        write_run(&runs, &manifest("8f00aaaaaaaaaaaa", "8f", 2), &[3], b"a");
        write_run(&runs, &manifest("a1b2c3d4e5f60718", "a", 3), &[3], b"a");
        write_run(
            &runs,
            &manifest("b000000000000000", "8fd5378ddf70075e", 4),
            &[3],
            b"a",
        );

        let dir = runs.join("8fd5378ddf70075e");
        assert_eq!(
            id(Run::find(&home, dir.to_str().unwrap())),
            "8fd5378ddf70075e"
        );
        assert_eq!(id(Run::find(&home, "8fd5378ddf70075e")), "8fd5378ddf70075e");
        assert_eq!(id(Run::find(&home, "8fd5")), "8fd5378ddf70075e");
        assert_eq!(id(Run::find(&home, "mylib")), "8fd5378ddf70075e");
        assert_eq!(id(Run::find(&home, "8f")), "8f00aaaaaaaaaaaa");
        assert_eq!(id(Run::find(&home, "a")), "a1b2c3d4e5f60718");
        assert_eq!(id(Run::find(&home, "8f0")), "8f00aaaaaaaaaaaa");
        assert_eq!(
            Run::find(&home, "c").err().unwrap().to_string(),
            "no run matches \"c\"; see `rewind ls`"
        );
        write_run(&runs, &manifest("8f01bbbbbbbbbbbb", "other", 5), &[3], b"a");
        assert_eq!(
            Run::find(&home, "8f0").err().unwrap().to_string(),
            "2 runs match \"8f0\"; give more of the id:\n  \
             8f01bbbbbbbbbbbb  other\n  \
             8f00aaaaaaaaaaaa  8f"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_peer_is_found_under_its_run() {
        // find() of `<run>/peers/<i>`: the run is found as find() finds
        // it alone, by `@`, name or id, and then its peer `i`. A peer the
        // run does not have is an error that names the run. The manifest
        // of the peer reads back with `peer_of`.
        let root = runs_dir("peers");
        let home = Home::at(root.clone()).unwrap();
        let run = manifest("aaaa000000000000", "net", 1);
        let dir = write_run(&home.runs(), &run, &[3], b"a");
        let mut peer = manifest("bbbb000000000000", "net-peer0", 1);
        peer.peer_of = Some(PeerOf {
            run: run.id.clone(),
            index: 0,
        });
        let peer_dir = peer_dir(&dir, 0);
        fs::create_dir_all(&peer_dir).unwrap();
        fs::write(peer_dir.join(MANIFEST), serde_json::to_vec(&peer).unwrap()).unwrap();
        write_trace(&peer_dir, &[3], b"b");

        for what in ["@/peers/0", "net/peers/0", "aaaa/peers/0"] {
            let found = Run::find(&home, what).unwrap();
            assert_eq!(found.manifest.id, peer.id, "{what}");
            assert_eq!(found.manifest.peer_of, peer.peer_of, "{what}");
            assert_eq!(found.dir, peer_dir, "{what}");
        }
        assert_eq!(
            Run::find(&home, "@/peers/1").err().unwrap().to_string(),
            "run aaaa000000000000 has no peer 1"
        );
        assert_eq!(Run::find(&home, "@").unwrap().manifest.id, run.id);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_newest_runs_are_found_by_at_and_a_name_by_its_newest() {
        // find() over a home of three runs: two named mylib, made at 1 and
        // 3, and one named other, made at 2. `@` and `@1` are the newest,
        // `@2` and `@3` the ones before it, and past the oldest is an
        // error. A name two runs share finds the newer of them.
        let root = runs_dir("newest");
        let home = Home::at(root.clone()).unwrap();
        let runs = home.runs();
        let id = |what: &str| Run::find(&home, what).unwrap().manifest.id;
        write_run(&runs, &manifest("aaaa000000000000", "mylib", 1), &[3], b"a");
        write_run(&runs, &manifest("bbbb000000000000", "other", 2), &[3], b"a");
        write_run(&runs, &manifest("cccc000000000000", "mylib", 3), &[3], b"a");

        assert_eq!(id("@"), "cccc000000000000");
        assert_eq!(id("@1"), "cccc000000000000");
        assert_eq!(id("@2"), "bbbb000000000000");
        assert_eq!(id("@3"), "aaaa000000000000");
        assert_eq!(
            Run::find(&home, "@4").err().unwrap().to_string(),
            "there are 3 runs, so @4 is past the oldest; see `rewind ls`"
        );
        assert_eq!(
            Run::find(&home, "@0").err().unwrap().to_string(),
            "@0 names no run: @ or @1 is the newest, @2 the one before it"
        );
        assert_eq!(id("mylib"), "cccc000000000000");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn runs_whose_manifests_do_not_read_are_listed_apart() {
        // A home with one run, a directory whose manifest another build
        // wrote with other fields, and one with no manifest at all: the
        // run is listed, the two others are unreadable with the parser's
        // reason, and either is found by its id or a prefix of it. A
        // directory a process is executing into has no manifest yet and
        // is neither.
        let root = runs_dir("unreadable");
        let home = Home::at(root.clone()).unwrap();
        let runs = home.runs();
        write_run(&runs, &manifest("aaaa000000000000", "good", 1), &[3], b"a");
        fs::create_dir_all(runs.join("bbbb000000000000")).unwrap();
        fs::write(runs.join("bbbb000000000000").join(MANIFEST), b"{}").unwrap();
        fs::create_dir_all(runs.join("cccc000000000000")).unwrap();
        let making = runs.join("dddd000000000000");
        fs::create_dir_all(&making).unwrap();
        let _executing = lock_executing(&making).unwrap();

        let listing = Run::list_all(&home).unwrap();
        let ids: Vec<&str> = listing
            .runs
            .iter()
            .map(|r| r.manifest.id.as_str())
            .collect();
        assert_eq!(ids, vec!["aaaa000000000000"]);
        let mut unreadable: Vec<&str> = listing.unreadable.iter().map(|u| u.id.as_str()).collect();
        unreadable.sort();
        assert_eq!(unreadable, vec!["bbbb000000000000", "cccc000000000000"]);
        let bad = listing
            .unreadable
            .iter()
            .find(|u| u.id == "bbbb000000000000")
            .unwrap();
        assert!(bad.reason.contains("missing field"), "{}", bad.reason);

        assert_eq!(
            Run::find_unreadable(&home, "bbbb000000000000").unwrap().id,
            "bbbb000000000000"
        );
        assert_eq!(
            Run::find_unreadable(&home, "ccc").unwrap().id,
            "cccc000000000000"
        );
        assert!(Run::find_unreadable(&home, "aaaa").is_none());
        assert!(Run::find_unreadable(&home, "dddd").is_none());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_step_past_the_end_of_a_run_is_refused() {
        // A finished run ends at its outcome's step, after its last event;
        // a run that never finished, at its last event. Steps up to the
        // end are taken, and the one after it refused with both named.
        let root = runs_dir("past-end");
        let home = Home::at(root.clone()).unwrap();
        let mut finished = manifest("aaaa000000000000", "finished", 1);
        finished.outcome = Some(RunOutcome {
            stop: rewind_trace::stop::Stop::PoweredOff,
            step: 12,
            virtual_ns: 0,
            status: Some(0),
            wall_ms: 0,
        });
        let dir = write_run(&home.runs(), &finished, &[3, 5, 9], b"a");
        let run = Run::open(&dir).unwrap();
        assert_eq!(run.last_step().unwrap(), 12);
        assert_eq!(run.check_step(12).unwrap(), 12);
        assert_eq!(
            run.check_step(13).unwrap_err().to_string(),
            "run aaaa000000000000 ends at step 12, so step 13 is past its end"
        );

        let dir = write_run(
            &home.runs(),
            &manifest("bbbb000000000000", "cut", 2),
            &[3, 5, 9],
            b"a",
        );
        let run = Run::open(&dir).unwrap();
        assert_eq!(run.last_step().unwrap(), 9);
        assert!(run.check_step(10).is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn of_executions_making_one_run_directory_exactly_one_made_it() {
        // Threads make the same run directory at once, in a runs directory
        // not yet there: one finds it made by itself, the rest find it
        // there. A directory made before any of them is found by all.
        const THREADS: usize = 8;
        let root = runs_dir("make-run-dir");
        let dir = root.join("runs").join("aaaa000000000000");
        let made: Vec<RunDir> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..THREADS)
                .map(|_| scope.spawn(|| make_run_dir(&dir).unwrap()))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(made.iter().filter(|m| **m == RunDir::Made).count(), 1);
        assert_eq!(make_run_dir(&dir).unwrap(), RunDir::Found);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn created_lists_the_runs_noted_in_order() {
        // Runs noted from two threads are all listed, each thread's in the
        // order it noted them.
        let created = Created::new();
        let (a, b, c) = (
            id("aaaa000000000000"),
            id("bbbb000000000000"),
            id("cccc000000000000"),
        );
        std::thread::scope(|scope| {
            scope.spawn(|| {
                created.note(&a);
                created.note(&b);
            });
            scope.spawn(|| created.note(&c));
        });
        let ids = created.ids();
        assert_eq!(ids.len(), 3);
        let at = |x: &RunId| ids.iter().position(|i| i == x).unwrap();
        assert!(at(&a) < at(&b));
        assert!(ids.contains(&c));
    }

    #[test]
    fn a_fork_whose_machine_does_not_build_leaves_no_run_behind() {
        // A fork that fails before its machine runs never started, so it
        // must not be listed as an interrupted run. Forks a finished parent
        // twice with specs no machine is built from: one whose initramfs is
        // not there, so its config does not read, and one whose initramfs
        // reads but whose kernel is not there, so the boot fails, whether
        // or not this host has KVM. Each execution must fail and leave the
        // runs directory holding the parent alone.
        const FORK_STEP: u64 = 5;
        let root = runs_dir("unbuilt-fork");
        let home = Home::at(root.clone()).unwrap();
        let mut parent = manifest("aaaa000000000000", "parent", 1);
        parent.outcome = Some(RunOutcome {
            stop: rewind_trace::stop::Stop::PoweredOff,
            step: 12,
            virtual_ns: 0,
            status: Some(0),
            wall_ms: 0,
        });
        write_run(&home.runs(), &parent, &[3, 5, 9], b"a");
        let initrd = root.join("initrd");
        fs::write(&initrd, b"").unwrap();
        let unbootable = [
            perturbed(3, FORK_STEP, u64::MAX),
            Spec {
                initrd,
                ..perturbed(4, FORK_STEP, u64::MAX)
            },
        ];

        // Each fork is refused, and the runs directory still lists only
        // the parent.
        for spec in unbootable {
            let fork = Run::execute(
                &home,
                "fork".into(),
                parent.source.clone(),
                spec,
                Start::Fork {
                    parent: parent.id.clone(),
                    step: FORK_STEP,
                },
                Execution {
                    echo: Echo::Quiet,
                    keyframes: Keyframes::Take,
                    limit: TimeLimit::None,
                    store: RestoreStore::Own,
                    handoff: None,
                    created: None,
                    at_exit: None,
                },
            );
            assert!(fork.is_err());
            let runs: Vec<_> = fs::read_dir(home.runs())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(runs, vec![std::ffi::OsString::from(parent.id.as_str())]);
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_fork_given_a_shared_store_opens_none_of_its_own() {
        // A parent with a keyframe before the fork step that names a page
        // no store holds, forked twice: once restoring out of a shared
        // store kept elsewhere, once out of a store of its own. Both
        // restores fail at the missing page, before any guest code runs,
        // whether or not this host has KVM. Only the fork with a store of
        // its own opens one under the home, which creates the home's
        // store directory.
        const FORK_STEP: u64 = 5;
        const KEYFRAME_STEP: u64 = 4;
        const MISSING_PAGE: [u8; 32] = [0x5A; 32];
        let root = runs_dir("shared-store-fork");
        let home = Home::at(root.clone()).unwrap();

        // A parent whose spec names a kernel and an initramfs that read,
        // so its fork's config builds; the kernel never boots.
        let initrd = root.join("initrd");
        fs::write(&initrd, b"").unwrap();
        let kernel = root.join("kernel");
        fs::write(&kernel, b"").unwrap();
        let mut parent = manifest("bbbb000000000000", "parent", 1);
        parent.spec.kernel = kernel;
        parent.spec.initrd = initrd;
        parent.outcome = Some(RunOutcome {
            stop: rewind_trace::stop::Stop::PoweredOff,
            step: 12,
            virtual_ns: 0,
            status: Some(0),
            wall_ms: 0,
        });
        let dir = write_run(&home.runs(), &parent, &[3, 5, 9], b"a");
        let mut kf = rewind_vmm::snapshot::Keyframe::default();
        kf.step = KEYFRAME_STEP;
        kf.pages = vec![(0, MISSING_PAGE)];
        crate::keyframes::save(&dir, &kf).unwrap();
        crate::keyframes::mark_taken(&dir).unwrap();
        let shared = Store::open(&root.join("shared-store")).unwrap();

        // Forks the parent at FORK_STEP, restoring out of `store`.
        let fork = |store: RestoreStore| {
            Run::execute(
                &home,
                "fork".into(),
                parent.source.clone(),
                parent.spec.fork(FORK_STEP, 3),
                Start::Fork {
                    parent: parent.id.clone(),
                    step: FORK_STEP,
                },
                Execution {
                    echo: Echo::Quiet,
                    keyframes: Keyframes::Skip,
                    limit: TimeLimit::None,
                    store,
                    handoff: None,
                    created: None,
                    at_exit: None,
                },
            )
        };

        // The fork given the shared store leaves the home without one.
        assert!(fork(RestoreStore::Shared(&shared)).is_err());
        assert!(!home.store().exists());

        // The fork given none opens the home's.
        assert!(fork(RestoreStore::Own).is_err());
        assert!(home.store().exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_ambiguous_prefix_lists_the_newest_five_matches() {
        // Seven runs whose ids start with 8f, made at 0 to 6: the error
        // names the five newest, newest first, and counts the rest.
        let root = runs_dir("ambiguous");
        let home = Home::at(root.clone()).unwrap();
        for i in 0..7u64 {
            let id = format!("8f{i:014}");
            write_run(
                &home.runs(),
                &manifest(&id, &format!("r{i}"), i),
                &[3],
                b"a",
            );
        }
        assert_eq!(
            Run::find(&home, "8f").err().unwrap().to_string(),
            "7 runs match \"8f\"; give more of the id:\n  \
             8f00000000000006  r6\n  \
             8f00000000000005  r5\n  \
             8f00000000000004  r4\n  \
             8f00000000000003  r3\n  \
             8f00000000000002  r2\n  \
             and 2 more"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_replay_by_the_recording_build_blames_the_host() {
        // A replay that went another way under the build that recorded
        // the run says the run is not deterministic on this host and how
        // to find out why; under another build it blames the builds.
        let id = id("a");
        let same = went_another_way_words(&id, 311, "0.9.0 (abc)", "0.9.0 (abc)");
        assert!(same.contains(rewind_trace::WENT_ANOTHER_WAY), "{same}");
        assert!(same.contains("not deterministic on this host"), "{same}");
        assert!(same.contains("--bisect"), "{same}");
        assert!(same.contains("rewind bugreport"), "{same}");
        assert!(!same.contains("this build"), "{same}");
        let other = went_another_way_words(&id, 311, "0.8.1 (def)", "0.9.0 (abc)");
        assert!(other.contains(rewind_trace::WENT_ANOTHER_WAY), "{other}");
        assert!(other.contains("0.8.1 (def)"), "{other}");
        assert!(other.contains("record the run again"), "{other}");
    }

    #[test]
    fn a_replay_by_another_build_names_both_and_blames_neither() {
        // Under another build a replay that differs may be the run's
        // doing or the builds': the words name both builds, say how to
        // tell which, and neither call the run not deterministic nor send
        // the reader to --bisect, which compares two replays by this build.
        let id = id("a");
        assert_eq!(Builds::of("0.9.0 (abc)", "0.9.0 (abc)"), Builds::Same);
        assert_eq!(Builds::of("0.8.1 (def)", "0.9.0 (abc)"), Builds::Other);
        let cause = another_way_cause("0.8.1 (def)", "0.9.0 (abc)");
        assert!(
            cause.contains("rewind 0.8.1 (def) recorded the run"),
            "{cause}"
        );
        assert!(cause.contains("this is rewind 0.9.0 (abc)"), "{cause}");
        assert!(!cause.contains("not deterministic"), "{cause}");
        let next = another_way_next(&id, "0.8.1 (def)", "0.9.0 (abc)");
        assert!(
            next.contains("Replay the run with rewind 0.8.1 (def)"),
            "{next}"
        );
        assert!(next.contains("record the run again"), "{next}");
        assert!(!next.contains("--bisect"), "{next}");
        let other = went_another_way_words(&id, 311, "0.8.1 (def)", "0.9.0 (abc)");
        assert!(other.contains(&cause) && other.contains(&next), "{other}");
        assert!(!other.contains("--bisect"), "{other}");
        let same = another_way_next(&id, "0.9.0 (abc)", "0.9.0 (abc)");
        assert!(same.contains("--bisect"), "{same}");
    }

    #[test]
    fn a_manifest_names_the_rewind_that_recorded_it() {
        // A run's manifest names the rewind that recorded it by its
        // version and the commit it was built from; one without that name
        // does not read.
        assert!(crate::VERSION.starts_with(env!("CARGO_PKG_VERSION")));
        let m = manifest("c", "r", 0);
        let json = serde_json::to_value(&m).unwrap();
        assert_eq!(json["recorded_by"], crate::VERSION);

        let mut older = json;
        older.as_object_mut().unwrap().remove("recorded_by");
        assert!(serde_json::from_value::<Manifest>(older).is_err());
    }
}
