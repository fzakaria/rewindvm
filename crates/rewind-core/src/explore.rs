//! Coverage-guided warm cluster exploration over a pool of worker processes.
//!
//! Each worker runs in its own OS process (`rewind cluster _explore-worker`),
//! away from the others' Linux `mmap_lock` and KVM MMU notifier traffic. It
//! boots the cluster once up to `root_until_ns`, takes one in-RAM
//! [`Cluster::checkpoint`] there, and then runs lineages: rewind to the root,
//! and for each [`LineageStep`] run to its virtual time and branch there in
//! place ([`Cluster::branch_in_place`]). A lineage is the whole of a run's
//! reproduction, and running one takes no checkpoint beyond the root's.
//!
//! As a lineage runs, the worker reads the nodes' coverage regions straight
//! from guest memory at every sample, so the host learns which (node, point,
//! bucket) features the run set and when each first appeared, at no cost to
//! the guest. The pool keeps a virgin map of the features all its workers'
//! runs have set, and a corpus of the runs that set new ones:
//!
//! - **Flat**: every run is a branch of the root with a new seed and
//!   schedule, a seed sweep.
//! - **Guided**: after a first wave like flat's, every run forks a corpus
//!   entry at a virtual time along it, chosen near where the entry found its
//!   new features or anywhere after its own fork, with a new seed and
//!   schedule and sometimes BUGGIFY, nemesis or one BUGGIFY site flipped.
//!   Entries holding features few runs reach, and entries picked less, are
//!   picked more. A child joins the corpus only if it reaches something new.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rewind_trace::cluster::{ClusterSpecFile, ClusterVerdict};
use rewind_trace::verdict::Verdict;
use rewind_vmm::cluster::{
    BranchConfig, Cluster, ClusterCheckpointId, ClusterConfig, ClusterNodeConfig, ClusterOutcome,
    ClusterStop, NodeRole, StopWhen,
};
use rewind_vmm::coverage::{Coverage, KIND_BUGGIFY, KIND_MAX, KIND_PROBE, RegionStats, STATE_ACTIVE};
use rewind_vmm::disk::DiskFaultConfig;
use rewind_vmm::net::{ClogMode, FaultKind, LinkOverride, NemesisConfig, NetSwitchConfig};
use rewind_vmm::{ClockSource, CpuModel, DirtyLog};
use serde::{Deserialize, Serialize};

use crate::cluster::{
    ClusterRunOptions, InMemoryJudgeObserver, LifecycleResetKind, PreparedClusterTemplate,
    TracedLogLine, TracedNetEvent, append_cluster_stop_failure, format_reason,
    judge_cluster_node_with_assertions,
};
pub use crate::coverage::EdgeBuckets;
use crate::coverage::{Feature, Point, Virgin, cluster_features_with};
use crate::home::{Guest, Home};
use crate::run::Keyframes;

const FRAME_MAGIC: [u8; 4] = *b"RWE3";
const WORKER_ACTIVE_ENV: &str = "REWIND_EXPLORE_WORKER_ACTIVE";

/// An immediate cluster fault applied at a [`LineageStep`]'s branch moment.
/// Externally tagged so it round-trips cleanly through both bincode (worker
/// IPC) and JSON (`ExploreReport`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchFault {
    Partition { groups: Vec<Vec<usize>> },
    AsymmetricPartition { blocked: Vec<(usize, usize)> },
    Heal,
    Pause { node: usize },
    Resume { node: usize },
    ClogNode { node: usize, until_ns: u64 },
    UnclogAll,
    Crash { node: usize },
    Restart { node: usize },
    StepClock { node: usize, delta_ns: u64 },
    SetClockDrift { node: usize, drift_ppm: i32 },
}

impl BranchFault {
    pub fn to_fault_kind(&self) -> FaultKind {
        match self {
            BranchFault::Partition { groups } => FaultKind::Partition {
                groups: groups.clone(),
            },
            BranchFault::AsymmetricPartition { blocked } => FaultKind::AsymmetricPartition {
                blocked: blocked.clone(),
            },
            BranchFault::Heal => FaultKind::Heal,
            BranchFault::Pause { node } => FaultKind::Pause { node: *node },
            BranchFault::Resume { node } => FaultKind::Resume { node: *node },
            BranchFault::ClogNode { node, until_ns } => FaultKind::ClogNode {
                node: *node,
                until_ns: *until_ns,
                mode: ClogMode::All,
            },
            BranchFault::UnclogAll => FaultKind::UnclogAll,
            BranchFault::Crash { node } => FaultKind::Crash { node: *node },
            BranchFault::Restart { node } => FaultKind::Restart { node: *node },
            BranchFault::StepClock { node, delta_ns } => FaultKind::StepClock {
                node: *node,
                delta_ns: *delta_ns,
            },
            BranchFault::SetClockDrift { node, drift_ppm } => FaultKind::SetClockDrift {
                node: *node,
                drift_ppm: *drift_ppm,
            },
        }
    }

    pub fn from_fault_kind(kind: &FaultKind) -> Option<Self> {
        match kind {
            FaultKind::Partition { groups } => Some(BranchFault::Partition {
                groups: groups.clone(),
            }),
            FaultKind::AsymmetricPartition { blocked } => Some(BranchFault::AsymmetricPartition {
                blocked: blocked.clone(),
            }),
            FaultKind::Heal => Some(BranchFault::Heal),
            FaultKind::Pause { node } => Some(BranchFault::Pause { node: *node }),
            FaultKind::Resume { node } => Some(BranchFault::Resume { node: *node }),
            FaultKind::ClogNode {
                node,
                until_ns,
                mode: ClogMode::All,
            } => Some(BranchFault::ClogNode {
                node: *node,
                until_ns: *until_ns,
            }),
            FaultKind::UnclogAll => Some(BranchFault::UnclogAll),
            FaultKind::Crash { node } => Some(BranchFault::Crash { node: *node }),
            FaultKind::Restart { node } => Some(BranchFault::Restart { node: *node }),
            FaultKind::StepClock { node, delta_ns } => Some(BranchFault::StepClock {
                node: *node,
                delta_ns: *delta_ns,
            }),
            FaultKind::SetClockDrift { node, drift_ppm } => Some(BranchFault::SetClockDrift {
                node: *node,
                drift_ppm: *drift_ppm,
            }),
            _ => None,
        }
    }
}

/// One step of a run's lineage: from cluster virtual time `from_ns` on, the
/// cluster runs under this seed and schedule, with BUGGIFY and the nemesis
/// on or off, these BUGGIFY sites forced, and these immediate or delayed faults
/// applied. The first step is at the root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageStep {
    pub from_ns: u64,
    pub seed: u64,
    pub schedule: u64,
    #[serde(default)]
    pub buggify: bool,
    #[serde(default)]
    pub nemesis: bool,
    /// BUGGIFY sites, by name hash, forced on or off. (Every field is
    /// always written: the worker IPC is bincode, which a skipped field
    /// would misalign.)
    #[serde(default)]
    pub force_buggify: Vec<(u64, bool)>,
    /// Structured fault actions applied immediately at `from_ns`.
    #[serde(default)]
    pub faults: Vec<BranchFault>,
    /// Follow-up fault actions scheduled relative to `from_ns` as `(delay_ns, fault)`.
    #[serde(default)]
    pub delayed_faults: Vec<(u64, BranchFault)>,
}

/// How one run ended.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BranchOutcome {
    /// The last step's seed and schedule.
    pub seed: u64,
    pub schedule: u64,
    pub passed: bool,
    pub stop: ClusterStop,
    pub cluster_ns: u64,
    pub cluster_step: u64,
    pub wall_ms: u64,
    pub rewind_us: u64,
    pub pages_rewritten: usize,
    pub failure_reasons: Vec<String>,
    /// Steps after the first: 0 for a branch of the root.
    pub depth: usize,
    /// The run's whole reproduction, from the root checkpoint.
    pub lineage: Vec<LineageStep>,
    /// (node, point, bucket) features the run set.
    #[serde(default)]
    pub features: usize,
    /// Of those, the ones no earlier run had set.
    #[serde(default)]
    pub new_features: usize,
    /// The corpus entry the run became, if it reached something new.
    #[serde(default)]
    pub corpus_entry: Option<usize>,
    /// Milliseconds into the exploration the run ended.
    #[serde(default)]
    pub at_ms: u64,
    /// True when the run was cut short by the search's global `time_budget`
    /// after already observing an independent guest failure (e.g. a failed
    /// assertion), so reproduction/minimization matches the guest failures
    /// without requiring the artificial budget timeout stop. Every field is
    /// always serialized because worker IPC uses positional bincode framing.
    #[serde(default)]
    pub budget_cutoff: bool,
    /// Why the run could not be run to its end, if Rewind itself failed
    /// (the guest neither passed nor failed); its lineage reproduces it.
    #[serde(default)]
    pub error: Option<String>,
}

impl BranchOutcome {
    /// A run Rewind failed to make, `error` saying why.
    fn errored(lineage: Vec<LineageStep>, error: String) -> BranchOutcome {
        let last = lineage.last();
        BranchOutcome {
            seed: last.map_or(0, |s| s.seed),
            schedule: last.map_or(0, |s| s.schedule),
            passed: false,
            stop: ClusterStop::Stalled,
            cluster_ns: 0,
            cluster_step: 0,
            wall_ms: 0,
            rewind_us: 0,
            pages_rewritten: 0,
            failure_reasons: vec![format!("rewind: {error}")],
            depth: lineage.len().saturating_sub(1),
            lineage,
            features: 0,
            new_features: 0,
            corpus_entry: None,
            at_ms: 0,
            budget_cutoff: false,
            error: Some(error),
        }
    }

    /// Whether the guest failed the run, as opposed to passing it or Rewind
    /// failing to make it.
    pub fn failed(&self) -> bool {
        !self.passed && self.error.is_none()
    }
}

/// A BUGGIFY site live in some node's coverage region over the half-open
/// cluster-time interval `[first_ns, until_ns)`. Sites still live at run end
/// have `until_ns == u64::MAX`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct DrawnSite {
    hash: u64,
    active: bool,
    first_ns: u64,
    until_ns: u64,
}

/// Node-scoped probe identifier `(node, probe_hash)`.
type NodeProbe = (u16, u64);
/// Observed concurrent cross-node probe pair:
/// `(lo_node, lo_hash, hi_node, hi_hash, first_ns, focus_node)`.
type CrossNodePairObs = (u16, u64, u16, u64, u64, u16);

/// What a worker reports of one run besides how it ended.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RunCoverage {
    /// Each feature the run set, with the virtual time its final bucket was reached.
    features: Vec<(Feature, u64)>,
    /// Earliest virtual time each reached `(node, point)` was first hit
    /// (bucket-0 / earliest crossing for probes; earliest sampled time across
    /// all buckets for edges and syscalls).
    point_first_ns: Vec<((u16, Point), u64)>,
    /// Continuous progress probes recorded: `(node, hash, peak_value, at_ns)`.
    max_values: Vec<(u16, u64, u64, u64)>,
    /// Concurrent cross-node probe pairs observed within [`CONCURRENT_PAIR_WINDOW_NS`]:
    /// canonical `(lo_node, lo_hash, hi_node, hi_hash, first_ns, focus_node)`
    /// ordered by `(lo_node, lo_hash) <= (hi_node, hi_hash)`.
    #[serde(default)]
    cross_node_pairs: Vec<CrossNodePairObs>,
    /// Black-box [`NetSwitch`] exchange/topology signatures: `(sig_hash, first_ns, focus_node)`.
    #[serde(default)]
    switch_sigs: Vec<(u64, u64, u16)>,
    /// Site names by hash.
    names: Vec<(u64, String)>,
    buggify_sites: Vec<DrawnSite>,
    /// Guest architecture tags per node (`(node, arch)`) for formatting syscall names.
    #[serde(default)]
    syscall_arches: Vec<(u16, u32)>,
    /// Total L1 + L2 guest syscall insertions dropped when a node's table filled.
    #[serde(default)]
    syscalls_dropped: u64,
    /// The region stats, summed over nodes.
    stats: RegionStats,
}

/// Virtual-time window within which probe crossings on two different nodes
/// count as a concurrent cross-node state pair (50 ms).
const CONCURRENT_PAIR_WINDOW_NS: u64 = 50_000_000;
/// Cap on distinct cross-node pairs extracted per run to bound IPC and memory.
const MAX_CROSS_NODE_PAIRS_PER_RUN: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PairTimelineEvent {
    /// Node restart starting a new boot epoch before probes at the same ns (#1574).
    Restart,
    /// Probe crossing preserving original per-node emission ordinal (#1559).
    Probe { ord: usize, hash: u64 },
    /// Node crash invalidating the node's phase after probes at the same ns (#1560, #1574).
    Crash,
}

/// Merges probe-crossing events and node crash/restart boundaries across nodes
/// and pairs each live node's latest probe with every other live node's probe
/// active within `window_ns`, returning node-scoped canonical unordered
/// `(lo_node, lo_hash, hi_node, hi_hash, first_ns, focus_node)` tuples at zero
/// extra VM exit cost. Preserves per-node emission order on equal timestamps
/// (#1559), orders equal-time crashes after pre-crash probes and restarts
/// before post-restart probes, and merges fresh current-boot `live_coverage`
/// events after restarts so repeated probes in a new boot still pair (#1560, #1574).
fn extract_cross_node_pairs(
    coverage: &[Option<Coverage>],
    live_coverage: &[Option<Coverage>],
    lifecycle_resets: &[(u64, usize, LifecycleResetKind)],
    window_ns: u64,
) -> Vec<CrossNodePairObs> {
    if coverage.len() < 2 {
        return Vec::new();
    }
    let node_count = coverage.len();
    let mut restart_times: Vec<Vec<u64>> = vec![Vec::new(); node_count];
    let mut crash_times: Vec<BTreeSet<u64>> = vec![BTreeSet::new(); node_count];
    let mut same_ts_restart: Vec<BTreeSet<u64>> = vec![BTreeSet::new(); node_count];
    for &(ns, node, kind) in lifecycle_resets {
        if node >= node_count {
            continue;
        }
        match kind {
            LifecycleResetKind::Crash => {
                crash_times[node].insert(ns);
            }
            LifecycleResetKind::Restart => {
                restart_times[node].push(ns);
                if crash_times[node].contains(&ns) {
                    same_ts_restart[node].insert(ns);
                }
            }
        }
    }
    // Use per-timestamp `same_ts_phase` (0 normally; 1 only for the rare case
    // where the SAME node both crashed and restarted at the exact same ns) so
    // equal-time ordering across peers is completely independent of peer reboot
    // counts (#1590).
    let mut timeline: Vec<(u64, u8, usize, PairTimelineEvent)> = Vec::new();
    for &(ns, node, kind) in lifecycle_resets {
        if node >= node_count {
            continue;
        }
        match kind {
            LifecycleResetKind::Crash => {
                timeline.push((ns, 0, node, PairTimelineEvent::Crash));
            }
            LifecycleResetKind::Restart => {
                let phase = u8::from(same_ts_restart[node].contains(&ns));
                timeline.push((ns, phase, node, PairTimelineEvent::Restart));
            }
        }
    }
    let mut probe_count = 0usize;
    for (node, cov) in coverage.iter().enumerate() {
        let last_restart = restart_times[node].last().copied();
        let has_live = live_coverage.get(node).and_then(|o| o.as_ref()).is_some();

        if let Some(cov) = cov {
            for (ord, ev) in cov.events.iter().enumerate() {
                if !cov
                    .sites
                    .get(&ev.hash)
                    .is_none_or(|s| s.kind & KIND_PROBE != 0)
                {
                    continue;
                }
                if let Some(lr) = last_restart
                    && has_live
                    && ev.time_ns >= lr
                {
                    continue;
                }
                probe_count += 1;
                timeline.push((
                    ev.time_ns,
                    0,
                    node,
                    PairTimelineEvent::Probe {
                        ord,
                        hash: ev.hash,
                    },
                ));
            }
        }
        if last_restart.is_some()
            && let Some(live) = live_coverage.get(node).and_then(|o| o.as_ref())
        {
            for (ord, ev) in live.events.iter().enumerate() {
                if !live
                    .sites
                    .get(&ev.hash)
                    .is_none_or(|s| s.kind & KIND_PROBE != 0)
                {
                    continue;
                }
                let phase = u8::from(same_ts_restart[node].contains(&ev.time_ns));
                probe_count += 1;
                timeline.push((
                    ev.time_ns,
                    phase,
                    node,
                    PairTimelineEvent::Probe {
                        ord,
                        hash: ev.hash,
                    },
                ));
            }
        }
    }
    if probe_count < 2 {
        return Vec::new();
    }
    // Sort chronologically; on equal timestamps order Restart(0) < Probe(1) < Crash(2),
    // with `same_ts_phase = 1` only for a node's post-restart events at the exact
    // same ns as its own crash, keeping peer ordering independent of reboot counts (#1590).
    timeline.sort_unstable_by_key(|&(t, phase, node, ev)| match ev {
        PairTimelineEvent::Restart => (t, phase, 0u8, node, 0usize),
        PairTimelineEvent::Probe { ord, .. } => (t, phase, 1u8, node, ord),
        PairTimelineEvent::Crash => (t, phase, 2u8, node, usize::MAX),
    });
    let mut last_on_node: Vec<Option<(u64, u64)>> = vec![None; node_count];
    let mut pairs: BTreeMap<(NodeProbe, NodeProbe), (u64, u16)> = BTreeMap::new();
    for (t, _epoch, node, ev) in timeline {
        let PairTimelineEvent::Probe { hash, .. } = ev else {
            last_on_node[node] = None;
            continue;
        };
        let a = (node as u16, hash);
        for (other, prev) in last_on_node.iter().enumerate() {
            if other == node {
                continue;
            }
            let Some((other_hash, other_t)) = *prev else {
                continue;
            };
            if t.saturating_sub(other_t) <= window_ns {
                let b = (other as u16, other_hash);
                let key = if a <= b { (a, b) } else { (b, a) };
                if let Some((first_ns, _)) = pairs.get_mut(&key) {
                    if t < *first_ns {
                        *first_ns = t;
                    }
                } else if pairs.len() < MAX_CROSS_NODE_PAIRS_PER_RUN {
                    pairs.insert(key, (t, node as u16));
                }
            }
        }
        last_on_node[node] = Some((hash, t));
    }
    pairs
        .into_iter()
        .map(|(((lo_node, lo_hash), (hi_node, hi_hash)), (t, focus))| {
            (lo_node, lo_hash, hi_node, hi_hash, t, focus)
        })
        .collect()
}

/// Post-fork execution streams captured for passing-vs-failing divergence diff.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RunTrace {
    /// Whether this run actually reached the requested fork boundary before
    /// stopping (#1557).
    reached_fork_boundary: bool,
    /// Actual cluster virtual timestamp at which tracing began.
    actual_fork_ns: u64,
    /// Probe crossings at `time_ns >= actual_fork_ns`: `(time_ns, node, label, bucket)`,
    /// stably ordered by `(time_ns, node)` to preserve per-node emission order (#1575).
    probes: Vec<(u64, u16, String, u8)>,
    /// Sanitizer edges executed AFTER `actual_fork_ns` against zeroed post-fork
    /// counters: `(node, module, index)` (#1557, #1573).
    edges: Vec<(u16, u64, u32)>,
    /// Network and fault events observed at `ns >= actual_fork_ns`.
    net_events: Vec<TracedNetEvent>,
    /// Concrete faults fired by stochastic nemesis ticks at `ns >= actual_fork_ns`.
    #[serde(default)]
    nemesis_faults: Vec<(u64, BranchFault)>,
    /// Console/serial lines emitted after `actual_fork_ns`.
    console_lines: Vec<TracedLogLine>,
    /// Whether any node reported dropped probe events or full site tables (#1576).
    probes_truncated: bool,
    /// Whether any node reported lost sanitizer counters or full module tables (#1573).
    edges_truncated: bool,
    /// Whether post-fork network or console event capture hit its cap (#1565).
    net_truncated: bool,
    log_truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RunResult {
    outcome: BranchOutcome,
    coverage: RunCoverage,
    #[serde(default)]
    trace: Option<RunTrace>,
}

#[derive(Serialize, Deserialize)]
enum ExploreReq {
    Init {
        nodes: Vec<ClusterNodeConfig>,
        network_json: String,
        stop_when: StopWhen,
        max_virtual_ns: Option<u64>,
        stop_at_step: Option<u64>,
        slice_ns: u64,
        root_until_ns: u64,
        /// Optional guest control signal (`http://rewind/signal/<name>`) that
        /// marks cluster readiness and triggers the warm-root snapshot instead
        /// of a fixed `--warm-ms` timestamp.
        #[serde(default)]
        warm_until_signal: Option<String>,
        /// How SanCov (`Point::Edge`) hit counts are bucketed inside the worker.
        edge_buckets: EdgeBuckets,
        /// Per-node mask enabling SanCov edge scoring (`empty` = all nodes).
        edge_node_mask: Vec<bool>,
        /// Optional `(entry_dir, expected_cache_key)` for a pre-warmed root
        /// snapshot directory to restore directly instead of cold-booting
        /// through `[0, root_until_ns]`.
        #[serde(default)]
        warm_root: Option<(PathBuf, String)>,
        /// Optional `(cache_parent_dir, cache_key)` where a cold-booting worker
        /// should atomically stage and publish its warm-root snapshot for
        /// sibling workers and future exploration runs.
        #[serde(default)]
        save_warm_root: Option<(PathBuf, String)>,
    },
    /// Rewinds to the root and runs `steps`, each a branch (JSON) applied at
    /// its virtual time, reading coverage every `sample_ns`.
    Run {
        steps: Vec<(u64, String)>,
        sample_ns: Option<u64>,
        sancov_seen: bool,
        wall_timeout_ms: Option<u64>,
        /// Optional host `CLOCK_MONOTONIC` nanosecond cutoff for the search's
        /// global `time_budget`, enforced directly inside the worker so IPC or
        /// descheduling latency cannot extend the budget.
        #[serde(default)]
        budget_deadline_mono_ns: Option<u64>,
        /// When set, captures post-fork probe, edge, network, and console
        /// traces starting at this cluster virtual timestamp.
        #[serde(default)]
        capture_trace_from_ns: Option<u64>,
    },
    Shutdown,
}

#[derive(Serialize, Deserialize)]
enum ExploreResp {
    Ready {
        root_ns: u64,
        root_step: u64,
        boot_ms: u64,
    },
    Run(Box<std::result::Result<RunResult, String>>),
    /// Warm-root cache restoration failed (missing, corrupt, mismatched key/digest,
    /// or incompatible snapshot), distinct from fatal spawn/KVM errors so the
    /// coordinator only invalidates damaged cache entries (#3003).
    WarmRootError(String),
    Error(String),
}

fn write_frame<W: Write, T: Serialize>(w: &mut W, msg: &T) -> Result<()> {
    let bytes = bincode::serialize(msg).context("serializing explore worker IPC message")?;
    let len = u32::try_from(bytes.len()).context("explore worker IPC message exceeds 4 GiB")?;
    w.write_all(&FRAME_MAGIC)?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(&bytes)?;
    w.flush()?;
    Ok(())
}

fn read_frame<R: Read, T: for<'de> Deserialize<'de>>(r: &mut R) -> Result<Option<T>> {
    let mut hdr = [0u8; 8];
    match r.read_exact(&mut hdr) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e).context("reading explore worker IPC header"),
    }
    if hdr[..4] != FRAME_MAGIC {
        bail!(
            "invalid explore worker IPC magic {:?} (worker binary did not run `cluster _explore-worker`)",
            &hdr[..4]
        );
    }
    let len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)
        .context("reading explore worker IPC payload")?;
    let msg = bincode::deserialize(&buf).context("deserializing explore worker IPC message")?;
    Ok(Some(msg))
}

/// Active lifetime of one BUGGIFY site inside one live node boot (`vm_gen`).
#[derive(Clone, Copy, Debug)]
struct LiveBuggifySite {
    vm_gen: u64,
    active: bool,
    first_ns: u64,
    last_confirmed_ns: u64,
}

/// The features a run has set so far, each with when it was first seen, plus
/// per-boot live lifetimes of drawn BUGGIFY sites so forks never target a site
/// that only existed on a dead boot (#1359).
#[derive(Clone, Default)]
struct Sampler {
    first_seen: HashMap<Feature, u64>,
    /// Currently live BUGGIFY sites keyed by `(node_idx, hash)`.
    live_buggify: HashMap<(usize, u64), LiveBuggifySite>,
    /// Closed live intervals from earlier boots that crashed or rebooted.
    closed_buggify: Vec<DrawnSite>,
    edge_buckets: EdgeBuckets,
    /// Per-node mask enabling SanCov edge scoring (`empty` = all nodes).
    edge_node_mask: Vec<bool>,
    /// Per-(node, module) bitmask of edge buckets already recorded in
    /// `first_seen`, allowing zero-alloc word-at-a-time SanCov scanning.
    seen_edges: HashMap<(usize, u64), Vec<u8>>,
    /// Per-(node, probe_hash) bitmask of probe buckets already in `first_seen`.
    seen_probes: HashMap<(usize, u64), u8>,
    /// Per-node syscall slot bitset already recorded in `first_seen` for the
    /// node's current `(vm_gen, syscall_clear_gen)` (cleared whenever `vm_gen`
    /// changes on reboot OR when `clear_syscall_coverage` clears the table in
    /// place, e.g. on trace capture activation #3025).
    seen_sc: Vec<((u64, u64), Vec<u64>)>,
    /// Per-node `carry_gen` at which pre-crash `coverage_carry` was already
    /// folded into `first_seen`. Keyed directly by `LiveNode::carry_gen` so
    /// crash replacements on syscall-only nodes without a coverage region are
    /// always detected (#3026).
    folded_carry_gen: Vec<u64>,
}

impl Sampler {
    fn new(edge_buckets: EdgeBuckets, edge_node_mask: Vec<bool>) -> Self {
        Self {
            first_seen: HashMap::new(),
            live_buggify: HashMap::new(),
            closed_buggify: Vec::new(),
            edge_buckets,
            edge_node_mask,
            seen_edges: HashMap::new(),
            seen_probes: HashMap::new(),
            seen_sc: Vec::new(),
            folded_carry_gen: Vec::new(),
        }
    }

    fn edge_mask(&self) -> Option<&[bool]> {
        (!self.edge_node_mask.is_empty()).then_some(self.edge_node_mask.as_slice())
    }

    fn edge_node_enabled(&self, node: usize) -> bool {
        self.edge_node_mask
            .is_empty()
            || self.edge_node_mask.get(node).copied().unwrap_or(true)
    }

    #[inline]
    fn record_edge_byte(
        &mut self,
        node: usize,
        mod_key: u64,
        idx: usize,
        count: u8,
        now: u64,
    ) {
        let b = match self.edge_buckets {
            EdgeBuckets::Presence => 1u8,
            EdgeBuckets::Afl => crate::coverage::bucket(u64::from(count)),
        };
        let seen = self.seen_edges.entry((node, mod_key)).or_default();
        if idx >= seen.len() {
            seen.resize(idx + 1, 0);
        }
        if seen[idx] & b == 0 {
            seen[idx] |= b;
            self.first_seen
                .entry(Feature {
                    node: node as u16,
                    point: Point::Edge {
                        module: mod_key,
                        index: idx as u32,
                    },
                    bucket: b,
                })
                .or_insert(now);
        }
    }

    fn fold_carry(&mut self, node: usize, carry: &Coverage, now: u64) {
        let node16 = node as u16;
        for site in carry.sites.values() {
            if site.kind & KIND_PROBE != 0 && site.hits > 0 {
                let b = crate::coverage::bucket(site.hits);
                let seen = self.seen_probes.entry((node, site.hash)).or_insert(0);
                if *seen & b == 0 {
                    *seen |= b;
                    self.first_seen
                        .entry(Feature {
                            node: node16,
                            point: Point::Probe(site.hash),
                            bucket: b,
                        })
                        .or_insert(now);
                }
            }
        }
        if self.edge_node_enabled(node) {
            for (&mod_key, counters) in &carry.edges {
                let seen = self.seen_edges.entry((node, mod_key)).or_default();
                if seen.len() < counters.len() {
                    seen.resize(counters.len(), 0);
                }
                for (idx, &c) in counters.iter().enumerate() {
                    if c != 0 {
                        self.record_edge_byte(node, mod_key, idx, c, now);
                    }
                }
            }
        }
        for entry in &carry.syscalls.entries {
            self.first_seen
                .entry(Feature {
                    node: node16,
                    point: Point::Syscall {
                        nr: entry.nr,
                        outcome: entry.outcome,
                        kind: entry.kind,
                        val: entry.val,
                    },
                    bucket: 1,
                })
                .or_insert(now);
        }
    }

    fn record_live_buggify(&mut self, now: u64, vm_gens: &[u64], live: &[Option<Coverage>]) {
        let mut ended = Vec::new();
        for (&(node_idx, hash), state) in &mut self.live_buggify {
            let still_live = vm_gens.get(node_idx) == Some(&state.vm_gen)
                && live
                    .get(node_idx)
                    .and_then(Option::as_ref)
                    .and_then(|c| c.sites.get(&hash))
                    .is_some_and(|s| s.kind & KIND_BUGGIFY != 0);
            if still_live {
                let site = &live[node_idx].as_ref().expect("checked").sites[&hash];
                state.active = site.state == STATE_ACTIVE;
                state.last_confirmed_ns = now;
            } else {
                ended.push((node_idx, hash));
            }
        }
        for key in ended {
            if let Some(state) = self.live_buggify.remove(&key) {
                self.closed_buggify.push(DrawnSite {
                    hash: key.1,
                    active: state.active,
                    first_ns: state.first_ns,
                    until_ns: state.last_confirmed_ns.saturating_add(1),
                });
            }
        }
        for (node_idx, cov) in live.iter().enumerate() {
            let Some(cov) = cov else {
                continue;
            };
            let vm_gen = vm_gens.get(node_idx).copied().unwrap_or(0);
            for site in cov.sites.values() {
                if site.kind & KIND_BUGGIFY != 0 {
                    self.live_buggify
                        .entry((node_idx, site.hash))
                        .or_insert(LiveBuggifySite {
                            vm_gen,
                            active: site.state == STATE_ACTIVE,
                            first_ns: now,
                            last_confirmed_ns: now,
                        });
                }
            }
        }
    }

    fn finish_live_buggify(
        mut self,
        now: u64,
        vm_gens: &[u64],
        live: &[Option<Coverage>],
    ) -> Vec<DrawnSite> {
        self.record_live_buggify(now, vm_gens, live);
        let mut out = self.closed_buggify;
        for ((_, hash), state) in self.live_buggify {
            out.push(DrawnSite {
                hash,
                active: state.active,
                first_ns: state.first_ns,
                until_ns: u64::MAX,
            });
        }
        out.sort_unstable_by_key(|s| (s.hash, s.first_ns, s.until_ns, s.active));
        out
    }

    fn sample(&mut self, cluster: &Cluster) -> Result<()> {
        let t0 = rewind_vmm::profile_stats::enabled().then(Instant::now);
        let now = cluster.cluster_ns();
        let edge_buckets = self.edge_buckets;
        // Track BUGGIFY sites seen live in this sample so any previously live
        // site that disappeared (e.g. due to a crash/reboot) closes cleanly.
        let mut live_buggify_now: Vec<(usize, u64, u64, bool)> = Vec::new();

        cluster.visit_node_coverage_raw(|meta, region, syscalls, carry| {
            let node_idx = meta.node_idx;
            let vm_gen = meta.vm_gen;
            let node16 = node_idx as u16;
            let include_edges = self.edge_node_enabled(node_idx);

            if self.folded_carry_gen.len() <= node_idx {
                self.folded_carry_gen.resize(node_idx + 1, u64::MAX);
            }
            if let Some(c) = carry
                && self.folded_carry_gen[node_idx] != meta.carry_gen
            {
                self.folded_carry_gen[node_idx] = meta.carry_gen;
                self.fold_carry(node_idx, c, now);
            }

            if let Some(region_bytes) = region {
                let valid = Coverage::scan_raw_sites(
                    region_bytes,
                    |hash, live_hits| {
                        let total_hits = carry
                            .and_then(|c| c.sites.get(&hash))
                            .map_or(live_hits, |s| s.hits.saturating_add(live_hits));
                        let b = crate::coverage::bucket(total_hits);
                        let seen = self.seen_probes.entry((node_idx, hash)).or_insert(0);
                        if *seen & b == 0 {
                            *seen |= b;
                            self.first_seen
                                .entry(Feature {
                                    node: node16,
                                    point: Point::Probe(hash),
                                    bucket: b,
                                })
                                .or_insert(now);
                        }
                    },
                    |hash, active| {
                        live_buggify_now.push((node_idx, vm_gen, hash, active));
                    },
                );
                if valid && include_edges {
                    Coverage::scan_raw_modules(region_bytes, |mod_key, counters| {
                        let seen = self.seen_edges.entry((node_idx, mod_key)).or_default();
                        if seen.len() < counters.len() {
                            seen.resize(counters.len(), 0);
                        }
                        let carry_edges = match edge_buckets {
                            EdgeBuckets::Presence => None,
                            EdgeBuckets::Afl => carry.and_then(|c| c.edges.get(&mod_key)),
                        };
                        let (chunks, rem) = counters.as_chunks::<8>();
                        let rem_start = chunks.len() * 8;
                        for (ci, chunk) in chunks.iter().enumerate() {
                            let word = u64::from_ne_bytes(*chunk);
                            if word == 0 {
                                continue;
                            }
                            let base = ci * 8;
                            for (j, &c) in chunk.iter().enumerate() {
                                if c == 0 {
                                    continue;
                                }
                                let idx = base + j;
                                let b = match edge_buckets {
                                    EdgeBuckets::Presence => 1u8,
                                    EdgeBuckets::Afl => {
                                        let total = carry_edges
                                            .and_then(|v| v.get(idx))
                                            .copied()
                                            .unwrap_or(0)
                                            .saturating_add(c);
                                        crate::coverage::bucket(u64::from(total))
                                    }
                                };
                                if seen[idx] & b == 0 {
                                    seen[idx] |= b;
                                    self.first_seen
                                        .entry(Feature {
                                            node: node16,
                                            point: Point::Edge {
                                                module: mod_key,
                                                index: idx as u32,
                                            },
                                            bucket: b,
                                        })
                                        .or_insert(now);
                                }
                            }
                        }
                        for (j, &c) in rem.iter().enumerate() {
                            if c == 0 {
                                continue;
                            }
                            let idx = rem_start + j;
                            let b = match edge_buckets {
                                EdgeBuckets::Presence => 1u8,
                                EdgeBuckets::Afl => {
                                    let total = carry_edges
                                        .and_then(|v| v.get(idx))
                                        .copied()
                                        .unwrap_or(0)
                                        .saturating_add(c);
                                    crate::coverage::bucket(u64::from(total))
                                }
                            };
                            if seen[idx] & b == 0 {
                                seen[idx] |= b;
                                self.first_seen
                                    .entry(Feature {
                                        node: node16,
                                        point: Point::Edge {
                                            module: mod_key,
                                            index: idx as u32,
                                        },
                                        bucket: b,
                                    })
                                    .or_insert(now);
                            }
                        }
                    });
                }
            }

            if let Some(sc_bytes) = syscalls {
                if self.seen_sc.len() <= node_idx {
                    self.seen_sc
                        .resize_with(node_idx + 1, || ((u64::MAX, u64::MAX), Vec::new()));
                }
                let sc_key = (vm_gen, meta.syscall_clear_gen);
                let (prev_key, bits) = &mut self.seen_sc[node_idx];
                if *prev_key != sc_key {
                    *prev_key = sc_key;
                    bits.fill(0);
                }
                Coverage::scan_raw_syscalls(sc_bytes, |slot_idx, entry| {
                    let word = slot_idx >> 6;
                    let mask = 1u64 << (slot_idx & 63);
                    if word >= bits.len() {
                        bits.resize(word + 1, 0);
                    }
                    if bits[word] & mask == 0 {
                        bits[word] |= mask;
                        self.first_seen
                            .entry(Feature {
                                node: node16,
                                point: Point::Syscall {
                                    nr: entry.nr,
                                    outcome: entry.outcome,
                                    kind: entry.kind,
                                    val: entry.val,
                                },
                                bucket: 1,
                            })
                            .or_insert(now);
                    }
                });
            }
        })?;

        // Update live BUGGIFY site intervals from `live_buggify_now`.
        if !self.live_buggify.is_empty() || !live_buggify_now.is_empty() {
            let mut present: HashMap<(usize, u64), (u64, bool)> =
                HashMap::with_capacity(live_buggify_now.len());
            for (node_idx, vm_gen, hash, active) in live_buggify_now {
                present.insert((node_idx, hash), (vm_gen, active));
            }
            let mut ended = Vec::new();
            for (&key, state) in &mut self.live_buggify {
                if let Some(&(vm_gen, active)) = present.get(&key)
                    && vm_gen == state.vm_gen
                {
                    state.active = active;
                    state.last_confirmed_ns = now;
                } else {
                    ended.push(key);
                }
            }
            for key in ended {
                if let Some(state) = self.live_buggify.remove(&key) {
                    self.closed_buggify.push(DrawnSite {
                        hash: key.1,
                        active: state.active,
                        first_ns: state.first_ns,
                        until_ns: state.last_confirmed_ns.saturating_add(1),
                    });
                }
            }
            for ((node_idx, hash), (vm_gen, active)) in present {
                self.live_buggify
                    .entry((node_idx, hash))
                    .or_insert(LiveBuggifySite {
                        vm_gen,
                        active,
                        first_ns: now,
                        last_confirmed_ns: now,
                    });
            }
        }

        if let Some(t) = t0 {
            rewind_vmm::profile_stats::add(&rewind_vmm::profile_stats::STATS.sample_calls, 1);
            rewind_vmm::profile_stats::add(
                &rewind_vmm::profile_stats::STATS.sample_ns,
                t.elapsed().as_nanos() as u64,
            );
        }
        Ok(())
    }

    /// The run's features, its final buckets, each with the first time
    /// its bucket was reached: for a probe, when the event log says its
    /// count entered the bucket; for an edge, the first sample that saw it.
    /// Also returns each reached point's earliest hit time (bucket 0 / earliest
    /// logged crossing or earliest sampled bucket) so organic rarity tracks
    /// first-hit inheritance rather than final-bucket time.
    fn finish(
        self,
        cluster: &Cluster,
        lifecycle_resets: &[(u64, usize, LifecycleResetKind)],
    ) -> Result<RunCoverage> {
        let now = cluster.cluster_ns();
        let coverage = cluster.coverage()?;
        let live_owned = if cluster.has_crashed_coverage() {
            Some(cluster.live_coverage()?)
        } else {
            None
        };
        let live: &[Option<Coverage>] = live_owned.as_deref().unwrap_or(&coverage);
        let vm_gens = cluster.node_vm_gens();
        let crossings: Vec<BTreeMap<(u64, u8), u64>> = coverage
            .iter()
            .map(|c| c.as_ref().map(|c| c.first_crossings()).unwrap_or_default())
            .collect();
        let mut earliest_sampled_by_point: HashMap<(u16, Point), u64> = HashMap::new();
        for (&f, &t) in &self.first_seen {
            let e = earliest_sampled_by_point.entry((f.node, f.point)).or_insert(t);
            *e = (*e).min(t);
        }
        let mut earliest_logged_probe: HashMap<(u16, u64), u64> = HashMap::new();
        for (node_idx, node_crossings) in crossings.iter().enumerate() {
            let node16 = node_idx as u16;
            for (&(hash, _bucket), &t) in node_crossings {
                let e = earliest_logged_probe.entry((node16, hash)).or_insert(t);
                *e = (*e).min(t);
            }
        }
        let mut point_first: BTreeMap<(u16, Point), u64> = BTreeMap::new();
        let mut features: Vec<(Feature, u64)> =
            cluster_features_with(&coverage, self.edge_buckets, self.edge_mask())
                .into_iter()
                .map(|f| {
                    let sampled = self.first_seen.get(&f).copied().unwrap_or(now);
                    let logged = match f.point {
                        Point::Probe(hash) => crossings
                            .get(f.node as usize)
                            .and_then(|c| c.get(&(hash, f.bucket)).copied()),
                        Point::Edge { .. } | Point::Syscall { .. } => None,
                    };
                    let ft = logged.map_or(sampled, |t| t.min(sampled));
                    let key = (f.node, f.point);
                    let mut pt_t = ft;
                    if let Some(&st) = earliest_sampled_by_point.get(&key) {
                        pt_t = pt_t.min(st);
                    }
                    if let Point::Probe(hash) = f.point
                        && let Some(&lt) = earliest_logged_probe.get(&(f.node, hash))
                    {
                        pt_t = pt_t.min(lt);
                    }
                    let e = point_first.entry(key).or_insert(pt_t);
                    *e = (*e).min(pt_t);
                    (f, ft)
                })
                .collect();
        features.sort_unstable();
        let mut names = BTreeMap::new();
        let mut max_values = Vec::new();
        let mut syscall_arches = Vec::new();
        let mut syscalls_dropped = 0u64;
        let mut stats = RegionStats::default();
        for (node, cov) in coverage.iter().enumerate() {
            let Some(cov) = cov else {
                continue;
            };
            if cov.syscalls.arch != 0 {
                syscall_arches.push((node as u16, cov.syscalls.arch));
            }
            syscalls_dropped = syscalls_dropped.saturating_add(cov.syscalls.total_dropped());
            for site in cov.sites.values() {
                if site.kind & (KIND_PROBE | KIND_MAX) != 0
                    && let Some(name) = &site.name
                {
                    names.entry(site.hash).or_insert_with(|| name.clone());
                }
                if site.kind & KIND_MAX != 0 && site.state != 0 {
                    max_values.push((node as u16, site.hash, site.hits, site.calls.min(now)));
                }
            }
            let mut node_stats = cov.stats;
            if !self.edge_node_enabled(node) {
                node_stats.sancov_modules = 0;
                node_stats.sancov_partial = 0;
                node_stats.sancov_lost = 0;
                node_stats.modules_full = 0;
            }
            stats.add(&node_stats);
        }
        let buggify_sites = self.finish_live_buggify(now, &vm_gens, live);
        let cross_node_pairs = extract_cross_node_pairs(
            &coverage,
            live,
            lifecycle_resets,
            CONCURRENT_PAIR_WINDOW_NS,
        );
        let switch_sigs = cluster
            .switch_coverage()
            .map(|sc| sc.entries().collect())
            .unwrap_or_default();
        Ok(RunCoverage {
            features,
            point_first_ns: point_first.into_iter().collect(),
            max_values,
            cross_node_pairs,
            switch_sigs,
            names: names.into_iter().collect(),
            buggify_sites,
            syscall_arches,
            syscalls_dropped,
            stats,
        })
    }
}

/// Decides whether a worker should perform periodic mid-run coverage sampling.
/// Probes log their own crossing times in the coverage region, so when no run
/// has observed sancov modules yet we sample periodically (run 0 and every
/// `RECHECK_INTERVAL` runs) and immediately latch sampling ON permanently for
/// the whole search once any run reports `sancov_modules > 0`. Never latches
/// sampling permanently off after a probe-only branch.
#[derive(Clone, Debug, Default)]
struct SancovSampling {
    observed: bool,
    runs_since_check: u32,
}

impl SancovSampling {
    const RECHECK_INTERVAL: u32 = 8;

    fn effective_sample_ns(
        &mut self,
        sample_ns: Option<u64>,
        cluster_observed: bool,
    ) -> Option<u64> {
        if cluster_observed {
            self.observed = true;
        }
        if self.observed || self.runs_since_check == 0 {
            sample_ns
        } else {
            None
        }
    }

    fn record_run(&mut self, stats: &RegionStats) {
        if stats.sancov_modules > 0 {
            self.observed = true;
            self.runs_since_check = 0;
        } else if !self.observed {
            self.runs_since_check = (self.runs_since_check + 1) % Self::RECHECK_INTERVAL;
        }
    }
}

/// Decides once at warm-root boot whether periodic mid-run sampling must stay
/// unconditionally enabled for every branch on this worker. True when the root
/// checkpoint precedes guest setup (`root_until_ns == 0` or any node lacks a
/// parsed coverage snapshot yet) or when any node already exposes guest kernel
/// syscall coverage (`syscalls.arch != 0`).
fn should_always_sample(root_until_ns: u64, root_coverage: &[Option<Coverage>]) -> bool {
    root_until_ns == 0
        || root_coverage
            .iter()
            .any(|cov| cov.is_none() || cov.as_ref().is_some_and(|c| c.syscalls.arch != 0))
}

fn effective_branch_sample_ns(
    always_sample: bool,
    any_edge_enabled: bool,
    sancov_sampling: &mut SancovSampling,
    sample_ns: Option<u64>,
    sancov_seen: bool,
) -> Option<u64> {
    if always_sample {
        sample_ns
    } else if any_edge_enabled {
        sancov_sampling.effective_sample_ns(sample_ns, sancov_seen)
    } else if sancov_sampling.runs_since_check == 0 {
        sample_ns
    } else {
        None
    }
}

/// Runs `cluster` until `until_ns` (or its end), pausing at every multiple
/// of `sample_ns` to sample its coverage. Pausing changes nothing about the
/// run: a cluster run in pieces is the same run.
fn run_sampled(
    cluster: &mut Cluster,
    observer: &mut InMemoryJudgeObserver,
    sampler: &mut Sampler,
    sample_ns: Option<u64>,
    until_ns: Option<u64>,
    deadline: Option<Instant>,
) -> Result<ClusterOutcome> {
    loop {
        let next_sample = sample_ns.map(|s| (cluster.cluster_ns() / s + 1).saturating_mul(s));
        let target = match (next_sample, until_ns) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let out = cluster.run(observer, target, deadline)?;
        if out.stop != ClusterStop::Paused {
            return Ok(out);
        }
        if sample_ns.is_some() {
            sampler.sample(cluster)?;
        }
        if until_ns.is_some_and(|u| cluster.cluster_ns() >= u) {
            return Ok(out);
        }
    }
}

/// A worker's cluster, warm at its root checkpoint.
struct WarmCluster {
    cluster: Cluster,
    root: ClusterCheckpointId,
    root_ns: u64,
    /// Monotonic VM generation per node at `self.root` so `keep_fork` skips
    /// fork-checkpoint caching whenever any node has rebooted since the root.
    root_vm_gens: Vec<u64>,
    /// Pre-root exit statuses and failed SDK assertions recorded while warming
    /// up to `self.root`, cloned into every root rewind so warm-up failures
    /// stay visible in branch verdicts (#1365).
    root_observer: InMemoryJudgeObserver,
    node_meta: Vec<(String, NodeRole)>,
    stop_when: StopWhen,
    /// Checkpoints at the moments runs forked their parents, the most
    /// recently used last: a run forking a parent where an earlier run on
    /// this worker forked it starts from there instead of replaying the
    /// parent from the root.
    forks: ForkCache<ClusterCheckpointId>,
    /// Tracks whether any guest has registered sancov edge counters.
    sancov_sampling: SancovSampling,
    /// Immutable boot-time flag keeping periodic sampling unconditionally
    /// enabled whenever the root precedes guest setup (e.g. `--warm-ms 0`) or
    /// any node advertises guest kernel syscall coverage. Because syscall
    /// entries carry no guest-logged timestamps, sampling cadence must never
    /// depend on prior runs executed on this worker.
    always_sample: bool,
    /// How SanCov (`Point::Edge`) hit counts are bucketed inside this worker.
    edge_buckets: EdgeBuckets,
    /// Per-node mask enabling SanCov edge scoring (`empty` = all nodes).
    edge_node_mask: Vec<bool>,
}

/// How many fork moments a worker keeps checkpoints of. Each holds only the
/// dirty-page delta over its parent checkpoint in the worker's prefix tree.
const KEPT_FORKS: usize = 48;

/// A run's state right before a branch step forks its parent: the cluster's
/// checkpoint, the exact step prefix applied before it, and the observer and
/// sampler state at that moment.
struct Fork<C> {
    /// Branch steps applied before this checkpoint (`raw_steps[..prefix.len()]`).
    prefix: Vec<(u64, String)>,
    /// The target timestamp passed to `run_sampled` when reaching this fork.
    requested_at_ns: u64,
    /// Actual `cluster.cluster_ns()` at the moment the checkpoint was taken.
    cluster_ns: u64,
    checkpoint: C,
    observer: InMemoryJudgeObserver,
    sampler: Sampler,
    /// True once eviction release has started for this entry; prevents
    /// cache hits from rewinding to a half-released checkpoint while keeping
    /// the entry tracked so eviction release can be retried.
    releasing: bool,
}

/// LRU cache of fork checkpoints that preserves transactional ownership:
/// cache-hit rewind and eviction release run BEFORE mutating the cache list
/// so a failure never orphans a live checkpoint (#1353).
struct ForkCache<C> {
    entries: Vec<Fork<C>>,
}

impl<C> Default for ForkCache<C> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
}

impl<C: Copy> ForkCache<C> {
    fn has_exact(&self, prefix: &[(u64, String)], requested_at_ns: u64) -> bool {
        self.entries
            .iter()
            .any(|f| !f.releasing && f.requested_at_ns == requested_at_ns && f.prefix.as_slice() == prefix)
    }

    fn best_fork(&self, raw_steps: &[(u64, String)]) -> Option<(usize, usize)> {
        let mut live_indices = Vec::with_capacity(self.entries.len());
        let mut metas = Vec::with_capacity(self.entries.len());
        for (idx, f) in self.entries.iter().enumerate() {
            if f.releasing {
                continue;
            }
            live_indices.push(idx);
            metas.push(ForkMeta {
                prefix: &f.prefix,
                requested_at_ns: f.requested_at_ns,
                cluster_ns: f.cluster_ns,
            });
        }
        select_best_fork(&metas, raw_steps).map(|(meta_idx, resume_idx)| (live_indices[meta_idx], resume_idx))
    }

    /// Rewinds to `entries[idx]` BEFORE moving it to the MRU position so a
    /// failed rewind never removes or orphans the entry (#1353).
    fn rewind_hit<T>(
        &mut self,
        idx: usize,
        rewind: impl FnOnce(C) -> Result<T>,
    ) -> Result<(T, InMemoryJudgeObserver, Sampler)> {
        let cp = self.entries[idx].checkpoint;
        let out = rewind(cp)?;
        let fork = self.entries.remove(idx);
        let (observer, sampler) = (fork.observer.clone(), fork.sampler.clone());
        self.entries.push(fork);
        Ok((out, observer, sampler))
    }

    /// Inserts `fork` as MRU and, while above `max_kept`, releases the oldest
    /// releasable leaf checkpoint BEFORE removing it so a failed release never
    /// orphans the evicted entry (#1353). `try_release(cp, force)` returns
    /// `None` if `cp` is currently non-releasable (and `!force`), or
    /// `Some(result)` after attempting release. On release failure, marks the
    /// entry `releasing = true` so lookups never rewind to it while future
    /// evictions retry releasing it and drain back down to `max_kept`.
    fn insert_and_evict(
        &mut self,
        fork: Fork<C>,
        max_kept: usize,
        mut try_release: impl FnMut(C, bool) -> Option<Result<()>>,
    ) -> Result<()> {
        self.entries.push(fork);
        while self.entries.len() > max_kept {
            let mut released_idx = None;
            // Retry any previously failed eviction first.
            if let Some(evict_idx) = self.entries.iter().position(|f| f.releasing) {
                let old_cp = self.entries[evict_idx].checkpoint;
                match try_release(old_cp, true) {
                    Some(Ok(())) => released_idx = Some(evict_idx),
                    Some(Err(err)) => {
                        self.entries[evict_idx].releasing = true;
                        return Err(err);
                    }
                    None => break,
                }
            } else {
                for evict_idx in 0..self.entries.len() {
                    let old_cp = self.entries[evict_idx].checkpoint;
                    if let Some(res) = try_release(old_cp, false) {
                        match res {
                            Ok(()) => {
                                released_idx = Some(evict_idx);
                                break;
                            }
                            Err(err) => {
                                self.entries[evict_idx].releasing = true;
                                return Err(err);
                            }
                        }
                    }
                }
            }
            let Some(evict_idx) = released_idx else {
                break;
            };
            self.entries.remove(evict_idx);
        }
        Ok(())
    }
}

struct ForkMeta<'a> {
    prefix: &'a [(u64, String)],
    requested_at_ns: u64,
    cluster_ns: u64,
}

/// Picks the cached fork covering the deepest reusable prefix of `raw_steps`.
/// A fork is reusable when `1 <= m < raw_steps.len()`,
/// `raw_steps[..m] == fork.prefix`, and either `fork.requested_at_ns == raw_steps[m].0`
/// (exact step boundary) or `fork.cluster_ns <= raw_steps[m].0` (earlier point
/// along the same prefix). Among reusable forks, prefers the one furthest along
/// in virtual time, breaking ties by prefix length then exact boundary match.
fn select_best_fork(
    forks: &[ForkMeta<'_>],
    raw_steps: &[(u64, String)],
) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize, (u64, usize, bool))> = None;
    for (idx, fork) in forks.iter().enumerate() {
        let m = fork.prefix.len();
        if m == 0 || m >= raw_steps.len() {
            continue;
        }
        if raw_steps[..m] != fork.prefix[..] {
            continue;
        }
        let target_ns = raw_steps[m].0;
        let exact = fork.requested_at_ns == target_ns;
        if !exact && fork.cluster_ns > target_ns {
            continue;
        }
        let rank = (fork.cluster_ns, m, exact);
        if best.is_none_or(|(_, _, b)| rank > b) {
            best = Some((idx, m, rank));
        }
    }
    best.map(|(idx, m, _)| (idx, m))
}

fn build_run_trace(
    cluster: &mut Cluster,
    reached_fork_boundary: bool,
    actual_fork_ns: u64,
    baseline_probe_counts: &[usize],
    observer: &mut InMemoryJudgeObserver,
) -> Result<RunTrace> {
    let captured = observer.take_trace().unwrap_or_default();
    let raw_nemesis = cluster.take_recorded_nemesis_faults();
    cluster.set_record_nemesis_faults(false);
    if !reached_fork_boundary {
        return Ok(RunTrace {
            reached_fork_boundary: false,
            actual_fork_ns,
            probes: Vec::new(),
            edges: Vec::new(),
            net_events: Vec::new(),
            nemesis_faults: Vec::new(),
            console_lines: Vec::new(),
            probes_truncated: false,
            edges_truncated: false,
            net_truncated: false,
            log_truncated: false,
        });
    }
    let nemesis_faults: Vec<(u64, BranchFault)> = raw_nemesis
        .into_iter()
        .filter(|(ns, _)| *ns >= actual_fork_ns)
        .filter_map(|(ns, kind)| BranchFault::from_fault_kind(&kind).map(|bf| (ns, bf)))
        .collect();
    let coverage = cluster.coverage()?;
    let mut probes: Vec<(u64, u16, String, u8)> = Vec::new();
    let mut edges: Vec<(u16, u64, u32)> = Vec::new();
    let mut probes_truncated = false;
    let mut edges_truncated = false;
    for (node, cov) in coverage.iter().enumerate() {
        let Some(cov) = cov else {
            continue;
        };
        if cov.stats.events_dropped > 0 || cov.stats.sites_full > 0 {
            probes_truncated = true;
        }
        if cov.stats.sancov_lost > 0 || cov.stats.modules_full > 0 {
            edges_truncated = true;
        }
        let node16 = node as u16;
        // Skip events already present in the probe log at trace activation so
        // pre-fork crossings stamped at `actual_fork_ns` are excluded (#1594).
        let skip_events = baseline_probe_counts.get(node).copied().unwrap_or(0);
        for ev in cov.events.iter().skip(skip_events) {
            if ev.time_ns < actual_fork_ns {
                continue;
            }
            let label = cov
                .sites
                .get(&ev.hash)
                .map(|s| s.label())
                .unwrap_or_else(|| format!("#{:016x}", ev.hash));
            probes.push((ev.time_ns, node16, label, ev.bucket));
        }
        // Active edge counters (and carried pre-fork edges) were zeroed at
        // `actual_fork_ns` (#1573), so every non-zero counter is a post-fork
        // hit, including wrapped 8-bit and previously-set Boolean counters.
        for (&module, counters) in &cov.edges {
            for (idx, &c) in counters.iter().enumerate() {
                if c != 0 {
                    edges.push((node16, module, idx as u32));
                }
            }
        }
    }
    // Stable sort by (time_ns, node) so per-node emission order on tied
    // timestamps is preserved for divergence diffing (#1575).
    probes.sort_by_key(|&(t, node, _, _)| (t, node));
    edges.sort_unstable();
    Ok(RunTrace {
        reached_fork_boundary: true,
        actual_fork_ns,
        probes,
        edges,
        net_events: captured.net_events,
        nemesis_faults,
        console_lines: captured.console_lines,
        probes_truncated,
        edges_truncated,
        net_truncated: captured.net_truncated,
        log_truncated: captured.log_truncated,
    })
}

impl WarmCluster {
    fn has_exact_fork(&self, prefix: &[(u64, String)], requested_at_ns: u64) -> bool {
        self.forks.has_exact(prefix, requested_at_ns)
    }

    fn best_fork(&self, raw_steps: &[(u64, String)]) -> Option<(usize, usize)> {
        self.forks.best_fork(raw_steps)
    }

    fn run(
        &mut self,
        raw_steps: &[(u64, String)],
        sample_ns: Option<u64>,
        sancov_seen: bool,
        wall_timeout_ms: Option<u64>,
        budget_deadline_mono_ns: Option<u64>,
        capture_trace_from_ns: Option<u64>,
    ) -> Result<RunResult> {
        let started = Instant::now();
        let now_mono = rewind_vmm::monotonic_now_ns();
        let (deadline, bounded_by_budget) = match effective_worker_deadline(
            wall_timeout_ms,
            budget_deadline_mono_ns,
            now_mono,
            started,
        ) {
            Some(v) => v,
            None => {
                // Global search `time_budget` already elapsed before this
                // worker began running the trial; return immediately without
                // starting guest execution.
                let (seed, schedule) = raw_steps
                    .last()
                    .and_then(|(_, j)| serde_json::from_str::<BranchConfig>(j).ok())
                    .map_or((0, 0), |b| (b.seed, b.schedule));
                return Ok(RunResult {
                    outcome: BranchOutcome {
                        seed,
                        schedule,
                        passed: false,
                        stop: ClusterStop::TimedOut,
                        cluster_ns: self.cluster.cluster_ns(),
                        cluster_step: self.cluster.cluster_step(),
                        wall_ms: 0,
                        rewind_us: 0,
                        pages_rewritten: 0,
                        failure_reasons: vec![crate::cluster::CLUSTER_WALL_TIMEOUT_REASON.into()],
                        depth: raw_steps.len().saturating_sub(1),
                        lineage: Vec::new(),
                        features: 0,
                        new_features: 0,
                        corpus_entry: None,
                        at_ms: 0,
                        budget_cutoff: true,
                        error: None,
                    },
                    coverage: RunCoverage::default(),
                    trace: None,
                });
            }
        };
        let steps: Vec<(u64, BranchConfig)> = raw_steps
            .iter()
            .map(|(at, json)| Ok((*at, serde_json::from_str(json)?)))
            .collect::<Result<_>>()
            .context("decoding explore branch config")?;
        let kept = (steps.len() > 1)
            .then(|| self.best_fork(raw_steps))
            .flatten()
            .filter(|&(i, _)| {
                capture_trace_from_ns
                    .is_none_or(|t| self.forks.entries[i].cluster_ns <= t)
            });

        let t_rewind = Instant::now();
        let (stats, mut observer, mut sampler, start_idx) = match kept {
            Some((i, resume_idx)) => {
                // Start from the deepest cached prefix checkpoint on this
                // worker and promote it to most recently used.
                let cluster = &mut self.cluster;
                let (stats, observer, sampler) = self.forks.rewind_hit(i, |cp| cluster.rewind(cp))?;
                (stats, observer, sampler, resume_idx)
            }
            None => (
                self.cluster.rewind(self.root)?,
                self.root_observer.clone(),
                Sampler::new(self.edge_buckets, self.edge_node_mask.clone()),
                0,
            ),
        };
        let any_edge_enabled =
            self.edge_node_mask.is_empty() || self.edge_node_mask.iter().any(|&on| on);
        let effective_sample_ns = effective_branch_sample_ns(
            self.always_sample,
            any_edge_enabled,
            &mut self.sancov_sampling,
            sample_ns,
            sancov_seen,
        );
        let rewind_us = t_rewind.elapsed().as_micros() as u64;
        self.cluster.set_record_nemesis_faults(false);
        let mut trace_enabled = false;
        let mut actual_fork_ns = capture_trace_from_ns.unwrap_or(0);
        let mut baseline_probe_counts: Vec<usize> = Vec::new();
        let activate_trace = |cluster: &mut Cluster,
                              observer: &mut InMemoryJudgeObserver,
                              trace_enabled: &mut bool,
                              actual_fork_ns: &mut u64,
                              baseline_probe_counts: &mut Vec<usize>|
         -> Result<()> {
            let now_ns = cluster.cluster_ns();
            *actual_fork_ns = now_ns;
            *baseline_probe_counts = cluster
                .coverage()?
                .into_iter()
                .map(|c| c.map_or(0, |cov| cov.events.len()))
                .collect();
            cluster.clear_edge_counters_for_trace()?;
            cluster.set_record_nemesis_faults(true);
            observer.enable_trace(now_ns);
            *trace_enabled = true;
            Ok(())
        };
        let mut outcome = None;
        for (step_idx, (at_ns, branch)) in steps.iter().enumerate().skip(start_idx) {
            if let Some(trace_ns) = capture_trace_from_ns
                && !trace_enabled
                && self.cluster.cluster_ns() >= trace_ns
            {
                activate_trace(
                    &mut self.cluster,
                    &mut observer,
                    &mut trace_enabled,
                    &mut actual_fork_ns,
                    &mut baseline_probe_counts,
                )?;
            }
            if *at_ns > self.cluster.cluster_ns() {
                if let Some(trace_ns) = capture_trace_from_ns
                    && !trace_enabled
                    && trace_ns < *at_ns
                {
                    let pre = run_sampled(
                        &mut self.cluster,
                        &mut observer,
                        &mut sampler,
                        effective_sample_ns,
                        Some(trace_ns),
                        deadline,
                    )?;
                    if pre.stop != ClusterStop::Paused {
                        outcome = Some(pre);
                        break;
                    }
                    activate_trace(
                        &mut self.cluster,
                        &mut observer,
                        &mut trace_enabled,
                        &mut actual_fork_ns,
                        &mut baseline_probe_counts,
                    )?;
                }
                let out = run_sampled(
                    &mut self.cluster,
                    &mut observer,
                    &mut sampler,
                    effective_sample_ns,
                    Some(*at_ns),
                    deadline,
                )?;
                if out.stop != ClusterStop::Paused {
                    outcome = Some(out);
                    break;
                }
            }
            if capture_trace_from_ns.is_none()
                && step_idx >= 1
                && !self.has_exact_fork(&raw_steps[..step_idx], *at_ns)
            {
                self.keep_fork(
                    raw_steps[..step_idx].to_vec(),
                    *at_ns,
                    self.cluster.cluster_ns(),
                    &observer,
                    &sampler,
                )?;
            }
            if let Some(trace_ns) = capture_trace_from_ns
                && !trace_enabled
                && self.cluster.cluster_ns() >= trace_ns
            {
                activate_trace(
                    &mut self.cluster,
                    &mut observer,
                    &mut trace_enabled,
                    &mut actual_fork_ns,
                    &mut baseline_probe_counts,
                )?;
            }
            // Deliver committed immediate and zero-delay branch fault events to
            // `observer` so both lifecycle tracking (#1560) and divergence
            // diffing (#1552) observe the exact branching fault.
            self.cluster.branch_in_place_observed(branch, &mut observer)?;
        }
        let outcome = match outcome {
            Some(o) => o,
            None => {
                if let Some(trace_ns) = capture_trace_from_ns
                    && !trace_enabled
                {
                    if trace_ns > self.cluster.cluster_ns() {
                        let pre = run_sampled(
                            &mut self.cluster,
                            &mut observer,
                            &mut sampler,
                            effective_sample_ns,
                            Some(trace_ns),
                            deadline,
                        )?;
                        if pre.stop != ClusterStop::Paused {
                            outcome = Some(pre);
                        }
                    }
                    if outcome.is_none() {
                        activate_trace(
                            &mut self.cluster,
                            &mut observer,
                            &mut trace_enabled,
                            &mut actual_fork_ns,
                            &mut baseline_probe_counts,
                        )?;
                    }
                }
                match outcome {
                    Some(o) => o,
                    None => run_sampled(
                        &mut self.cluster,
                        &mut observer,
                        &mut sampler,
                        effective_sample_ns,
                        None,
                        deadline,
                    )?,
                }
            }
        };
        let wall_ms = started.elapsed().as_millis() as u64;

        let mut failure_reasons = Vec::new();
        for (idx, (name, role)) in self.node_meta.iter().enumerate() {
            let assertions = std::mem::take(&mut observer.failed_assertions[idx]);
            let verdict = judge_cluster_node_with_assertions(
                *role,
                self.stop_when,
                outcome.stop,
                observer.statuses[idx],
                outcome.nodes[idx].crashed,
                assertions,
            );
            if let Verdict::Failed { reasons } = &verdict {
                for r in reasons {
                    failure_reasons.push(format!("node {name}: {}", format_reason(r)));
                }
            }
        }
        append_cluster_stop_failure(outcome.stop, self.stop_when, &mut failure_reasons);
        let trace = match capture_trace_from_ns {
            Some(_) => Some(build_run_trace(
                &mut self.cluster,
                trace_enabled,
                actual_fork_ns,
                &baseline_probe_counts,
                &mut observer,
            )?),
            None => None,
        };
        let t_finish = rewind_vmm::profile_stats::enabled().then(Instant::now);
        let coverage = sampler.finish(&self.cluster, &observer.lifecycle_resets)?;
        if let Some(t) = t_finish {
            rewind_vmm::profile_stats::add(
                &rewind_vmm::profile_stats::STATS.finish_ns,
                t.elapsed().as_nanos() as u64,
            );
        }
        self.sancov_sampling.record_run(&coverage.stats);
        let (seed, schedule) = steps.last().map_or((0, 0), |(_, b)| (b.seed, b.schedule));
        Ok(RunResult {
            outcome: BranchOutcome {
                seed,
                schedule,
                passed: failure_reasons.is_empty(),
                stop: outcome.stop,
                cluster_ns: outcome.cluster_ns,
                cluster_step: outcome.cluster_step,
                wall_ms,
                rewind_us,
                pages_rewritten: stats.pages_rewritten,
                failure_reasons,
                depth: steps.len().saturating_sub(1),
                lineage: Vec::new(),
                features: coverage.features.len(),
                new_features: 0,
                corpus_entry: None,
                at_ms: 0,
                budget_cutoff: bounded_by_budget && outcome.stop == ClusterStop::TimedOut,
                error: None,
            },
            coverage,
            trace,
        })
    }
}

const WARM_ROOT_CACHE_VERSION: u32 = 1;
const WARM_ROOT_META_FILE: &str = "meta.json";
const WARM_ROOT_KF_FILE: &str = "root.kf";
const WARM_ROOT_STORE_DIR: &str = "store";

static WARM_ROOT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WarmRootMeta {
    version: u32,
    cache_key: String,
    /// BLAKE3 hex digest of `root.kf`, cryptographically binding the persisted
    /// observer metadata and cluster keyframe together (#3001).
    kf_blake3: String,
    root_ns: u64,
    always_sample: bool,
    statuses: Vec<Option<i32>>,
    failed_assertions: Vec<Vec<rewind_trace::verdict::FailedAssertion>>,
    lifecycle_resets: Vec<(u64, usize, LifecycleResetKind)>,
    node_slice_ns: Vec<u64>,
}

/// On-disk envelope for `meta.json`, verifying that observer metadata was not
/// truncated or corrupted before trusting verdict/status fields (#3001).
#[derive(Clone, Debug, Serialize, Deserialize)]
struct WarmRootEnvelope {
    payload_json: String,
    payload_blake3: String,
}

impl WarmRootEnvelope {
    fn seal(meta: &WarmRootMeta) -> Result<Vec<u8>> {
        let payload_json =
            serde_json::to_string(meta).context("encoding warm-root metadata payload")?;
        let payload_blake3 = blake3::hash(payload_json.as_bytes()).to_hex().to_string();
        serde_json::to_vec(&Self {
            payload_json,
            payload_blake3,
        })
        .context("encoding warm-root metadata envelope")
    }

    fn open(bytes: &[u8]) -> Result<WarmRootMeta> {
        let env: Self =
            serde_json::from_slice(bytes).context("decoding warm-root metadata envelope")?;
        let actual = blake3::hash(env.payload_json.as_bytes()).to_hex().to_string();
        if actual != env.payload_blake3 {
            bail!("warm-root metadata digest mismatch");
        }
        serde_json::from_str(&env.payload_json).context("decoding warm-root metadata payload")
    }
}

/// Creates a private (`0700` on Unix) directory under `parent`, failing on
/// collisions and retrying with a fresh suffix so we never reuse or adopt an
/// existing directory (#3004).
fn create_private_unique_dir(parent: &Path, prefix: &str) -> Result<PathBuf> {
    ensure_private_dir(parent)?;
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    for _ in 0..64 {
        let seq = WARM_ROOT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!("{prefix}-{pid}-{nanos:x}-{seq}"));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("creating private directory {}", candidate.display())
                });
            }
        }
    }
    bail!(
        "exhausted retries creating unique private directory under {}",
        parent.display()
    )
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .with_context(|| format!("creating private directory {}", dir.display()))
}

const WARM_ROOT_INPUTS_DIR: &str = ".inputs";

/// Seals `path` into a content-addressed read-only copy under
/// `cache_parent/.inputs/<blake3>` using a single open file descriptor so both
/// cache-key hashing and VM boot/restore read the exact same immutable bytes
/// even if the caller's original path is concurrently replaced (#3022).
fn seal_input_file(
    cache_parent: &Path,
    path: &Path,
    memo: &mut HashMap<PathBuf, (PathBuf, [u8; 32])>,
) -> Result<(PathBuf, [u8; 32])> {
    if let Some(entry) = memo.get(path) {
        return Ok(entry.clone());
    }
    let inputs_dir = cache_parent.join(WARM_ROOT_INPUTS_DIR);
    ensure_private_dir(&inputs_dir)?;

    let mut file = std::fs::File::open(path)
        .with_context(|| format!("opening {} to seal warm-root input", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut hashed_len = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("reading {} to seal warm-root input", path.display()))?;
        if n == 0 {
            break;
        }
        hashed_len += n as u64;
        hasher.update(&buf[..n]);
    }
    let hash = *hasher.finalize().as_bytes();
    let hex = blake3::Hash::from(hash).to_hex();
    let final_path = inputs_dir.join(hex.as_str());

    let already_sealed = std::fs::metadata(&final_path)
        .ok()
        .is_some_and(|m| m.is_file() && m.len() == hashed_len)
        && hash_file_once(&final_path).ok() == Some(hash);
    if !already_sealed {
        use std::io::Seek;
        file.seek(std::io::SeekFrom::Start(0))
            .with_context(|| format!("rewinding {} to seal warm-root input", path.display()))?;
        let seq = WARM_ROOT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = inputs_dir.join(format!(".tmp-{hex}-{}-{seq}", std::process::id()));
        let write_res: Result<()> = (|| {
            let mut out = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&tmp_path)
                .with_context(|| format!("creating sealed input {}", tmp_path.display()))?;
            let mut verify = blake3::Hasher::new();
            loop {
                let n = file.read(&mut buf).with_context(|| {
                    format!("copying {} into sealed warm-root input", path.display())
                })?;
                if n == 0 {
                    break;
                }
                verify.update(&buf[..n]);
                out.write_all(&buf[..n]).with_context(|| {
                    format!("writing sealed input {}", tmp_path.display())
                })?;
            }
            out.sync_all()
                .with_context(|| format!("syncing sealed input {}", tmp_path.display()))?;
            if *verify.finalize().as_bytes() != hash {
                bail!(
                    "input file {} changed while sealing for warm-root cache",
                    path.display()
                );
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o444));
            }
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
        // Atomically install (or heal a damaged same-length copy) at `final_path` (#3036).
        if let Err(e) = std::fs::rename(&tmp_path, &final_path) {
            let _ = std::fs::remove_file(&tmp_path);
            if hash_file_once(&final_path).ok() != Some(hash) {
                return Err(e).with_context(|| {
                    format!("publishing sealed input {}", final_path.display())
                });
            }
        }
    }

    let res = (final_path, hash);
    memo.insert(path.to_path_buf(), res.clone());
    Ok(res)
}

type NodeInputDigests = ([u8; 32], Option<[u8; 32]>, Option<[u8; 32]>);

/// Seals mutable external kernel and rootfs files under `cache_parent/.inputs`,
/// pins `disk_image_hash` for `VirtualDisk::open` fd verification, and returns
/// `(sealed_config, cache_key)` computed from the exact sealed content hashes
/// (#3022).
fn seal_config_and_cache_key(
    cache_parent: &Path,
    base_config: &ClusterConfig,
    root_until_ns: u64,
    warm_until_signal: Option<&str>,
) -> Result<(ClusterConfig, String)> {
    let mut sealed = base_config.clone();
    let mut sealed_memo: HashMap<PathBuf, (PathBuf, [u8; 32])> = HashMap::new();
    let mut disk_memo: HashMap<PathBuf, [u8; 32]> = HashMap::new();
    let mut node_digests: Vec<NodeInputDigests> = Vec::with_capacity(sealed.nodes.len());

    for node in &mut sealed.nodes {
        let (sealed_kernel, kh) =
            seal_input_file(cache_parent, &node.config.kernel, &mut sealed_memo)?;
        node.config.kernel = sealed_kernel;

        let ih = if let Some(img) = node.config.image.as_ref() {
            let (sealed_img, h) = seal_input_file(cache_parent, img, &mut sealed_memo)?;
            node.config.image = Some(sealed_img);
            Some(h)
        } else {
            None
        };

        let dh = if let Some(disk_img) = node.config.disk_image.as_ref() {
            let actual = hash_file_cached(disk_img, &mut disk_memo)?;
            // Preserve any digest pinned by the cluster manifest, failing
            // closed if the disk image changed on disk (#3034).
            if let Some(pinned) = node.config.disk_image_hash {
                if actual != pinned {
                    bail!(
                        "node {:?} base disk image {} changed from manifest digest \
                         (expected {}, got {})",
                        node.name,
                        disk_img.display(),
                        blake3::Hash::from(pinned).to_hex(),
                        blake3::Hash::from(actual).to_hex()
                    );
                }
                Some(pinned)
            } else {
                // `VirtualDisk::open` verifies `disk_image_hash` against the
                // exact opened FD so a replacement fails closed (#3022).
                node.config.disk_image_hash = Some(actual);
                Some(actual)
            }
        } else {
            None
        };

        node_digests.push((kh, ih, dh));
    }

    let key = warm_root_cache_key_with_digests(
        &sealed,
        root_until_ns,
        warm_until_signal,
        &node_digests,
    )?;
    Ok((sealed, key))
}

fn hash_file_once(path: &Path) -> Result<[u8; 32]> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("opening {} for warm-root digest check", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("reading {} for warm-root digest check", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}

fn hash_file_cached(
    path: &Path,
    memo: &mut HashMap<PathBuf, [u8; 32]>,
) -> Result<[u8; 32]> {
    if let Some(&h) = memo.get(path) {
        return Ok(h);
    }
    let hash = hash_file_once(path)?;
    memo.insert(path.to_path_buf(), hash);
    Ok(hash)
}

fn warm_root_cache_key_with_digests(
    base_config: &ClusterConfig,
    root_until_ns: u64,
    warm_until_signal: Option<&str>,
    node_digests: &[NodeInputDigests],
) -> Result<String> {
    let mut h = blake3::Hasher::new();
    h.update(b"rewind-warm-root-v");
    h.update(&WARM_ROOT_CACHE_VERSION.to_le_bytes());
    h.update(std::env::consts::OS.as_bytes());
    h.update(&[0]);
    h.update(std::env::consts::ARCH.as_bytes());
    h.update(&[0]);
    h.update(&root_until_ns.to_le_bytes());
    if let Some(sig) = warm_until_signal {
        h.update(b"warm-until-signal");
        h.update(&(sig.len() as u64).to_le_bytes());
        h.update(sig.as_bytes());
    }
    h.update(&base_config.slice_ns.to_le_bytes());
    h.update(&bincode::serialize(&base_config.stop_when)?);
    h.update(&bincode::serialize(&base_config.max_virtual_ns)?);
    h.update(&bincode::serialize(&base_config.stop_at_step)?);
    h.update(serde_json::to_string(&base_config.network)?.as_bytes());
    h.update(&rewind_vmm::pv::CLUSTER_EXITS_CLOCK_STRIDE.to_le_bytes());
    h.update(&rewind_vmm::pv::TRACE_FLAG_BUFFER_SWITCH.to_le_bytes());
    if base_config
        .nodes
        .iter()
        .any(|n| n.config.cpu == CpuModel::Host)
    {
        h.update(b"host-cpu-fp");
        h.update(&rewind_vmm::host_cpu_fingerprint()?);
    }

    h.update(&(base_config.nodes.len() as u64).to_le_bytes());
    for (node, (kh, ih, dh)) in base_config.nodes.iter().zip(node_digests.iter()) {
        // Normalize host-specific input file paths before serializing `node`
        // because exact content digests (`kh`, `ih`, `dh`) uniquely identify
        // those inputs independently of sealed path location.
        let mut norm = node.clone();
        norm.config.kernel = PathBuf::new();
        norm.config.image = norm.config.image.as_ref().map(|_| PathBuf::new());
        norm.config.disk_image = norm.config.disk_image.as_ref().map(|_| PathBuf::new());
        norm.config.disk_image_hash = *dh;
        h.update(&bincode::serialize(&norm)?);
        h.update(kh);
        if let Some(img_h) = ih {
            h.update(&[1]);
            h.update(img_h);
        } else {
            h.update(&[0]);
        }
        if let Some(disk_h) = dh {
            h.update(&[1]);
            h.update(disk_h);
        } else {
            h.update(&[0]);
        }
    }
    Ok(h.finalize().to_hex().to_string())
}

/// Computes a content-addressed BLAKE3 key covering every VM, kernel, initrd,
/// image, disk, network, and scheduling input that determines the warm root at
/// `root_until_ns`.
#[cfg(test)]
fn warm_root_cache_key(base_config: &ClusterConfig, root_until_ns: u64) -> Result<String> {
    warm_root_cache_key_with_signal(base_config, root_until_ns, None)
}

#[cfg(test)]
fn warm_root_cache_key_with_signal(
    base_config: &ClusterConfig,
    root_until_ns: u64,
    warm_until_signal: Option<&str>,
) -> Result<String> {
    let mut file_hashes: HashMap<PathBuf, [u8; 32]> = HashMap::new();
    let mut digests = Vec::with_capacity(base_config.nodes.len());
    for node in &base_config.nodes {
        let kh = hash_file_cached(&node.config.kernel, &mut file_hashes)?;
        let ih = match node.config.image.as_ref() {
            Some(img) => Some(hash_file_cached(img, &mut file_hashes)?),
            None => None,
        };
        let dh = match node.config.disk_image.as_ref() {
            Some(disk_img) => Some(hash_file_cached(disk_img, &mut file_hashes)?),
            None => None,
        };
        digests.push((kh, ih, dh));
    }
    warm_root_cache_key_with_digests(base_config, root_until_ns, warm_until_signal, &digests)
}

fn warm_root_entry_looks_ready(dir: &Path) -> bool {
    dir.join(WARM_ROOT_META_FILE).is_file()
        && dir.join(WARM_ROOT_KF_FILE).is_file()
        && dir.join(WARM_ROOT_STORE_DIR).is_dir()
}

/// Atomically saves a freshly-warmed cluster root into `cache_parent/<key>`
/// using a self-contained `rewind-store` plus the canonical `ClusterKeyframe`
/// codec (`crate::cluster::encode_keyframe`), staged in a sibling `.tmp-*` dir
/// before rename.
fn save_warm_root(
    cluster: &mut Cluster,
    root_observer: &InMemoryJudgeObserver,
    always_sample: bool,
    cache_parent: &Path,
    cache_key: &str,
) -> Result<PathBuf> {
    ensure_private_dir(cache_parent)
        .with_context(|| format!("creating warm-root cache dir {}", cache_parent.display()))?;
    let final_dir = cache_parent.join(cache_key);
    if warm_root_entry_looks_ready(&final_dir) {
        return Ok(final_dir);
    }
    let tmp_dir = create_private_unique_dir(cache_parent, &format!(".tmp-{cache_key}"))
        .with_context(|| {
            format!(
                "creating warm-root staging dir under {}",
                cache_parent.display()
            )
        })?;

    let write_res: Result<()> = (|| {
        let mut store = rewind_store::Store::open(&tmp_dir.join(WARM_ROOT_STORE_DIR))
            .context("opening warm-root page store")?;
        let node_parents = vec![None; root_observer.statuses.len()];
        let mut pages = crate::keyframes::StorePages(&mut store);
        let kf = cluster
            .keyframe(&mut pages, None, &node_parents)
            .context("capturing warm-root cluster keyframe")?;
        store.sync().context("syncing warm-root page store")?;
        drop(store);

        let kf_bytes = crate::cluster::encode_keyframe(&kf)
            .context("encoding warm-root cluster keyframe")?;
        let kf_blake3 = blake3::hash(&kf_bytes).to_hex().to_string();
        std::fs::write(tmp_dir.join(WARM_ROOT_KF_FILE), &kf_bytes)
            .context("writing warm-root cluster keyframe")?;

        let meta = WarmRootMeta {
            version: WARM_ROOT_CACHE_VERSION,
            cache_key: cache_key.to_string(),
            kf_blake3,
            root_ns: cluster.cluster_ns(),
            always_sample,
            statuses: root_observer.statuses.clone(),
            failed_assertions: root_observer.failed_assertions.clone(),
            lifecycle_resets: root_observer.lifecycle_resets.clone(),
            node_slice_ns: root_observer.node_slice_ns().to_vec(),
        };
        let meta_bytes = WarmRootEnvelope::seal(&meta)?;
        std::fs::write(tmp_dir.join(WARM_ROOT_META_FILE), &meta_bytes)
            .context("writing warm-root metadata")?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Err(e);
    }
    match std::fs::rename(&tmp_dir, &final_dir) {
        Ok(()) => Ok(final_dir),
        Err(_) if warm_root_entry_looks_ready(&final_dir) => {
            let _ = std::fs::remove_dir_all(&tmp_dir);
            Ok(final_dir)
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp_dir);
            Err(e).with_context(|| {
                format!(
                    "publishing warm-root cache entry {}",
                    final_dir.display()
                )
            })
        }
    }
}

#[cfg(unix)]
fn dir_inode(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn dir_inode(_path: &Path) -> Option<(u64, u64)> {
    None
}

enum WarmRootLoadError {
    /// Verified cache integrity/compatibility failure (metadata, digest, key,
    /// version, keyframe, or page store corrupt/missing); safe to evict.
    Corrupt(anyhow::Error),
    /// Host/hypervisor runtime failure (VM allocation, KVM/HVF error, OOM);
    /// must NOT evict a healthy shared cache entry (#3023).
    Runtime(anyhow::Error),
}

impl WarmRootLoadError {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::Corrupt(e) | Self::Runtime(e) => e,
        }
    }
}

/// True when an error reflects a transient host OS resource or permission
/// condition (e.g. `EMFILE`, `ENFILE`, `ENOMEM`, `EACCES`) that must NOT cause
/// eviction of a healthy shared warm-root cache entry (#3037).
fn is_transient_host_io_error(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
            if matches!(
                io_err.kind(),
                std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::OutOfMemory
                    | std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::Interrupted
            ) {
                return true;
            }
            #[cfg(unix)]
            if matches!(
                io_err.raw_os_error(),
                Some(
                    libc::EMFILE
                        | libc::ENFILE
                        | libc::ENOMEM
                        | libc::EAGAIN
                        | libc::EACCES
                        | libc::EPERM
                )
            ) {
                return true;
            }
        }
    }
    let msg = format!("{err:#}");
    msg.contains("Too many open files")
        || msg.contains("Cannot allocate memory")
        || msg.contains("Permission denied")
}

/// True when an error (including one propagated across an HVF child-worker IPC
/// boundary where the child opened the page store directly) indicates a
/// verified page-store integrity/corruption failure rather than a host runtime
/// failure (#3037).
fn is_store_integrity_error(err: &anyhow::Error) -> bool {
    if is_transient_host_io_error(err) {
        return false;
    }
    let msg = format!("{err:#}");
    msg.contains("in the store is damaged")
        || msg.contains("is not in the store")
        || msg.contains("bytes, expected")
        || msg.contains("zstd")
        || msg.contains("failed to fill whole buffer")
        || msg.contains("unexpected end of file")
}

fn classify_cache_io_err(err: anyhow::Error) -> WarmRootLoadError {
    if is_transient_host_io_error(&err) {
        WarmRootLoadError::Runtime(err)
    } else {
        WarmRootLoadError::Corrupt(err)
    }
}

struct TrackingReadPages<'a> {
    store: &'a rewind_store::Store,
    store_failed: &'a AtomicBool,
}

impl rewind_vmm::snapshot::Pages for TrackingReadPages<'_> {
    fn put_all(&mut self, _pages: &[&[u8]]) -> Result<Vec<[u8; 32]>> {
        bail!("warm-root page store is read-only")
    }

    fn get(&self, hash: &[u8; 32], out: &mut [u8]) -> Result<()> {
        match self.store.get(hash, out) {
            Ok(()) => Ok(()),
            Err(e) => {
                if !is_transient_host_io_error(&e) {
                    self.store_failed.store(true, Ordering::Relaxed);
                }
                Err(e)
            }
        }
    }

    fn store_path(&self) -> Option<&Path> {
        Some(self.store.path())
    }
}

/// Restores a [`WarmCluster`] from a previously saved warm-root directory,
/// failing closed on any version, key, metadata, keyframe, or store error, and
/// distinguishing cache integrity failures from host/hypervisor runtime errors
/// (#3023, #3035, #3037).
fn load_warm_root(
    config: ClusterConfig,
    entry_dir: &Path,
    expected_key: Option<&str>,
    edge_buckets: EdgeBuckets,
    edge_node_mask: Vec<bool>,
) -> std::result::Result<(WarmCluster, u64), WarmRootLoadError> {
    let boot_started = Instant::now();
    let stop_when = config.stop_when;
    let node_meta: Vec<(String, NodeRole)> = config
        .nodes
        .iter()
        .map(|n| (n.name.clone(), n.role))
        .collect();

    let meta_bytes = std::fs::read(entry_dir.join(WARM_ROOT_META_FILE))
        .with_context(|| format!("reading warm-root metadata in {}", entry_dir.display()))
        .map_err(classify_cache_io_err)?;
    let meta = WarmRootEnvelope::open(&meta_bytes).map_err(WarmRootLoadError::Corrupt)?;
    if meta.version != WARM_ROOT_CACHE_VERSION {
        return Err(WarmRootLoadError::Corrupt(anyhow!(
            "warm-root cache version {} does not match {}",
            meta.version,
            WARM_ROOT_CACHE_VERSION
        )));
    }
    if let Some(key) = expected_key
        && meta.cache_key != key
    {
        return Err(WarmRootLoadError::Corrupt(anyhow!(
            "warm-root cache key mismatch"
        )));
    }
    if meta.statuses.len() != node_meta.len()
        || meta.failed_assertions.len() != node_meta.len()
        || meta.node_slice_ns.len() != node_meta.len()
    {
        return Err(WarmRootLoadError::Corrupt(anyhow!(
            "warm-root metadata node count mismatch"
        )));
    }

    let kf_bytes = std::fs::read(entry_dir.join(WARM_ROOT_KF_FILE))
        .with_context(|| format!("reading warm-root keyframe in {}", entry_dir.display()))
        .map_err(classify_cache_io_err)?;
    let actual_kf_blake3 = blake3::hash(&kf_bytes).to_hex().to_string();
    if actual_kf_blake3 != meta.kf_blake3 {
        return Err(WarmRootLoadError::Corrupt(anyhow!(
            "warm-root keyframe digest mismatch"
        )));
    }
    let mut kf = crate::cluster::decode_keyframe(&kf_bytes)
        .context("decoding warm-root cluster keyframe")
        .map_err(WarmRootLoadError::Corrupt)?;
    if kf.nodes.len() != node_meta.len() {
        return Err(WarmRootLoadError::Corrupt(anyhow!(
            "warm-root keyframe node count mismatch"
        )));
    }
    if kf.cluster_ns != meta.root_ns {
        return Err(WarmRootLoadError::Corrupt(anyhow!(
            "warm-root keyframe cluster_ns {} does not match metadata {}",
            kf.cluster_ns,
            meta.root_ns
        )));
    }
    // Rebind cached disk snapshots from the publisher's original path to the
    // caller's current verified base disk path after confirming matching BLAKE3
    // digests (#3035).
    for (node_cfg, nk) in config.nodes.iter().zip(kf.nodes.iter_mut()) {
        if let Some(disk_snap) = nk.disk.as_mut()
            && let Some(snap_hash) = disk_snap.base_image_hash
        {
            match (
                node_cfg.config.disk_image.as_ref(),
                node_cfg.config.disk_image_hash,
            ) {
                (Some(cur_path), Some(cur_hash)) if cur_hash == snap_hash => {
                    disk_snap.base_image = Some(cur_path.clone());
                }
                _ => {
                    return Err(WarmRootLoadError::Corrupt(anyhow!(
                        "warm-root disk snapshot base digest does not match node config"
                    )));
                }
            }
        }
    }
    let store = rewind_store::Store::open(&entry_dir.join(WARM_ROOT_STORE_DIR))
        .context("opening warm-root page store")
        .map_err(classify_cache_io_err)?;
    for nk in &kf.nodes {
        if let Some(k) = nk.keyframe.as_ref() {
            for (_, hash) in &k.pages {
                if *hash != rewind_vmm::snapshot::ZERO_PAGE && !store.contains(hash) {
                    return Err(WarmRootLoadError::Corrupt(anyhow!(
                        "warm-root page store missing keyframe page"
                    )));
                }
            }
        }
    }

    let store_failed = AtomicBool::new(false);
    let pages = TrackingReadPages {
        store: &store,
        store_failed: &store_failed,
    };
    let mut cluster = match Cluster::restore(config, &[kf], &pages, &[], DirtyLog::On)
        .context("restoring cluster from warm-root snapshot")
    {
        Ok(c) => c,
        Err(e) => {
            return Err(
                if !is_transient_host_io_error(&e)
                    && (store_failed.load(Ordering::Relaxed) || is_store_integrity_error(&e))
                {
                    WarmRootLoadError::Corrupt(e)
                } else {
                    WarmRootLoadError::Runtime(e)
                },
            );
        }
    };
    drop(store);

    cluster.enable_switch_coverage();
    let root = cluster.checkpoint().map_err(WarmRootLoadError::Runtime)?;
    let root_ns = cluster.cluster_ns();
    if root_ns != meta.root_ns {
        return Err(WarmRootLoadError::Corrupt(anyhow!(
            "warm-root cluster_ns {root_ns} does not match metadata {}",
            meta.root_ns
        )));
    }
    let root_vm_gens = cluster.node_vm_gens();
    let root_observer = InMemoryJudgeObserver::from_warm_root(
        meta.statuses,
        meta.failed_assertions,
        meta.lifecycle_resets,
        meta.node_slice_ns,
    );
    let boot_ms = boot_started.elapsed().as_millis() as u64;
    if rewind_vmm::profile_stats::enabled() {
        eprintln!(
            "{} wall={}ms",
            rewind_vmm::profile_stats::STATS.format_summary(&format!(
                "worker-pid={} RESTORE_ROOT",
                std::process::id()
            )),
            boot_ms
        );
        rewind_vmm::profile_stats::STATS.reset();
    }
    Ok((
        WarmCluster {
            cluster,
            root,
            root_ns,
            root_vm_gens,
            root_observer,
            node_meta,
            stop_when,
            forks: ForkCache::default(),
            sancov_sampling: SancovSampling::default(),
            always_sample: meta.always_sample,
            edge_buckets,
            edge_node_mask,
        },
        boot_ms,
    ))
}

impl WarmCluster {
    /// Boots a cluster up to `root_until_ns` (or restores from `warm_root`),
    /// recording warm-up assertions and exit marks in `root_observer`,
    /// optionally publishing the warm root to `save_warm_root_target`, and takes
    /// the shared in-RAM root checkpoint (#1365).
    fn boot(
        config: ClusterConfig,
        root_until_ns: u64,
        warm_until_signal: Option<&str>,
        edge_buckets: EdgeBuckets,
        edge_node_mask: Vec<bool>,
        warm_root: Option<(&Path, &str)>,
        save_warm_root_target: Option<(&Path, &str)>,
    ) -> Result<(WarmCluster, u64)> {
        if let Some((dir, expected_key)) = warm_root {
            return load_warm_root(
                config,
                dir,
                Some(expected_key),
                edge_buckets,
                edge_node_mask,
            )
            .map_err(WarmRootLoadError::into_anyhow);
        }
        let stop_when = config.stop_when;
        let node_meta: Vec<(String, NodeRole)> = config
            .nodes
            .iter()
            .map(|n| (n.name.clone(), n.role))
            .collect();
        let boot_started = Instant::now();
        let mut cluster = Cluster::boot(config, DirtyLog::On)?;
        let mut root_observer = InMemoryJudgeObserver::new(node_meta.len());
        if let Some(sig) = warm_until_signal {
            root_observer.set_stop_on_signal(Some(sig.to_string()));
            let cap = (root_until_ns > 0).then_some(root_until_ns);
            let out = cluster.run(&mut root_observer, cap, None)?;
            if !root_observer.signal_matched() {
                bail!(
                    "the cluster ended ({:?}) at {:.1} ms of virtual time before guest emitted \
                     warm signal {sig:?}",
                    out.stop,
                    out.cluster_ns as f64 / 1e6,
                );
            }
            root_observer.set_stop_on_signal(None);
        } else if root_until_ns > 0 {
            let out = cluster.run(&mut root_observer, Some(root_until_ns), None)?;
            if out.stop != ClusterStop::Paused {
                bail!(
                    "the cluster ended ({:?}) at {:.1} ms of virtual time, before the warm root \
                     at {} ms: branches would start after the run; give a smaller --warm-ms",
                    out.stop,
                    out.cluster_ns as f64 / 1e6,
                    root_until_ns / 1_000_000
                );
            }
        }
        // Enable black-box NetSwitch coverage and reset guest syscall coverage
        // right before the warm root checkpoint so every branch starts from a
        // clean post-root baseline.
        cluster.enable_switch_coverage();
        cluster.clear_syscall_coverage()?;
        let always_sample = should_always_sample(cluster.cluster_ns(), &cluster.coverage()?);
        if let Some((parent, key)) = save_warm_root_target {
            // Best-effort cache publication using the exact immutable inputs
            // sealed by the coordinator before worker spawn (#3022).
            let _ = save_warm_root(&mut cluster, &root_observer, always_sample, parent, key);
        }
        let root = cluster.checkpoint()?;
        let root_ns = cluster.cluster_ns();
        let root_vm_gens = cluster.node_vm_gens();
        let boot_ms = boot_started.elapsed().as_millis() as u64;
        if rewind_vmm::profile_stats::enabled() {
            eprintln!(
                "{} wall={}ms",
                rewind_vmm::profile_stats::STATS.format_summary(&format!(
                    "worker-pid={} BOOT",
                    std::process::id()
                )),
                boot_ms
            );
            rewind_vmm::profile_stats::STATS.reset();
        }
        Ok((
            WarmCluster {
                cluster,
                root,
                root_ns,
                root_vm_gens,
                root_observer,
                node_meta,
                stop_when,
                forks: ForkCache::default(),
                sancov_sampling: SancovSampling::default(),
                always_sample,
                edge_buckets,
                edge_node_mask,
            },
            boot_ms,
        ))
    }

    /// Checkpoints the cluster where it is, right before a branch step forks
    /// `prefix` at `requested_at_ns`, evicting the least recently used
    /// releasable leaf checkpoint once [`KEPT_FORKS`] is reached.
    fn keep_fork(
        &mut self,
        prefix: Vec<(u64, String)>,
        requested_at_ns: u64,
        cluster_ns: u64,
        observer: &InMemoryJudgeObserver,
        sampler: &Sampler,
    ) -> Result<()> {
        // Skip fork-checkpoint caching when any node has rebooted since the
        // warm root so cached forks never pin rebooted VM instances (#1348).
        if self.cluster.node_vm_gens() != self.root_vm_gens {
            return Ok(());
        }
        if self.forks.entries.len() >= KEPT_FORKS
            && !self
                .forks
                .entries
                .iter()
                .any(|f| f.releasing || self.cluster.can_release_checkpoint(f.checkpoint))
        {
            return Ok(());
        }
        let checkpoint = self.cluster.checkpoint()?;
        let fork = Fork {
            prefix,
            requested_at_ns,
            cluster_ns,
            checkpoint,
            observer: observer.clone(),
            sampler: sampler.clone(),
            releasing: false,
        };
        let cluster = &mut self.cluster;
        self.forks.insert_and_evict(fork, KEPT_FORKS, |old, force| {
            if !force && !cluster.can_release_checkpoint(old) {
                return None;
            }
            Some(cluster.release_checkpoint(old))
        })
    }
}

/// Entrypoint for `rewind cluster _explore-worker`: boots one warm sequential
/// cluster, takes an in-RAM root checkpoint at `root_until_ns`, and serves
/// lineage runs over stdin/stdout until `Shutdown` or EOF.
pub fn run_explore_worker_stdio() -> Result<()> {
    let mut stdin = BufReader::new(std::io::stdin().lock());
    let mut stdout = BufWriter::new(std::io::stdout().lock());

    let Some(ExploreReq::Init {
        nodes,
        network_json,
        stop_when,
        max_virtual_ns,
        stop_at_step,
        slice_ns,
        root_until_ns,
        warm_until_signal,
        edge_buckets,
        edge_node_mask,
        warm_root,
        save_warm_root,
    }) = read_frame::<_, ExploreReq>(&mut stdin)?
    else {
        return Ok(());
    };

    let warm: std::result::Result<(WarmCluster, u64), WarmRootLoadError> = (|| {
        let network: NetSwitchConfig = serde_json::from_str(&network_json)
            .context("decoding explore worker network config")
            .map_err(WarmRootLoadError::Runtime)?;
        let config = ClusterConfig {
            nodes,
            network,
            stop_when,
            max_virtual_ns,
            stop_at_step,
            slice_ns,
            // Always sequential inside a worker process, so workers never
            // oversubscribe cores.
            parallel: false,
        };
        if let Some((dir, expected_key)) = warm_root.as_ref() {
            load_warm_root(
                config,
                dir,
                Some(expected_key.as_str()),
                edge_buckets,
                edge_node_mask,
            )
        } else {
            let save_ref = save_warm_root
                .as_ref()
                .map(|(p, k)| (p.as_path(), k.as_str()));
            WarmCluster::boot(
                config,
                root_until_ns,
                warm_until_signal.as_deref(),
                edge_buckets,
                edge_node_mask,
                None,
                save_ref,
            )
            .map_err(WarmRootLoadError::Runtime)
        }
    })();
    let (mut warm, boot_ms) = match warm {
        Ok(w) => w,
        Err(WarmRootLoadError::Corrupt(e)) => {
            write_frame(&mut stdout, &ExploreResp::WarmRootError(format!("{e:#}")))?;
            return Ok(());
        }
        Err(WarmRootLoadError::Runtime(e)) => {
            write_frame(&mut stdout, &ExploreResp::Error(format!("{e:#}")))?;
            return Ok(());
        }
    };
    write_frame(
        &mut stdout,
        &ExploreResp::Ready {
            root_ns: warm.root_ns,
            root_step: warm.cluster.cluster_step(),
            boot_ms,
        },
    )?;

    while let Some(req) = read_frame::<_, ExploreReq>(&mut stdin)? {
        match req {
            ExploreReq::Run {
                steps,
                sample_ns,
                sancov_seen,
                wall_timeout_ms,
                budget_deadline_mono_ns,
                capture_trace_from_ns,
            } => {
                let res = warm
                    .run(
                        &steps,
                        sample_ns,
                        sancov_seen,
                        wall_timeout_ms,
                        budget_deadline_mono_ns,
                        capture_trace_from_ns,
                    )
                    .map_err(|e| format!("{e:#}"));
                if rewind_vmm::profile_stats::enabled() {
                    let meta = match &res {
                        Ok(r) => format!(
                            "wall={}ms vns={:.1}ms step={} rew={}us pg={}",
                            r.outcome.wall_ms,
                            r.outcome.cluster_ns as f64 / 1e6,
                            r.outcome.cluster_step,
                            r.outcome.rewind_us,
                            r.outcome.pages_rewritten
                        ),
                        Err(e) => format!("err={e}"),
                    };
                    eprintln!(
                        "{} {meta}",
                        rewind_vmm::profile_stats::STATS.format_summary(&format!(
                            "worker-pid={} BRANCH",
                            std::process::id()
                        )),
                    );
                    rewind_vmm::profile_stats::STATS.reset();
                }
                write_frame(&mut stdout, &ExploreResp::Run(Box::new(res)))?;
            }
            ExploreReq::Shutdown => break,
            ExploreReq::Init { .. } => {
                write_frame(
                    &mut stdout,
                    &ExploreResp::Error("explore worker already initialized".into()),
                )?;
            }
        }
    }
    Ok(())
}

struct WorkerHandle {
    child: Child,
    stdin: Option<BufWriter<ChildStdin>>,
    stdout: BufReader<ChildStdout>,
    ready: bool,
    boot_ms: u64,
    root_ns: u64,
}

enum WorkerInitError {
    /// Warm-root cache entry failed validation or restoration; safe to recover
    /// under the per-key exclusive lock.
    WarmRootCorrupt(anyhow::Error),
    /// Fatal spawn, IPC, or cold-boot failure; must never delete a cache entry.
    Fatal(anyhow::Error),
}

impl WorkerInitError {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::WarmRootCorrupt(e) | Self::Fatal(e) => e,
        }
    }
}

impl WorkerHandle {
    #[allow(
        clippy::too_many_arguments,
        reason = "worker spawn and warm-root cache parameters"
    )]
    fn spawn_and_init(
        exe: &PathBuf,
        base_config: &ClusterConfig,
        root_until_ns: u64,
        warm_until_signal: Option<String>,
        pin_cpu: Option<usize>,
        edge_buckets: EdgeBuckets,
        edge_node_mask: Vec<bool>,
        warm_root: Option<(PathBuf, String)>,
        save_warm_root: Option<(PathBuf, String)>,
    ) -> std::result::Result<Self, WorkerInitError> {
        if std::env::var_os(WORKER_ACTIVE_ENV).is_some() {
            return Err(WorkerInitError::Fatal(anyhow!(
                "refusing to recursively spawn explore worker process: binary ignored \
                 `cluster _explore-worker` (dispatch `rewind_core::explore::run_explore_worker_stdio()` \
                 or set `REWIND_EXPLORE_WORKER_BIN`)"
            )));
        }
        if let Some(cpu) = pin_cpu {
            rewind_vmm::affinity::pin_current_thread(cpu);
        }
        let mut child = Command::new(exe)
            .args(["cluster", "_explore-worker"])
            .env(WORKER_ACTIVE_ENV, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("spawning explore worker {}", exe.display()))
            .map_err(WorkerInitError::Fatal)?;
        let stdin = child
            .stdin
            .take()
            .context("capturing explore worker stdin")
            .map_err(WorkerInitError::Fatal)?;
        let stdout = child
            .stdout
            .take()
            .context("capturing explore worker stdout")
            .map_err(WorkerInitError::Fatal)?;
        // Wrap `child` in `WorkerHandle` immediately so any init failure
        // (serialization error, broken pipe, ExploreResp::Error, or EOF)
        // tears down and reaps the child in `Drop` instead of leaving zombies
        // (#1426).
        let mut handle = Self {
            child,
            stdin: Some(BufWriter::new(stdin)),
            stdout: BufReader::new(stdout),
            ready: false,
            boot_ms: 0,
            root_ns: 0,
        };
        let network_json = serde_json::to_string(&base_config.network)
            .context("encoding explore network config")
            .map_err(WorkerInitError::Fatal)?;
        write_frame(
            handle.stdin.as_mut().expect("worker stdin open"),
            &ExploreReq::Init {
                nodes: base_config.nodes.clone(),
                network_json,
                stop_when: base_config.stop_when,
                max_virtual_ns: base_config.max_virtual_ns,
                stop_at_step: base_config.stop_at_step,
                slice_ns: base_config.slice_ns,
                root_until_ns,
                warm_until_signal,
                edge_buckets,
                edge_node_mask,
                warm_root,
                save_warm_root,
            },
        )
        .map_err(WorkerInitError::Fatal)?;
        match read_frame::<_, ExploreResp>(&mut handle.stdout).map_err(WorkerInitError::Fatal)? {
            Some(ExploreResp::Ready {
                boot_ms, root_ns, ..
            }) => {
                handle.ready = true;
                handle.boot_ms = boot_ms;
                handle.root_ns = root_ns;
                Ok(handle)
            }
            Some(ExploreResp::WarmRootError(e)) => Err(WorkerInitError::WarmRootCorrupt(anyhow!(
                "explore worker warm-root restore failed: {e}"
            ))),
            Some(ExploreResp::Error(e)) => Err(WorkerInitError::Fatal(anyhow!(
                "explore worker init failed: {e}"
            ))),
            Some(_) => Err(WorkerInitError::Fatal(anyhow!(
                "unexpected response from explore worker during init"
            ))),
            None => Err(WorkerInitError::Fatal(anyhow!(
                "explore worker exited unexpectedly during init"
            ))),
        }
    }

    /// Runs a lineage: the outer error is the worker's (it is gone, or
    /// spoke nonsense), the inner one the run's (Rewind failed to make it,
    /// and the worker goes on to the next).
    fn run(
        &mut self,
        steps: &[(u64, BranchConfig)],
        sample_ns: Option<u64>,
        sancov_seen: bool,
        wall_timeout_ms: Option<u64>,
    ) -> Result<std::result::Result<RunResult, String>> {
        self.run_with_budget(steps, sample_ns, sancov_seen, wall_timeout_ms, None, None)
    }

    fn run_with_trace(
        &mut self,
        steps: &[(u64, BranchConfig)],
        sample_ns: Option<u64>,
        sancov_seen: bool,
        wall_timeout_ms: Option<u64>,
        capture_trace_from_ns: Option<u64>,
    ) -> Result<std::result::Result<RunResult, String>> {
        self.run_with_budget(
            steps,
            sample_ns,
            sancov_seen,
            wall_timeout_ms,
            None,
            capture_trace_from_ns,
        )
    }

    fn run_with_budget(
        &mut self,
        steps: &[(u64, BranchConfig)],
        sample_ns: Option<u64>,
        sancov_seen: bool,
        wall_timeout_ms: Option<u64>,
        budget_deadline_mono_ns: Option<u64>,
        capture_trace_from_ns: Option<u64>,
    ) -> Result<std::result::Result<RunResult, String>> {
        let steps = steps
            .iter()
            .map(|(at, b)| Ok((*at, serde_json::to_string(b)?)))
            .collect::<Result<Vec<_>>>()
            .context("encoding explore branch config")?;
        write_frame(
            self.stdin
                .as_mut()
                .context("explore worker stdin closed")?,
            &ExploreReq::Run {
                steps,
                sample_ns,
                sancov_seen,
                wall_timeout_ms,
                budget_deadline_mono_ns,
                capture_trace_from_ns,
            },
        )?;
        match read_frame::<_, ExploreResp>(&mut self.stdout)? {
            Some(ExploreResp::Run(res)) => Ok(*res),
            Some(ExploreResp::Error(e)) => bail!("explore worker error: {e}"),
            Some(_) => bail!("unexpected response from explore worker"),
            None => bail!("explore worker exited unexpectedly"),
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        if self.ready {
            if let Some(mut stdin) = self.stdin.take() {
                if write_frame(&mut stdin, &ExploreReq::Shutdown).is_err() {
                    let _ = self.child.kill();
                }
            } else {
                let _ = self.child.kill();
            }
        } else {
            let _ = self.stdin.take();
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

/// How a search picks its next run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExploreMode {
    /// Every run a branch of the root with a fresh seed and schedule.
    Flat,
    /// Every run after the first wave a fork of a corpus entry.
    Guided,
}

impl ExploreMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ExploreMode::Flat => "flat",
            ExploreMode::Guided => "guided",
        }
    }
}

impl std::str::FromStr for ExploreMode {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "flat" => Ok(ExploreMode::Flat),
            "guided" => Ok(ExploreMode::Guided),
            other => bail!("unknown explore mode {other:?} (expected `guided` or `flat`)"),
        }
    }
}

/// Settings of one search.
#[derive(Clone, Debug)]
pub struct SearchConfig {
    pub mode: ExploreMode,
    /// The most runs to make.
    pub max_branches: usize,
    /// Stop dispatching runs after this much wall time.
    pub time_budget: Option<Duration>,
    pub base_seed: u64,
    /// The branch every step's settings start from; its `buggify_enabled`
    /// and `nemesis` say whether a step may turn either on.
    pub template: BranchConfig,
    /// How often, in cluster virtual time, a run's coverage is sampled to
    /// learn when it found what it found (guided mode).
    pub sample_ns: Option<u64>,
    pub stop_on_failure: bool,
    /// Stop dispatching once this many distinct canonical failure signatures
    /// have been observed (when `Some(n)` with `n > 0`).
    pub max_failure_groups: Option<usize>,
    /// Abort early when a single canonical failure signature dominates the
    /// initial runs (likely a harness or setup bug rather than a rare bug).
    pub abort_on_systematic_failure: bool,
    /// Per-run wall-clock limit.
    pub wall_timeout: Option<Duration>,
}

/// Minimum completed branches before the systematic-failure circuit breaker
/// can abort a search.
const SYSTEMATIC_FAILURE_MIN_BRANCHES: usize = 10;
/// Minimum percentage of completed branches failing with the same canonical
/// failure signature to trigger systematic-failure abort.
const SYSTEMATIC_FAILURE_PERCENT: usize = 80;

/// One point of a search's coverage over time.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GrowthPoint {
    pub at_ms: u64,
    pub branches: usize,
    pub features: usize,
    pub points: usize,
    pub corpus: usize,
}

/// A corpus entry as the report shows it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CorpusEntry {
    pub id: usize,
    pub parent: Option<usize>,
    pub lineage: Vec<LineageStep>,
    /// The run it was, by its place among the search's runs.
    pub branch: usize,
    pub found_ms: u64,
    pub new_features: usize,
    /// Probes it was the first run to reach, by name (or `#hash`, for a
    /// probe whose name no run's region held).
    pub new_probes: Vec<String>,
    /// Edges it was the first run to take, as (node, module key, index in
    /// the module's counter section, which is its index in the pc-table).
    pub new_edges: Vec<(u16, u64, u32)>,
    /// Guest syscall targets it was the first run to reach, as `(node, label)`.
    #[serde(default)]
    pub new_syscalls: Vec<(u16, String)>,
    pub picks: u32,
}

/// What a search found.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchResult {
    pub outcomes: Vec<BranchOutcome>,
    pub corpus: Vec<CorpusEntry>,
    pub growth: Vec<GrowthPoint>,
    pub features: usize,
    pub points: usize,
    /// Every probe name a run reported.
    pub probes: Vec<String>,
    /// Peak value reached for each continuous progress probe (`probe_max`).
    #[serde(default)]
    pub max_probes: BTreeMap<String, u64>,
    /// Distinct concurrent cross-node probe pairs observed across the search.
    #[serde(default)]
    pub cross_node_pairs: usize,
    /// Distinct black-box `NetSwitch` exchange/topology signatures observed.
    #[serde(default)]
    pub switch_features: usize,
    /// Distinct node-scoped guest syscall targets observed across the search.
    #[serde(default)]
    pub syscall_features: usize,
    /// Maximum dropped guest syscall coverage insertions observed in any run.
    #[serde(default)]
    pub syscalls_dropped: u64,
    /// The guests' sanitizer stats, from the run with the most modules.
    pub sancov: RegionStats,
    /// Non-empty when the search stopped early due to the systematic-failure
    /// circuit breaker (for example, a broken harness failing on every branch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aborted_reason: Option<String>,
}

struct Entry {
    report: CorpusEntry,
    /// The virtual time its run ended at.
    end_ns: u64,
    /// Earliest virtual time this entry reached each `(node, point)`, so
    /// children can tell inherited per-node points from organically discovered
    /// ones.
    points: HashMap<(u16, Point), u64>,
    /// BUGGIFY sites drawn in this entry with their active state and first-seen
    /// timestamp, so children only force or preserve sites already present in
    /// the parent's coverage region table at `fork_at`.
    drawn_buggify: Vec<DrawnSite>,
    /// The host time its run took, about what a child of it costs: a child
    /// replays the entry's run to its fork and runs on from there.
    wall_ms: u64,
}

/// Key in the capped secondary frontier pool (cross-node concurrent probe pairs
/// and black-box `NetSwitch` exchange/topology signatures).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
enum SecondaryKey {
    /// Two probes active on different nodes within [`CONCURRENT_PAIR_WINDOW_NS`],
    /// node-scoped and canonicalized with `(lo_node, lo_hash) <= (hi_node, hi_hash)`.
    CrossNodePair {
        lo_node: u16,
        lo_hash: u64,
        hi_node: u16,
        hi_hash: u64,
    },
    /// Black-box `NetSwitch` exchange or 2-gram transition under active fault
    /// topology.
    SwitchSig(u64),
}

/// Earliest corpus stepping stone for one [`SecondaryKey`].
struct SecondaryPoint {
    entry: usize,
    at_ns: u64,
    node: u16,
    picks: u32,
}

/// Maximum entries retained in the secondary frontier pool on instrumented
/// clusters (rare cross-node concurrent probe pairs) and uninstrumented
/// clusters (black-box `NetSwitch` exchange/topology signatures).
const MAX_SECONDARY_FRONTIER_INSTRUMENTED: usize = 64;
const MAX_SECONDARY_FRONTIER_BLACKBOX: usize = 256;

/// Which frontier signal a fork job targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Feature(Feature),
    Max { node: u16, hash: u64, value: u64 },
    Secondary(SecondaryKey),
}

/// One Pareto-optimal `(value, at_ns)` stepping stone for a `probe_max` site.
struct MaxPoint {
    value: u64,
    entry: usize,
    at_ns: u64,
    node: u16,
    picks: u32,
}

/// Pareto skyline of `(value, at_ns)` for one continuous progress probe
/// (`probe_max`), sorted by strictly increasing `value` and strictly
/// increasing `at_ns`. Earlier points have lower values but more remaining
/// virtual runway, so if the global peak hits a late-run dead end the search
/// falls back to earlier stepping stones automatically.
struct MaxFrontier {
    skyline: Vec<MaxPoint>,
    /// Number of runs that strictly raised `best_value()`.
    improvements: u64,
    /// Number of fresh root runs that strictly raised `best_value()`: a
    /// trivial always-increasing counter improves on most roots, whereas a
    /// genuine progress gradient improves on forks.
    root_improvements: u64,
    /// Number of runs that reached `best_value()`.
    runs_at_best: u64,
}

const MAX_SKYLINE_LEN: usize = 24;

impl MaxFrontier {
    fn best_value(&self) -> u64 {
        self.skyline.last().map_or(0, |p| p.value)
    }

    fn best_picks(&self) -> u32 {
        self.skyline.last().map_or(0, |p| p.picks)
    }

    /// Returns whether `(value, at_ns)` improves the Pareto skyline without
    /// mutating it: `(admits, strict_new_peak)`.
    fn classifies(&self, value: u64, at_ns: u64) -> (bool, bool) {
        let best = self.best_value();
        if value > best {
            return (true, true);
        }
        // Dominated if any existing point has `p.value >= value` and reached
        // it at least as early (within 5% tolerance to ignore jitter).
        let dominated = self
            .skyline
            .iter()
            .any(|p| p.value >= value && p.at_ns <= at_ns.saturating_add(at_ns / 20));
        if dominated {
            return (false, false);
        }
        // Only admit non-peak skyline points when the peak itself is still
        // rare, so noisy or saturated metrics don't bloat the corpus.
        (self.runs_at_best <= 16, false)
    }

    /// Whether jumping from `old_best` to `new_val` is a major milestone
    /// (every step below 16, or at least +25% above 16) that warrants
    /// preempting active bursts and resetting the plateau counter.
    fn is_milestone(old_best: u64, new_val: u64) -> bool {
        new_val > old_best && (old_best < 16 || new_val >= old_best.saturating_add(old_best / 4))
    }

    /// Inserts `(value, entry, at_ns, node)` into the skyline and prunes any
    /// points it dominates (`p.value <= value && p.at_ns >= at_ns`).
    fn insert(&mut self, value: u64, entry: usize, at_ns: u64, node: u16, is_root: bool) {
        let old_best = self.best_value();
        let strict = value > old_best;
        let milestone = Self::is_milestone(old_best, value);
        // Micro-increments past 16 inherit half the previous peak's picks so
        // +1 ticks (40 -> 41 -> 42) cannot loop the Max pool forever.
        let init_picks = if strict && !milestone {
            self.best_picks() / 2
        } else {
            0
        };
        self.skyline
            .retain(|p| !(p.value <= value && p.at_ns >= at_ns));
        self.skyline.push(MaxPoint {
            value,
            entry,
            at_ns,
            node,
            picks: init_picks,
        });
        self.skyline.sort_unstable_by_key(|p| (p.value, p.at_ns));
        if self.skyline.len() > MAX_SKYLINE_LEN {
            // Drop the interior point with the smallest relative value gap to
            // its upper neighbor, always preserving the peak (`last()`).
            if let Some(drop_idx) = (0..self.skyline.len() - 1).min_by_key(|&i| {
                self.skyline[i + 1]
                    .value
                    .saturating_sub(self.skyline[i].value)
            }) {
                self.skyline.remove(drop_idx);
            }
        }
        if strict {
            self.improvements += 1;
            if is_root {
                self.root_improvements += 1;
            }
            self.runs_at_best = 1;
        }
    }

    fn is_trivial_counter(&self, root_runs: u64) -> bool {
        self.root_improvements >= 6 && self.root_improvements * 2 > root_runs
    }

    fn note_pick(&mut self, value: u64) {
        if let Some(p) = self.skyline.iter_mut().find(|p| p.value == value) {
            p.picks += 1;
        } else if let Some(p) = self.skyline.last_mut() {
            p.picks += 1;
        }
    }
}

/// Mutation operators applied when forking a corpus entry at a frontier point.
/// Only operators permitted by the cluster's `NemesisConfig` and BUGGIFY
/// template are active; MOpt-style adaptive weights shift picks toward the
/// operators discovering new coverage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum MutOp {
    Reseed,
    Isolate,
    Heal,
    Pause,
    Clog,
    Crash,
    ClockStep,
    ClockDrift,
    FlipBuggify,
}

/// A run to make: its lineage and the entry it forks.
struct Job {
    lineage: Vec<LineageStep>,
    parent: Option<usize>,
    /// The frontier target picked to fork at, which the run's news is credited to.
    target: Option<Target>,
    /// The mutation operator that produced this fork.
    op: Option<MutOp>,
}

/// Default fork burst length at one `(parent, at_ns)` fork moment before
/// picking a new frontier point; adaptive energy scales around this for fresh
/// or deep entries. Runs 2..N hit that worker's in-RAM checkpoint at `at_ns`
/// instead of replaying from the root, unless a brand-new point appears and
/// preempts the burst.
const FORK_BURST: usize = 6;

/// Worker-local state for an in-progress fork burst at one `(parent, at_ns)`.
struct Burst {
    parent: usize,
    at_ns: u64,
    focus_node: u16,
    target: Target,
    remaining: usize,
    epoch: u64,
}

/// The state every worker thread shares: the virgin map, the corpus, and
/// what to run next.
struct Search<'a> {
    cfg: &'a SearchConfig,
    root_ns: u64,
    node_count: usize,
    rng: u64,
    salt: u64,
    started: Instant,
    dispatched: usize,
    completed_runs: u64,
    root_runs: u64,
    /// Runs of the first wave, which branch the root.
    first_wave: usize,
    virgin: Virgin,
    corpus: Vec<Entry>,
    /// For each feature, the corpus entry whose run reached it earliest,
    /// and when: where a child forks to try again from it.
    earliest: BTreeMap<Feature, (usize, u64)>,
    /// For each `(node, probe_max hash)`, the corpus skyline holding the
    /// highest values observed on that node so far.
    max_frontier: BTreeMap<(u16, u64), MaxFrontier>,
    /// Capped secondary frontier of concurrent cross-node probe pairs and
    /// black-box `NetSwitch` signatures (`<= MAX_SECONDARY_FRONTIER`).
    secondary_frontier: BTreeMap<SecondaryKey, SecondaryPoint>,
    /// Total runs that observed each secondary key (tracks uniqueness & rarity).
    secondary_runs: HashMap<SecondaryKey, u64>,
    /// Organic discovery counts per `(node, point)` (excluding runs whose
    /// parent already reached that `(node, point)` before the fork) and
    /// inherited run counts, giving an empirical discovery probability
    /// `organic / eligible` that focuses the search on genuinely rare per-node
    /// frontier states without penalising a rare milestone for being forked
    /// repeatedly.
    organic_point_runs: HashMap<(u16, Point), u64>,
    inherited_point_runs: HashMap<(u16, Point), u64>,
    feature_runs: HashMap<Feature, u64>,
    /// Incremented whenever any run reaches a `(node, point)` no run had seen
    /// before, so workers preempt older bursts and jump to the new frontier.
    novel_point_epoch: u64,
    /// Runs completed since the last brand-new per-node point was found:
    /// low while climbing a productive frontier (stay focused on forks),
    /// higher during a plateau (mix in more fresh roots to reach new basins).
    runs_since_new_point: u64,
    /// How often each feature was picked to fork at, and how many children
    /// forked from it reached a probe, edge, or syscall no run had reached before.
    feature_picks: HashMap<Feature, u32>,
    feature_wins: HashMap<Feature, f64>,
    max_wins: HashMap<(u16, u64), f64>,
    secondary_wins: HashMap<SecondaryKey, f64>,
    /// MOpt-style adaptive mutation operator stats (attempts and wins with
    /// periodic sliding-window decay).
    op_attempts: HashMap<MutOp, f64>,
    op_wins: HashMap<MutOp, f64>,
    /// Per-worker LRU of `(parent, at_ns)` checkpoints hot in each worker's
    /// RAM (`KEPT_FORKS` capacity), used to discount replay cost on cache hits.
    worker_cache: Vec<Vec<(usize, u64)>>,
    names: BTreeMap<u64, String>,
    syscall_arches: BTreeMap<u16, u32>,
    syscalls_dropped: u64,
    outcomes: Vec<BranchOutcome>,
    growth: Vec<GrowthPoint>,
    sancov: RegionStats,
    failed: bool,
    stop_dispatch: bool,
    failure_sig_counts: HashMap<String, usize>,
    aborted_reason: Option<String>,
}

impl<'a> Search<'a> {
    fn new(
        cfg: &'a SearchConfig,
        root_ns: u64,
        first_wave: usize,
        node_count: usize,
    ) -> Search<'a> {
        Search {
            cfg,
            root_ns,
            node_count,
            rng: cfg.base_seed ^ 0x5257_4755_4944_4544,
            salt: 0,
            started: Instant::now(),
            dispatched: 0,
            completed_runs: 0,
            root_runs: 0,
            first_wave,
            virgin: Virgin::default(),
            corpus: Vec::new(),
            earliest: BTreeMap::new(),
            max_frontier: BTreeMap::new(),
            secondary_frontier: BTreeMap::new(),
            secondary_runs: HashMap::new(),
            organic_point_runs: HashMap::new(),
            inherited_point_runs: HashMap::new(),
            feature_runs: HashMap::new(),
            novel_point_epoch: 0,
            runs_since_new_point: 0,
            feature_picks: HashMap::new(),
            feature_wins: HashMap::new(),
            max_wins: HashMap::new(),
            secondary_wins: HashMap::new(),
            op_attempts: HashMap::new(),
            op_wins: HashMap::new(),
            worker_cache: (0..first_wave.max(1)).map(|_| Vec::new()).collect(),
            names: BTreeMap::new(),
            syscall_arches: BTreeMap::new(),
            syscalls_dropped: 0,
            outcomes: Vec::new(),
            growth: Vec::new(),
            sancov: RegionStats::default(),
            failed: false,
            stop_dispatch: false,
            failure_sig_counts: HashMap::new(),
            aborted_reason: None,
        }
    }

    /// Furthest virtual timestamp (`>= self.root_ns`, `<= at_ns`) already
    /// cached on worker `wid` along `entry`'s lineage prefix. Returns
    /// `self.root_ns` on a cache miss, `at_ns` on an exact hit, and an
    /// intermediate timestamp when a shallower ancestor or earlier point on the
    /// same parent is warm.
    fn worker_cached_ns(&self, wid: usize, entry: usize, at_ns: u64) -> u64 {
        let Some(cache) = self.worker_cache.get(wid) else {
            return self.root_ns;
        };
        let mut best = self.root_ns;
        let target_lineage = &self.corpus[entry].report.lineage;
        let mut cur = Some(entry);
        let mut max_ns = at_ns;
        while let Some(id) = cur {
            let cur_lineage = &self.corpus[id].report.lineage;
            let is_prefix = cur_lineage.len() <= target_lineage.len()
                && target_lineage[..cur_lineage.len()] == cur_lineage[..];
            if is_prefix {
                for &(cached_entry, cached_at) in cache {
                    if cached_entry == id && cached_at <= max_ns && cached_at > best {
                        best = cached_at;
                    }
                }
                if cur_lineage.len() > 1 {
                    max_ns = max_ns.min(cur_lineage.last().map_or(max_ns, |s| s.from_ns));
                }
            }
            cur = self.corpus[id].report.parent;
        }
        best.min(at_ns)
    }

    fn push_worker_cache_entry(&mut self, wid: usize, entry: usize, at_ns: u64) {
        if self.worker_cache.len() <= wid {
            self.worker_cache.resize_with(wid + 1, Vec::new);
        }
        let cache = &mut self.worker_cache[wid];
        if let Some(pos) = cache.iter().position(|&k| k == (entry, at_ns)) {
            cache.remove(pos);
        }
        cache.push((entry, at_ns));
        if cache.len() > KEPT_FORKS {
            cache.remove(0);
        }
    }

    fn note_worker_cache(&mut self, wid: usize, parent: usize, at_ns: u64) {
        // Mirror `WarmCluster::run`, which caches intermediate step boundaries
        // along `parent`'s lineage prefix before caching `(parent, at_ns)`.
        let mut chain = Vec::new();
        let target_lineage = &self.corpus[parent].report.lineage;
        let mut cur = parent;
        while let Some(anc) = self.corpus[cur].report.parent {
            let cur_lineage = &self.corpus[cur].report.lineage;
            let anc_lineage = &self.corpus[anc].report.lineage;
            if anc_lineage.len() < cur_lineage.len()
                && cur_lineage.len() <= target_lineage.len()
                && target_lineage[..anc_lineage.len()] == anc_lineage[..]
            {
                let step_ns = cur_lineage.last().map_or(self.root_ns, |s| s.from_ns);
                chain.push((anc, step_ns));
            }
            cur = anc;
        }
        for (anc, step_ns) in chain.into_iter().rev() {
            self.push_worker_cache_entry(wid, anc, step_ns);
        }
        self.push_worker_cache_entry(wid, parent, at_ns);
    }

    /// Adaptive fork burst size for `(target, parent)`: fresh or deeper
    /// frontier entries earn more in-RAM forks before switching, while heavily
    /// explored entries shrink so stale frontiers clear quickly.
    fn burst_energy(&self, target: Target, parent: usize, base_burst: usize) -> usize {
        if base_burst <= 1 {
            return base_burst;
        }
        let depth = self.corpus[parent].report.lineage.len().saturating_sub(1);
        let picks = match target {
            Target::Feature(f) => self.feature_picks.get(&f).copied().unwrap_or(0),
            Target::Max { node, hash, value } => self
                .max_frontier
                .get(&(node, hash))
                .and_then(|mf| mf.skyline.iter().find(|p| p.value == value))
                .map_or(0, |p| p.picks),
            Target::Secondary(key) => self
                .secondary_frontier
                .get(&key)
                .map_or(0, |p| p.picks),
        };
        let mut energy = base_burst;
        if picks <= 2 {
            energy += 2;
        } else if picks > 12 {
            energy = energy.saturating_sub(2).max(3);
        }
        if depth >= 2 {
            energy += 2;
        }
        energy.clamp(3, 10)
    }

    fn next_u64(&mut self) -> u64 {
        self.rng = self.rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `lo..=hi`.
    fn uniform(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            return lo;
        }
        lo + self.next_u64() % (hi - lo + 1)
    }

    fn chance(&mut self, one_in: u64) -> bool {
        self.next_u64().is_multiple_of(one_in)
    }

    /// A step at `from_ns` with the next seed and schedule, as the flat
    /// sweep numbers them.
    fn fresh_step(&mut self, from_ns: u64) -> LineageStep {
        self.salt += 1;
        LineageStep {
            from_ns,
            seed: self.cfg.base_seed.wrapping_add(self.salt),
            schedule: self.salt,
            buggify: self.cfg.template.buggify_enabled,
            nemesis: self.cfg.template.nemesis.is_some(),
            force_buggify: Vec::new(),
            faults: Vec::new(),
            delayed_faults: Vec::new(),
        }
    }

    fn out_of_budget(&self) -> bool {
        self.dispatched >= self.cfg.max_branches
            || self.stop_dispatch
            || (self.failed && self.cfg.stop_on_failure)
            || self
                .cfg
                .time_budget
                .is_some_and(|b| self.started.elapsed() >= b)
    }

    #[cfg(test)]
    fn next_job(&mut self) -> Option<Job> {
        let mut none = None;
        self.next_job_in_burst(0, &mut none, 1)
    }

    /// Returns the next run for worker `wid`, continuing its active fork burst
    /// (so runs 2..N reuse its cached checkpoint at `at_ns`) unless the burst
    /// finished or a brand-new point preempted it.
    fn next_job_in_burst(
        &mut self,
        wid: usize,
        burst: &mut Option<Burst>,
        burst_len: usize,
    ) -> Option<Job> {
        if self.out_of_budget() {
            return None;
        }
        if let Some(b) = burst.as_mut() {
            if b.remaining > 0 && b.epoch == self.novel_point_epoch {
                b.remaining -= 1;
                self.dispatched += 1;
                match b.target {
                    Target::Feature(f) => {
                        *self.feature_picks.entry(f).or_insert(0) += 1;
                    }
                    Target::Max { node, hash, value } => {
                        if let Some(mf) = self.max_frontier.get_mut(&(node, hash)) {
                            mf.note_pick(value);
                        }
                    }
                    Target::Secondary(key) => {
                        if let Some(pt) = self.secondary_frontier.get_mut(&key) {
                            pt.picks += 1;
                        }
                    }
                }
                let (parent, at_ns, focus_node, target) =
                    (b.parent, b.at_ns, b.focus_node, b.target);
                self.corpus[parent].report.picks += 1;
                self.note_worker_cache(wid, parent, at_ns);
                let mut job = self.fork_from(parent, at_ns, focus_node);
                job.target = Some(target);
                return Some(job);
            }
            *burst = None;
        }
        self.dispatched += 1;
        // Adaptive exploration-exploitation: while climbing a productive
        // frontier, spend ~98% of runs forking it; during a coverage plateau,
        // mix in fresh root runs (~25% of runs) to reach new rare basins, then
        // immediately snap back to pure climbing when a new point appears.
        let want_fresh_root = if !self.corpus.is_empty() && burst_len > 1 {
            if self.runs_since_new_point >= 24 {
                !self.chance(3)
            } else if self.runs_since_new_point >= 12 {
                self.chance(2)
            } else {
                self.chance(8)
            }
        } else {
            false
        };
        let fresh_root = self.cfg.mode == ExploreMode::Flat
            || self.dispatched <= self.first_wave
            || self.corpus.is_empty()
            || (self.earliest.is_empty()
                && self.max_frontier.is_empty()
                && self.secondary_frontier.is_empty())
            || want_fresh_root;
        if fresh_root {
            let step = self.fresh_step(self.root_ns);
            return Some(Job {
                lineage: vec![step],
                parent: None,
                target: None,
                op: None,
            });
        }
        let (target, parent, at, focus_node) = self.pick_target(wid);
        let energy = self.burst_energy(target, parent, burst_len);
        if energy > 1 {
            *burst = Some(Burst {
                parent,
                at_ns: at,
                focus_node,
                target,
                remaining: energy - 1,
                epoch: self.novel_point_epoch,
            });
        }
        self.note_worker_cache(wid, parent, at);
        let mut job = self.fork_from(parent, at, focus_node);
        job.target = Some(target);
        Some(job)
    }

    /// Picks a frontier target to fork at for worker `wid`: either a
    /// continuous max-probe frontier (`Target::Max`) or a discrete probe/edge
    /// feature (`Target::Feature`), returning `(target, entry, at_ns,
    /// focus_node)`.
    ///
    /// Entries whose checkpoint at `(entry, t)` is already hot in worker
    /// `wid`'s RAM cache have their cost discounted to the tail fraction
    /// `(end_ns - t) / (end_ns - root_ns)`, naturally raising checkpoint cache
    /// reuse across bursts.
    fn pick_target(&mut self, wid: usize) -> (Target, usize, u64, u16) {
        let root_ns = self.root_ns;
        let full_ms = |e: &Entry| -> f64 {
            let w = e.wall_ms.max(1) as f64;
            if e.report.parent.is_none() {
                return w;
            }
            let from = e.report.lineage.last().map_or(0, |s| s.from_ns);
            let span = e.end_ns.saturating_sub(root_ns).max(1) as f64;
            let rem = e.end_ns.saturating_sub(from).max(1) as f64;
            // Scale a checkpoint-cached tail's wall time up to a full run's
            // equivalent so late-forked entries don't get a 10x bias for
            // having almost no runway left.
            w * (span / rem).min(10.0)
        };
        let mean_ms =
            self.corpus.iter().map(full_ms).sum::<f64>() / self.corpus.len().max(1) as f64;
        let completed = self.completed_runs.max(1);
        let root_runs = self.root_runs.max(1);
        let has_features = !self.earliest.is_empty();
        let has_max = !self.max_frontier.is_empty();
        let has_secondary = !self.secondary_frontier.is_empty();
        let has_fresh_max = self.max_frontier.values().any(|mf| {
            !mf.is_trivial_counter(root_runs)
                && mf.best_picks() < 8
                && mf.runs_at_best * 4 <= completed.max(4)
        });
        let has_explicit_probe = self
            .earliest
            .keys()
            .any(|f| matches!(f.point, Point::Probe(_)));
        let has_edge = self
            .earliest
            .keys()
            .any(|f| matches!(f.point, Point::Edge { .. }));
        let has_rare_feature = self.earliest.keys().any(|f| {
            if has_explicit_probe && !matches!(f.point, Point::Probe(_)) {
                return false;
            }
            if !has_explicit_probe && has_edge && !matches!(f.point, Point::Edge { .. }) {
                return false;
            }
            let key = (f.node, f.point);
            let inherited = self
                .inherited_point_runs
                .get(&key)
                .copied()
                .unwrap_or(0);
            let organic = self.organic_point_runs.get(&key).copied().unwrap_or(1);
            let eligible = completed.saturating_sub(inherited).max(organic);
            organic * 4 <= eligible.max(4)
        });
        let has_fresh_secondary = self.secondary_frontier.iter().any(|(k, p)| {
            p.picks < 6 && self.secondary_runs.get(k).copied().unwrap_or(1) * 4 <= completed.max(4)
        });
        let pick_max = match (has_features, has_max) {
            (false, true) => true,
            (true, true) => match (has_fresh_max, has_rare_feature) {
                (true, false) => !self.chance(4),
                (true, true) => self.chance(8),
                (false, true) => self.chance(16),
                (false, false) => self.chance(4),
            },
            _ => false,
        };
        let pick_secondary = if pick_max {
            false
        } else {
            match (has_features, has_secondary) {
                (false, true) => true,
                (true, true) => match (has_rare_feature || has_fresh_max, has_fresh_secondary) {
                    (false, true) => self.chance(4),
                    (false, false) => self.chance(8),
                    (true, true) => self.chance(16),
                    (true, false) => self.chance(32),
                },
                _ => false,
            }
        };
        if pick_secondary {
            let weights: Vec<(SecondaryKey, f64)> = self
                .secondary_frontier
                .iter()
                .map(|(&key, pt)| {
                    let seen = self.secondary_runs.get(&key).copied().unwrap_or(1).max(1) as f64;
                    let rarity = (completed as f64 + 1.0) / (seen + 0.5);
                    let kind_boost = match key {
                        SecondaryKey::CrossNodePair { .. } => 2.0,
                        SecondaryKey::SwitchSig(_) => 1.0,
                    };
                    let wins = self.secondary_wins.get(&key).copied().unwrap_or(0.0);
                    let entry = &self.corpus[pt.entry];
                    let base = full_ms(entry);
                    let span = entry.end_ns.saturating_sub(root_ns).max(1) as f64;
                    let cached_ns = self.worker_cached_ns(wid, pt.entry, pt.at_ns);
                    let expected = if cached_ns > root_ns {
                        let replay = pt.at_ns.saturating_sub(cached_ns);
                        let tail = entry.end_ns.saturating_sub(pt.at_ns);
                        base * (replay.saturating_add(tail) as f64 / span).clamp(0.15, 1.0)
                    } else {
                        base
                    };
                    let cost = (expected / mean_ms).clamp(0.1, 10.0);
                    let runway =
                        (entry.end_ns.saturating_sub(pt.at_ns) as f64 / span).clamp(0.05, 1.0);
                    let picks = f64::from(pt.picks);
                    let decay = (1.0 + picks) * (1.0 + picks);
                    (key, kind_boost * rarity * runway * (1.0 + wins) / decay / cost)
                })
                .collect();
            let total: f64 = weights.iter().map(|(_, w)| w).sum();
            let mut at_w = (self.next_u64() as f64 / u64::MAX as f64) * total;
            let mut chosen_key = weights[weights.len() - 1].0;
            for (k, w) in &weights {
                if at_w < *w {
                    chosen_key = *k;
                    break;
                }
                at_w -= w;
            }
            let (entry, t, focus_node) = {
                let pt = self
                    .secondary_frontier
                    .get_mut(&chosen_key)
                    .expect("chosen secondary");
                pt.picks += 1;
                (pt.entry, pt.at_ns, pt.node)
            };
            self.corpus[entry].report.picks += 1;
            let end = self.corpus[entry].end_ns.max(t);
            let at = if self.chance(4) {
                self.uniform(t, t + (end - t) / 2)
            } else {
                t
            };
            return (Target::Secondary(chosen_key), entry, at, focus_node);
        }
        if pick_max {
            // Stage 1: pick which `(node, max_probe)` to climb (one weight per
            // node-scoped max-probe so a probe with a larger skyline never
            // outvotes one with fewer entries, and productive probes outpace
            // random noise).
            let probe_weights: Vec<((u16, u64), f64)> = self
                .max_frontier
                .iter()
                .map(|(&key, mf)| {
                    let noise_factor = if mf.is_trivial_counter(root_runs) {
                        0.05
                    } else {
                        1.0
                    };
                    let rarity = (completed as f64 + 1.0) / (mf.runs_at_best as f64 + 0.5);
                    let wins = self.max_wins.get(&key).copied().unwrap_or(0.0);
                    let min_picks = mf
                        .skyline
                        .iter()
                        .map(|p| p.picks)
                        .min()
                        .unwrap_or(0) as f64;
                    let decay = (1.0 + min_picks) * (1.0 + min_picks);
                    (
                        key,
                        rarity * noise_factor * (1.0 + wins) * (1.0 + wins) / decay,
                    )
                })
                .collect();
            let total: f64 = probe_weights.iter().map(|(_, w)| w).sum();
            let mut at = (self.next_u64() as f64 / u64::MAX as f64) * total;
            let mut chosen_key = probe_weights[probe_weights.len() - 1].0;
            for (k, w) in &probe_weights {
                if at < *w {
                    chosen_key = *k;
                    break;
                }
                at -= w;
            }
            // Stage 2: pick a Pareto skyline point for `chosen_key`, favoring
            // high values with ample runway and low picks.
            let mf = &self.max_frontier[&chosen_key];
            let best = mf.best_value().max(1) as f64;
            let pt_weights: Vec<(usize, f64)> = mf
                .skyline
                .iter()
                .enumerate()
                .map(|(idx, pt)| {
                    let progress = ((pt.value as f64 + 1.0) / (best + 1.0)).powi(2);
                    let entry = &self.corpus[pt.entry];
                    let base = full_ms(entry);
                    let span = entry.end_ns.saturating_sub(root_ns).max(1) as f64;
                    let cached_ns = self.worker_cached_ns(wid, pt.entry, pt.at_ns);
                    let expected = if cached_ns > root_ns {
                        let replay = pt.at_ns.saturating_sub(cached_ns);
                        let tail = entry.end_ns.saturating_sub(pt.at_ns);
                        base * (replay.saturating_add(tail) as f64 / span).clamp(0.15, 1.0)
                    } else {
                        base
                    };
                    let cost = (expected / mean_ms).clamp(0.1, 10.0);
                    let runway =
                        (entry.end_ns.saturating_sub(pt.at_ns) as f64 / span).clamp(0.05, 1.0);
                    let picks = f64::from(pt.picks);
                    let decay = (1.0 + picks) * (1.0 + picks);
                    (idx, progress * runway / decay / cost)
                })
                .collect();
            let pt_total: f64 = pt_weights.iter().map(|(_, w)| w).sum();
            let mut pt_at = (self.next_u64() as f64 / u64::MAX as f64) * pt_total;
            let mut chosen_idx = pt_weights[pt_weights.len() - 1].0;
            for (idx, w) in &pt_weights {
                if pt_at < *w {
                    chosen_idx = *idx;
                    break;
                }
                pt_at -= w;
            }
            let (entry, t, value, focus_node) = {
                let mf = self.max_frontier.get_mut(&chosen_key).expect("chosen max");
                let pt = &mut mf.skyline[chosen_idx];
                pt.picks += 1;
                (pt.entry, pt.at_ns, pt.value, pt.node)
            };
            self.corpus[entry].report.picks += 1;
            let end = self.corpus[entry].end_ns.max(t);
            let at = if self.chance(4) {
                self.uniform(t, t + (end - t) / 2)
            } else {
                t
            };
            return (
                Target::Max {
                    node: chosen_key.0,
                    hash: chosen_key.1,
                    value,
                },
                entry,
                at,
                focus_node,
            );
        }
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum PointTier {
            Probe,
            Edge,
            Syscall,
        }
        let tier_of = |p: Point| match p {
            Point::Probe(_) => PointTier::Probe,
            Point::Edge { .. } => PointTier::Edge,
            Point::Syscall { .. } => PointTier::Syscall,
        };
        let mut lowest: HashMap<(u16, Point), u8> = HashMap::new();
        let mut has_probes = false;
        let mut has_edges = false;
        let mut has_syscalls = false;
        for f in self.earliest.keys() {
            let b = lowest.entry((f.node, f.point)).or_insert(f.bucket);
            *b = (*b).min(f.bucket);
            match f.point {
                Point::Probe(_) => has_probes = true,
                Point::Edge { .. } => has_edges = true,
                Point::Syscall { .. } => has_syscalls = true,
            }
        }
        let want_tier = match (has_probes, has_edges, has_syscalls) {
            (true, true, true) => {
                if !self.chance(4) {
                    PointTier::Probe
                } else if self.chance(4) {
                    PointTier::Syscall
                } else {
                    PointTier::Edge
                }
            }
            (true, true, false) => {
                if self.chance(4) {
                    PointTier::Edge
                } else {
                    PointTier::Probe
                }
            }
            (true, false, true) => {
                if self.chance(4) {
                    PointTier::Syscall
                } else {
                    PointTier::Probe
                }
            }
            (true, false, false) => PointTier::Probe,
            (false, true, true) => {
                if self.chance(4) {
                    PointTier::Syscall
                } else {
                    PointTier::Edge
                }
            }
            (false, true, false) => PointTier::Edge,
            (false, false, true) => PointTier::Syscall,
            (false, false, false) => PointTier::Probe,
        };
        let mut point_picks: HashMap<(u16, Point), u32> = HashMap::new();
        for (f, &p) in &self.feature_picks {
            *point_picks.entry((f.node, f.point)).or_insert(0) += p;
        }
        let weights: Vec<(Feature, f64)> = self
            .earliest
            .keys()
            .filter(|f| tier_of(f.point) == want_tier)
            .map(|f| {
                let key = (f.node, f.point);
                let is_first = lowest[&key] == f.bucket;
                let (first, rarity) = if is_first {
                    let inherited = self
                        .inherited_point_runs
                        .get(&key)
                        .copied()
                        .unwrap_or(0);
                    let organic = self.organic_point_runs.get(&key).copied().unwrap_or(1);
                    let eligible = completed.saturating_sub(inherited).max(organic);
                    let p_hat = (organic as f64 + 0.5) / (eligible as f64 + 1.0);
                    (1.0, 1.0 / p_hat)
                } else {
                    let hits = self.feature_runs.get(f).copied().unwrap_or(1).max(1) as f64;
                    let p_hat = (hits + 0.5) / (completed as f64 + 1.0);
                    (0.01, (1.0 / p_hat).sqrt())
                };
                // Collapse picks across buckets of the same `(node, point)`
                // while keeping distinct nodes independent.
                let picks = f64::from(point_picks.get(&key).copied().unwrap_or(0));
                let wins = self.feature_wins.get(f).copied().unwrap_or(0.0);
                let (entry_idx, t) = self.earliest[f];
                let entry = &self.corpus[entry_idx];
                let base = full_ms(entry);
                let span = entry.end_ns.saturating_sub(root_ns).max(1) as f64;
                let cached_ns = self.worker_cached_ns(wid, entry_idx, t);
                let expected = if cached_ns > root_ns {
                    let replay = t.saturating_sub(cached_ns);
                    let tail = entry.end_ns.saturating_sub(t);
                    base * (replay.saturating_add(tail) as f64 / span).clamp(0.15, 1.0)
                } else {
                    base
                };
                let cost = (expected / mean_ms).clamp(0.1, 10.0);
                let runway = (entry.end_ns.saturating_sub(t) as f64 / span).clamp(0.05, 1.0);
                let decay = (1.0 + picks) * (1.0 + picks);
                (*f, first * rarity * runway * (1.0 + wins) / decay / cost)
            })
            .collect();
        let total: f64 = weights.iter().map(|(_, w)| w).sum();
        let mut at = (self.next_u64() as f64 / u64::MAX as f64) * total;
        let mut chosen = weights[weights.len() - 1].0;
        for (f, w) in &weights {
            if at < *w {
                chosen = *f;
                break;
            }
            at -= w;
        }
        *self.feature_picks.entry(chosen).or_insert(0) += 1;
        let (entry, t) = self.earliest[&chosen];
        self.corpus[entry].report.picks += 1;
        let end = self.corpus[entry].end_ns.max(t);
        let at = if t >= end {
            // Feature was only observed at run end (e.g. a run shorter than
            // `sample_ns` or an exit-time syscall/probe): forking at `end`
            // leaves zero runway for mutations, so back off into the parent's
            // active prefix `[from, midpoint]`.
            let from = self.corpus[entry]
                .report
                .lineage
                .last()
                .map_or(root_ns, |s| s.from_ns);
            if self.chance(2) {
                from
            } else {
                self.uniform(from, from + end.saturating_sub(from) / 2)
            }
        } else if self.chance(4) {
            self.uniform(t, t + (end - t) / 2)
        } else {
            t
        };
        (Target::Feature(chosen), entry, at, chosen.node)
    }

    /// Eligible mutation operators permitted by this search's fault model.
    fn enabled_ops(&self, nemesis_on: bool, buggify_on: bool) -> Vec<MutOp> {
        let mut ops = vec![MutOp::Reseed];
        if nemesis_on
            && let Some(nem) = &self.cfg.template.nemesis
            && !nem.eligible_nodes.is_empty()
        {
            if (nem.partition_prob_ppm > 0 || nem.asymmetric_partition_prob_ppm > 0)
                && nem.eligible_nodes.len() >= 2
            {
                ops.push(MutOp::Isolate);
            }
            if nem.heal_prob_ppm > 0 || nem.pause_prob_ppm > 0 || nem.clog_prob_ppm > 0 {
                ops.push(MutOp::Heal);
            }
            if nem.pause_prob_ppm > 0 {
                ops.push(MutOp::Pause);
            }
            if nem.clog_prob_ppm > 0 {
                ops.push(MutOp::Clog);
            }
            if nem.crash_prob_ppm > 0 && nem.max_crashed > 0 {
                ops.push(MutOp::Crash);
            }
            if nem.clock_step_prob_ppm > 0 {
                ops.push(MutOp::ClockStep);
            }
            if nem.clock_drift_prob_ppm > 0 {
                ops.push(MutOp::ClockDrift);
            }
        }
        if buggify_on {
            ops.push(MutOp::FlipBuggify);
        }
        ops
    }

    /// MOpt-style adaptive operator choice: samples among enabled operators by
    /// their smoothed recent win rate, keeping a floor on `Reseed` and every
    /// enabled fault operator so no phase transition is ever starved.
    fn pick_mut_op(&mut self, nemesis_on: bool, buggify_on: bool) -> MutOp {
        let ops = self.enabled_ops(nemesis_on, buggify_on);
        if ops.len() == 1 {
            return ops[0];
        }
        let weights: Vec<(MutOp, f64)> = ops
            .into_iter()
            .map(|op| {
                let attempts = self.op_attempts.get(&op).copied().unwrap_or(0.0);
                let wins = self.op_wins.get(&op).copied().unwrap_or(0.0);
                let rate = (wins + 1.0) / (attempts + 4.0);
                let floor = if op == MutOp::Reseed { 0.30 } else { 0.05 };
                (op, rate.max(floor))
            })
            .collect();
        let total: f64 = weights.iter().map(|(_, w)| w).sum();
        let mut at = (self.next_u64() as f64 / u64::MAX as f64) * total;
        let mut chosen = weights[weights.len() - 1].0;
        for (op, w) in &weights {
            if at < *w {
                chosen = *op;
                break;
            }
            at -= w;
        }
        chosen
    }

    /// Picks a target eligible node for a fault mutation, half the time
    /// targeting `focus_node` (if eligible) and half the time targeting a
    /// different eligible peer (so e.g. isolating the current leader lets the
    /// focus follower win election).
    fn pick_fault_victim(&mut self, eligible: &[usize], focus_node: u16) -> usize {
        let focus = focus_node as usize;
        let focus_eligible = eligible.contains(&focus);
        if focus_eligible && (eligible.len() == 1 || self.chance(2)) {
            return focus;
        }
        if focus_eligible && eligible.len() > 1 {
            let idx = (self.next_u64() % (eligible.len() - 1) as u64) as usize;
            return eligible
                .iter()
                .copied()
                .filter(|&n| n != focus)
                .nth(idx)
                .unwrap_or(eligible[0]);
        }
        eligible[(self.next_u64() % eligible.len() as u64) as usize]
    }

    /// Builds a 2-group symmetric partition isolating `victim` from its
    /// eligible peers, half the time keeping non-eligible nodes (e.g. clients)
    /// on `victim`'s side so clients can exercise a stale leader.
    fn isolate_groups(
        &mut self,
        eligible: &[usize],
        total_nodes: usize,
        victim: usize,
    ) -> Vec<Vec<usize>> {
        let non_eligible: Vec<usize> = (0..total_nodes)
            .filter(|n| !eligible.contains(n))
            .collect();
        let (g1, g2) = if !non_eligible.is_empty() && self.chance(2) {
            let mut with_clients = vec![victim];
            with_clients.extend(non_eligible);
            let peers: Vec<usize> = eligible.iter().copied().filter(|&n| n != victim).collect();
            (with_clients, peers)
        } else {
            let others: Vec<usize> = (0..total_nodes).filter(|&n| n != victim).collect();
            (vec![victim], others)
        };
        vec![g1, g2]
    }

    /// A child of entry `parent` forked at virtual time `at`, with a fresh
    /// seed and schedule (resetting drawn BUGGIFY sites) plus an MOpt-selected
    /// mutation operator: pure reseed, BUGGIFY site toggle, or a structured
    /// cluster fault permitted by the spec's `NemesisConfig`.
    fn fork_from(&mut self, parent: usize, at: u64, focus_node: u16) -> Job {
        let mut lineage = self.corpus[parent].report.lineage.clone();
        let last = lineage
            .last()
            .cloned()
            .expect("a corpus entry has a lineage");
        let fault_end = self.cfg.template.fault_window.end;
        let max_step_at = if fault_end < u64::MAX {
            fault_end.saturating_sub(1).max(last.from_ns)
        } else {
            u64::MAX
        };
        let clamped_at = at.min(max_step_at);
        if clamped_at <= last.from_ns {
            // A sibling: the parent's last step again, reseeded.
            lineage.pop();
        }
        let step_at = clamped_at.max(last.from_ns);
        let mut step = self.fresh_step(step_at);
        step.buggify = self.cfg.template.buggify_enabled;
        step.nemesis = last.nemesis;
        if self.cfg.template.buggify_enabled && self.chance(10) {
            step.buggify = false;
        }
        if self.cfg.template.nemesis.is_some() && !step.nemesis && self.chance(4) {
            step.nemesis = true;
        }
        let present: Vec<(u64, bool)> = if step.buggify {
            let fork_at = step.from_ns;
            let mut present_map: BTreeMap<u64, bool> = BTreeMap::new();
            for s in &self.corpus[parent].drawn_buggify {
                if s.first_ns <= fork_at && fork_at < s.until_ns {
                    *present_map.entry(s.hash).or_insert(false) |= s.active;
                }
            }
            present_map.into_iter().collect()
        } else {
            Vec::new()
        };
        let op = self.pick_mut_op(step.nemesis, step.buggify && !present.is_empty());
        if step.buggify {
            let active: Vec<u64> = present
                .iter()
                .filter(|(_, is_active)| *is_active)
                .map(|(hash, _)| *hash)
                .collect();
            if op == MutOp::FlipBuggify && !present.is_empty() {
                let idx = (self.next_u64() % present.len() as u64) as usize;
                let (hash, is_active) = present[idx];
                step.force_buggify.push((hash, !is_active));
            } else if !active.is_empty() && self.chance(2) {
                // Keep at most two active sites live in the parent at `fork_at`
                // so a fault chain can continue without ratcheting every site
                // permanently on across deeper lineages.
                let keep = active.len().min(2);
                let start = (self.next_u64() % active.len() as u64) as usize;
                for i in 0..keep {
                    step.force_buggify
                        .push((active[(start + i) % active.len()], true));
                }
            } else if !present.is_empty() && self.chance(4) {
                let idx = (self.next_u64() % present.len() as u64) as usize;
                let (hash, is_active) = present[idx];
                step.force_buggify.push((hash, !is_active));
            }
        }
        if step.nemesis
            && let Some(nem) = self.cfg.template.nemesis.clone()
        {
            let eligible = &nem.eligible_nodes;
            let total_nodes = self
                .node_count
                .max(eligible.iter().copied().max().map_or(0, |m| m + 1));
            const DELAY_TICKS: [u64; 4] = [2, 4, 8, 16];
            match op {
                MutOp::Isolate if eligible.len() >= 2 => {
                    let victim = self.pick_fault_victim(eligible, focus_node);
                    let peers: Vec<usize> =
                        eligible.iter().copied().filter(|&n| n != victim).collect();
                    let asymmetric_only =
                        nem.partition_prob_ppm == 0 && nem.asymmetric_partition_prob_ppm > 0;
                    // Keep the MOpt operator space compact by folding partition
                    // shapes under `Isolate`: 40% symmetric isolate, 30%
                    // asymmetric/bridge partition, 30% timed 2-step sequence
                    // (`Isolate -> Heal` or `Isolate -> Swap`). When only
                    // `asymmetric_partition_prob_ppm` is enabled, emit only
                    // asymmetric/bridge partitions.
                    let shape_roll = if asymmetric_only {
                        5
                    } else {
                        self.next_u64() % 10
                    };
                    match shape_roll {
                        0..=3 => {
                            let groups = self.isolate_groups(eligible, total_nodes, victim);
                            step.faults.push(BranchFault::Partition { groups });
                        }
                        4..=6 => {
                            let blocked = if eligible.len() >= 3 && self.chance(2) {
                                let peer = peers[(self.next_u64() % peers.len() as u64) as usize];
                                vec![(victim, peer), (peer, victim)]
                            } else if self.chance(2) {
                                peers.into_iter().map(|p| (victim, p)).collect()
                            } else {
                                peers.into_iter().map(|p| (p, victim)).collect()
                            };
                            step.faults
                                .push(BranchFault::AsymmetricPartition { blocked });
                        }
                        _ => {
                            let groups = self.isolate_groups(eligible, total_nodes, victim);
                            step.faults.push(BranchFault::Partition { groups });
                            let ticks =
                                DELAY_TICKS[(self.next_u64() % DELAY_TICKS.len() as u64) as usize];
                            let delay_ns = nem.tick_ns.max(1).saturating_mul(ticks);
                            if step_at.saturating_add(delay_ns) < fault_end {
                                if nem.heal_prob_ppm > 0 && self.chance(2) {
                                    step.delayed_faults.push((delay_ns, BranchFault::Heal));
                                    if nem.pause_prob_ppm > 0 {
                                        for &n in eligible {
                                            step.delayed_faults
                                                .push((delay_ns, BranchFault::Resume { node: n }));
                                        }
                                    }
                                } else {
                                    let next_victim =
                                        peers[(self.next_u64() % peers.len() as u64) as usize];
                                    let next_groups =
                                        self.isolate_groups(eligible, total_nodes, next_victim);
                                    step.delayed_faults.push((delay_ns, BranchFault::Heal));
                                    step.delayed_faults.push((
                                        delay_ns,
                                        BranchFault::Partition {
                                            groups: next_groups,
                                        },
                                    ));
                                }
                            }
                        }
                    }
                }
                MutOp::Heal => {
                    step.faults.push(BranchFault::Heal);
                    if nem.clog_prob_ppm > 0 {
                        step.faults.push(BranchFault::UnclogAll);
                    }
                    if nem.pause_prob_ppm > 0 {
                        for &n in eligible {
                            step.faults.push(BranchFault::Resume { node: n });
                        }
                    }
                }
                MutOp::Pause if !eligible.is_empty() => {
                    let victim = self.pick_fault_victim(eligible, focus_node);
                    // Resume any other paused eligible node first so we stay
                    // within `max_crashed`.
                    for &n in eligible {
                        if n != victim {
                            step.faults.push(BranchFault::Resume { node: n });
                        }
                    }
                    step.faults.push(BranchFault::Pause { node: victim });
                    // Half the time pair `Pause` with a scheduled `Resume`
                    // (bounded GC / VM stall).
                    if self.chance(2) {
                        let ticks =
                            DELAY_TICKS[(self.next_u64() % DELAY_TICKS.len() as u64) as usize];
                        let delay_ns = nem.tick_ns.max(1).saturating_mul(ticks);
                        if step_at.saturating_add(delay_ns) < fault_end {
                            step.delayed_faults
                                .push((delay_ns, BranchFault::Resume { node: victim }));
                        }
                    }
                }
                MutOp::Clog if !eligible.is_empty() => {
                    let victim = self.pick_fault_victim(eligible, focus_node);
                    let ticks = 1 + (self.next_u64() % 4);
                    let until_ns = step_at
                        .saturating_add(nem.tick_ns.max(1).saturating_mul(ticks))
                        .min(fault_end);
                    step.faults.push(BranchFault::ClogNode {
                        node: victim,
                        until_ns,
                    });
                }
                MutOp::Crash if !eligible.is_empty() => {
                    let victim = self.pick_fault_victim(eligible, focus_node);
                    step.faults.push(BranchFault::Crash { node: victim });
                }
                MutOp::ClockStep if !eligible.is_empty() => {
                    let victim = self.pick_fault_victim(eligible, focus_node);
                    let max_step = if nem.max_clock_step_ns == 0 {
                        rewind_vmm::net::DEFAULT_NEMESIS_MAX_CLOCK_STEP_NS
                    } else {
                        nem.max_clock_step_ns
                    };
                    let delta_ns = 1 + (self.next_u64() % max_step);
                    step.faults.push(BranchFault::StepClock {
                        node: victim,
                        delta_ns,
                    });
                }
                MutOp::ClockDrift if !eligible.is_empty() => {
                    let victim = self.pick_fault_victim(eligible, focus_node);
                    let max_drift = if nem.max_clock_drift_ppm == 0 {
                        rewind_vmm::net::DEFAULT_NEMESIS_MAX_CLOCK_DRIFT_PPM
                    } else {
                        nem.max_clock_drift_ppm.min(500_000)
                    };
                    let span = u64::from(max_drift) * 2 + 1;
                    let drift_ppm = ((self.next_u64() % span) as i64 - i64::from(max_drift)) as i32;
                    step.faults.push(BranchFault::SetClockDrift {
                        node: victim,
                        drift_ppm,
                    });
                }
                _ => {}
            }
        }
        lineage.push(step);
        Job {
            lineage,
            parent: Some(parent),
            target: None,
            op: Some(op),
        }
    }

    /// The branch a step runs under.
    fn branch(&self, step: &LineageStep) -> BranchConfig {
        lineage_step_branch(&self.cfg.template, step)
    }

    fn steps(&self, lineage: &[LineageStep]) -> Vec<(u64, BranchConfig)> {
        lineage
            .iter()
            .map(|s| (s.from_ns, self.branch(s)))
            .collect()
    }

    /// Takes a finished run in: its features into the virgin map, and the
    /// run into the corpus if it set any new one or reached a rare feature
    /// meaningfully earlier.
    fn take(&mut self, job: Job, result: RunResult) -> BranchOutcome {
        let RunResult {
            mut outcome,
            coverage,
            trace: _,
        } = result;
        let at_ms = self.started.elapsed().as_millis() as u64;
        let branch = self.outcomes.len();
        let is_root = job.parent.is_none();
        self.completed_runs += 1;
        if is_root {
            self.root_runs += 1;
        }
        let fork_at = job.lineage.last().map_or(0, |s| s.from_ns);
        if let Some(p) = job.parent {
            for (&key, &pt_ns) in &self.corpus[p].points {
                if pt_ns <= fork_at {
                    *self.inherited_point_runs.entry(key).or_insert(0) += 1;
                }
            }
        }
        for &(node, arch) in &coverage.syscall_arches {
            if arch != 0 {
                self.syscall_arches.entry(node).or_insert(arch);
            }
        }
        self.syscalls_dropped = self.syscalls_dropped.max(coverage.syscalls_dropped);
        let mut organic_points = BTreeSet::new();
        let mut run_points: HashMap<(u16, Point), u64> = HashMap::new();
        for &(key, t) in &coverage.point_first_ns {
            let entry_t = run_points.entry(key).or_insert(t);
            *entry_t = (*entry_t).min(t);
        }
        for &(f, t) in &coverage.features {
            *self.feature_runs.entry(f).or_insert(0) += 1;
            let entry_t = run_points.entry((f.node, f.point)).or_insert(t);
            *entry_t = (*entry_t).min(t);
        }
        for &key in run_points.keys() {
            let inherited = job.parent.is_some_and(|p| {
                self.corpus[p]
                    .points
                    .get(&key)
                    .is_some_and(|&pt_ns| pt_ns <= fork_at)
            });
            if !inherited {
                organic_points.insert(key);
            }
        }
        let mut brand_new_probe = false;
        let mut brand_new_edge = false;
        let mut brand_new_syscall = false;
        for key in organic_points {
            let count = self.organic_point_runs.entry(key).or_insert(0);
            if *count == 0 {
                match key.1 {
                    Point::Probe(_) => brand_new_probe = true,
                    Point::Edge { .. } => brand_new_edge = true,
                    Point::Syscall { .. } => brand_new_syscall = true,
                }
            }
            *count += 1;
        }
        // Priority tiers for burst preemption:
        // 1. Explicit `probe!` / `probe_max!` sites (when present, neither
        //    edges nor syscalls preempt active probe fork bursts).
        // 2. SanCov `Point::Edge` (when no explicit probes exist, edges drive
        //    burst preemption while syscalls still enrich the corpus).
        // 3. Guest kernel `Point::Syscall` (on uninstrumented binaries with no
        //    explicit probes or SanCov edges, syscalls drive full burst
        //    preemption).
        let has_explicit_probes = self
            .organic_point_runs
            .keys()
            .any(|(_, p)| matches!(p, Point::Probe(_)))
            || !self.max_frontier.is_empty();
        let has_edges = self
            .organic_point_runs
            .keys()
            .any(|(_, p)| matches!(p, Point::Edge { .. }));
        let mut brand_new_point = brand_new_probe
            || (!has_explicit_probes && brand_new_edge)
            || (!has_explicit_probes && !has_edges && brand_new_syscall);
        // Track continuous max-probes per `(node, hash)` to each node's peak
        // value and earliest timestamp in this run.
        let mut run_max: BTreeMap<(u16, u64), (u64, u64)> = BTreeMap::new();
        for &(node, hash, value, at_ns) in &coverage.max_values {
            run_max
                .entry((node, hash))
                .and_modify(|cur| {
                    if value > cur.0 || (value == cur.0 && at_ns < cur.1) {
                        *cur = (value, at_ns);
                    }
                })
                .or_insert((value, at_ns));
        }
        // (node, hash, value, at_ns, strict_improvement, preempt)
        let mut max_updates: Vec<(u16, u64, u64, u64, bool, bool)> = Vec::new();
        let mut new_max_record = false;
        for ((node, hash), (val, at_ns)) in run_max {
            match self.max_frontier.get_mut(&(node, hash)) {
                None => {
                    max_updates.push((node, hash, val, at_ns, true, true));
                    new_max_record = true;
                }
                Some(mf) => {
                    let old_best = mf.best_value();
                    if val == old_best {
                        mf.runs_at_best += 1;
                    }
                    let (admits, strict) = mf.classifies(val, at_ns);
                    if admits {
                        let trivial = mf.is_trivial_counter(self.root_runs.max(1));
                        let milestone = MaxFrontier::is_milestone(old_best, val);
                        max_updates.push((node, hash, val, at_ns, strict, milestone && !trivial));
                        if strict {
                            new_max_record = true;
                        }
                    }
                }
            }
        }
        if max_updates.iter().any(|u| u.5) {
            brand_new_point = true;
        }
        // Track concurrent cross-node probe pairs and black-box NetSwitch
        // signatures in the capped secondary frontier pool. On instrumented
        // clusters (explicit probes or SanCov edges present), only cross-node
        // pairs where BOTH node-scoped probes are genuinely rare enter
        // `secondary_frontier`, avoiding corpus bloat from common background
        // probes and noisy packet n-grams. On uninstrumented clusters (no
        // explicit probes or SanCov edges), black-box `SwitchSig` features stay
        // eligible alongside guest syscall coverage.
        let instrumented = has_explicit_probes
            || has_edges
            || !max_updates.is_empty()
            || coverage
                .features
                .iter()
                .any(|(f, _)| matches!(f.point, Point::Probe(_) | Point::Edge { .. }));
        let primary_absent = self.earliest.is_empty()
            && self.max_frontier.is_empty()
            && coverage.features.is_empty()
            && max_updates.is_empty();
        let completed_for_rarity = self.completed_runs.max(4);
        let min_rarity_denom = if self.completed_runs < 4 { 4 } else { 1 };
        let probe_is_rare = |node: u16,
                             hash: u64,
                             organic_runs: &HashMap<(u16, Point), u64>,
                             inherited_runs: &HashMap<(u16, Point), u64>|
         -> bool {
            let key = (node, Point::Probe(hash));
            let inherited = inherited_runs.get(&key).copied().unwrap_or(0);
            let organic = organic_runs.get(&key).copied().unwrap_or(1);
            let eligible = completed_for_rarity.saturating_sub(inherited).max(organic);
            organic * 4 <= eligible.max(min_rarity_denom)
        };
        if instrumented {
            // Reevaluate retained pairs as rarity evolves so common first-run
            // pairs never permanently occupy rare-pair slots (#1558).
            let organic_ref = &self.organic_point_runs;
            let inherited_ref = &self.inherited_point_runs;
            self.secondary_frontier.retain(|k, _| match *k {
                SecondaryKey::SwitchSig(_) => false,
                SecondaryKey::CrossNodePair {
                    lo_node,
                    lo_hash,
                    hi_node,
                    hi_hash,
                } => {
                    probe_is_rare(lo_node, lo_hash, organic_ref, inherited_ref)
                        && probe_is_rare(hi_node, hi_hash, organic_ref, inherited_ref)
                }
            });
        }
        let secondary_cap = if !instrumented {
            MAX_SECONDARY_FRONTIER_BLACKBOX
        } else {
            MAX_SECONDARY_FRONTIER_INSTRUMENTED
        };
        let mut secondary_updates: Vec<(SecondaryKey, u64, u16)> = Vec::new();
        let mut new_secondary_count = 0usize;
        let run_secondary = coverage
            .cross_node_pairs
            .iter()
            .map(|&(lo_node, lo_hash, hi_node, hi_hash, at_ns, node)| {
                (
                    SecondaryKey::CrossNodePair {
                        lo_node,
                        lo_hash,
                        hi_node,
                        hi_hash,
                    },
                    at_ns,
                    node,
                )
            })
            .chain(
                coverage
                    .switch_sigs
                    .iter()
                    .map(|&(sig, at_ns, node)| (SecondaryKey::SwitchSig(sig), at_ns, node)),
            );
        for (key, at_ns, node) in run_secondary {
            let count = self.secondary_runs.entry(key).or_insert(0);
            let is_new = *count == 0;
            *count += 1;
            let frontier_eligible = match key {
                SecondaryKey::SwitchSig(_) => !instrumented,
                SecondaryKey::CrossNodePair {
                    lo_node,
                    lo_hash,
                    hi_node,
                    hi_hash,
                } => {
                    !instrumented
                        || (probe_is_rare(
                            lo_node,
                            lo_hash,
                            &self.organic_point_runs,
                            &self.inherited_point_runs,
                        ) && probe_is_rare(
                            hi_node,
                            hi_hash,
                            &self.organic_point_runs,
                            &self.inherited_point_runs,
                        ))
                }
            };
            if !frontier_eligible {
                continue;
            }
            let in_frontier = self.secondary_frontier.contains_key(&key);
            if is_new {
                new_secondary_count += 1;
                secondary_updates.push((key, at_ns, node));
            } else if !in_frontier {
                // Previously seen pair that was evicted or skipped while common
                // is eligible again now that its probes are rare (#1579).
                secondary_updates.push((key, at_ns, node));
            } else if *count <= 8
                && self
                    .secondary_frontier
                    .get(&key)
                    .is_some_and(|p| at_ns < p.at_ns.saturating_sub(p.at_ns / 20))
            {
                secondary_updates.push((key, at_ns, node));
            }
        }
        if primary_absent && new_secondary_count > 0 {
            brand_new_point = true;
        }
        let max_retained_runs = self
            .secondary_frontier
            .keys()
            .map(|k| self.secondary_runs.get(k).copied().unwrap_or(1))
            .max()
            .unwrap_or(0);
        let secondary_admits = secondary_updates.iter().any(|(k, _, _)| {
            !self.secondary_frontier.contains_key(k)
                && (self.secondary_frontier.len() < secondary_cap
                    || self.secondary_runs.get(k).copied().unwrap_or(1) < max_retained_runs)
        });
        let features: Vec<Feature> = coverage.features.iter().map(|(f, _)| *f).collect();
        for (hash, name) in coverage.names {
            self.names.entry(hash).or_insert(name);
        }
        if coverage.stats.sancov_modules >= self.sancov.sancov_modules {
            self.sancov = coverage.stats;
        }
        let novelty = self.virgin.add(&features);
        if brand_new_point {
            self.novel_point_epoch += 1;
            self.runs_since_new_point = 0;
        } else {
            self.runs_since_new_point += 1;
        }
        outcome.lineage = job.lineage.clone();
        outcome.new_features = novelty.features.len();
        outcome.at_ms = at_ms;
        // Features unseen before, or reached meaningfully earlier (at least
        // 5% sooner) than any previous run.
        let earlier: Vec<(Feature, u64)> = coverage
            .features
            .iter()
            .filter(|&&(f, t)| match self.earliest.get(&f) {
                None => true,
                Some(&(_, best)) => t < best.saturating_sub(best / 20),
            })
            .copied()
            .collect();
        let secondary_win = primary_absent && new_secondary_count > 0;
        match job.target {
            Some(Target::Feature(f)) => {
                if !novelty.points.is_empty() || new_max_record {
                    *self.feature_wins.entry(f).or_insert(0.0) += 1.0;
                }
            }
            Some(Target::Max { node, hash, .. }) => {
                let raised_self = max_updates.iter().any(|u| u.0 == node && u.1 == hash && u.4);
                if !novelty.points.is_empty() || raised_self {
                    *self.max_wins.entry((node, hash)).or_insert(0.0) += 1.0;
                }
            }
            Some(Target::Secondary(key))
                if !novelty.points.is_empty() || new_max_record || secondary_win =>
            {
                *self.secondary_wins.entry(key).or_insert(0.0) += 1.0;
            }
            Some(Target::Secondary(_)) | None => {}
        }
        if let Some(op) = job.op {
            *self.op_attempts.entry(op).or_insert(0.0) += 1.0;
            if !novelty.points.is_empty() || new_max_record || secondary_win {
                *self.op_wins.entry(op).or_insert(0.0) += 1.0;
            }
            if self.completed_runs.is_multiple_of(64) {
                for v in self.op_attempts.values_mut() {
                    *v *= 0.85;
                }
                for v in self.op_wins.values_mut() {
                    *v *= 0.85;
                }
            }
        }
        // Only admit an `only_earlier` run (zero new features) when it
        // meaningfully speeds up reaching a rare point, avoiding corpus bloat
        // from timing jitter on busy probes.
        let rare_earlier = earlier.iter().any(|&(f, _)| {
            self.earliest.contains_key(&f)
                && self
                    .organic_point_runs
                    .get(&(f.node, f.point))
                    .copied()
                    .unwrap_or(1)
                    <= 8
        });
        if !novelty.is_empty() || rare_earlier || !max_updates.is_empty() || secondary_admits {
            let mut new_probes = BTreeSet::new();
            let mut new_edges = Vec::new();
            let mut new_syscalls = Vec::new();
            for &(node, point) in &novelty.points {
                match point {
                    Point::Probe(hash) => {
                        new_probes.insert(
                            self.names
                                .get(&hash)
                                .cloned()
                                .unwrap_or_else(|| format!("#{hash:016x}")),
                        );
                    }
                    Point::Edge { module, index } => new_edges.push((node, module, index)),
                    Point::Syscall { .. } => {
                        if let Some(entry) = point.syscall_entry() {
                            let arch = self.syscall_arches.get(&node).copied().unwrap_or(0);
                            new_syscalls.push((node, entry.format(arch)));
                        }
                    }
                }
            }
            let id = self.corpus.len();
            outcome.corpus_entry = Some(id);
            if !novelty.is_empty() || rare_earlier {
                for &(f, t) in &earlier {
                    self.earliest.insert(f, (id, t));
                }
            }
            for &(node, hash, val, at_ns, _, _) in &max_updates {
                match self.max_frontier.get_mut(&(node, hash)) {
                    Some(mf) => mf.insert(val, id, at_ns, node, is_root),
                    None => {
                        self.max_frontier.insert(
                            (node, hash),
                            MaxFrontier {
                                skyline: vec![MaxPoint {
                                    value: val,
                                    entry: id,
                                    at_ns,
                                    node,
                                    picks: 0,
                                }],
                                improvements: 1,
                                root_improvements: u64::from(is_root),
                                runs_at_best: 1,
                            },
                        );
                    }
                }
            }
            for (key, at_ns, node) in secondary_updates {
                if let Some(existing) = self.secondary_frontier.get_mut(&key) {
                    existing.entry = id;
                    existing.at_ns = at_ns;
                    existing.node = node;
                    continue;
                }
                if self.secondary_frontier.len() >= secondary_cap {
                    let cand_runs = self.secondary_runs.get(&key).copied().unwrap_or(1);
                    let victim = self
                        .secondary_frontier
                        .iter()
                        .max_by_key(|(k, p)| {
                            (
                                self.secondary_runs.get(*k).copied().unwrap_or(1),
                                p.picks,
                            )
                        })
                        .map(|(&k, _)| k);
                    if let Some(v) = victim
                        && self.secondary_runs.get(&v).copied().unwrap_or(1) > cand_runs
                    {
                        self.secondary_frontier.remove(&v);
                    } else {
                        continue;
                    }
                }
                self.secondary_frontier.insert(
                    key,
                    SecondaryPoint {
                        entry: id,
                        at_ns,
                        node,
                        picks: 0,
                    },
                );
            }
            self.corpus.push(Entry {
                report: CorpusEntry {
                    id,
                    parent: job.parent,
                    lineage: job.lineage.clone(),
                    branch,
                    found_ms: at_ms,
                    new_features: novelty.features.len(),
                    new_probes: new_probes.into_iter().collect(),
                    new_edges,
                    new_syscalls,
                    picks: 0,
                },
                end_ns: outcome.cluster_ns,
                points: run_points,
                drawn_buggify: coverage.buggify_sites,
                wall_ms: outcome.wall_ms,
            });
            self.growth.push(GrowthPoint {
                at_ms,
                branches: branch + 1,
                features: self.virgin.features(),
                points: self.virgin.points(),
                corpus: self.corpus.len(),
            });
        }
        if outcome.failed() {
            self.failed = true;
            if !outcome.budget_cutoff {
                let sig = failure_signature(&outcome);
                let count = {
                    let entry = self.failure_sig_counts.entry(sig.clone()).or_insert(0);
                    *entry += 1;
                    *entry
                };
                if let Some(max_groups) = self.cfg.max_failure_groups
                    && max_groups > 0
                    && self.failure_sig_counts.len() >= max_groups
                {
                    self.stop_dispatch = true;
                }
                let completed = self.completed_runs as usize;
                if self.cfg.abort_on_systematic_failure
                    && completed >= SYSTEMATIC_FAILURE_MIN_BRANCHES
                    && count.saturating_mul(100)
                        >= completed.saturating_mul(SYSTEMATIC_FAILURE_PERCENT)
                {
                    self.stop_dispatch = true;
                    self.aborted_reason.get_or_insert_with(|| {
                        format!(
                            "systematic failure ({count}/{completed} branches failed with the same \
                             signature: {sig}); pass --no-abort-systematic to disable"
                        )
                    });
                }
            }
        }
        self.outcomes.push(outcome.clone());
        outcome
    }

    /// Takes in a run Rewind failed to make: reported with its lineage, it
    /// stops nothing, since the guest neither passed nor failed it.
    fn take_error(&mut self, job: Job, error: String) -> BranchOutcome {
        let mut outcome = BranchOutcome::errored(job.lineage, error);
        outcome.at_ms = self.started.elapsed().as_millis() as u64;
        self.outcomes.push(outcome.clone());
        outcome
    }

    fn finish(self) -> SearchResult {
        let mut max_probes: BTreeMap<String, u64> = BTreeMap::new();
        for ((_, hash), mf) in &self.max_frontier {
            let name = self
                .names
                .get(hash)
                .cloned()
                .unwrap_or_else(|| format!("#{hash:016x}"));
            let best = mf.best_value();
            max_probes
                .entry(name)
                .and_modify(|cur| *cur = (*cur).max(best))
                .or_insert(best);
        }
        let mut cross_node_pairs = 0usize;
        let mut switch_features = 0usize;
        for key in self.secondary_runs.keys() {
            match key {
                SecondaryKey::CrossNodePair { .. } => cross_node_pairs += 1,
                SecondaryKey::SwitchSig(_) => switch_features += 1,
            }
        }
        let syscall_features = self
            .earliest
            .keys()
            .filter(|f| matches!(f.point, Point::Syscall { .. }))
            .count();
        SearchResult {
            outcomes: self.outcomes,
            corpus: self.corpus.into_iter().map(|e| e.report).collect(),
            growth: self.growth,
            features: self.virgin.features(),
            points: self.virgin.points(),
            probes: self
                .names
                .into_values()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
            max_probes,
            cross_node_pairs,
            switch_features,
            syscall_features,
            syscalls_dropped: self.syscalls_dropped,
            sancov: self.sancov,
            aborted_reason: self.aborted_reason,
        }
    }
}

/// Pool of warm, isolated OS worker processes that each boot a cluster root
/// once and run lineages from it.
struct EphemeralWarmDir(PathBuf);

impl Drop for EphemeralWarmDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct ExplorePool {
    workers: Vec<WorkerHandle>,
    node_count: usize,
    warm_cache_hit: bool,
    /// Keeps an ephemeral sibling-sharing temp directory (and its `.inputs`
    /// sealed copies) alive until all workers exit (#3022).
    _ephemeral_dir: Option<EphemeralWarmDir>,
}

impl std::fmt::Debug for ExplorePool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExplorePool")
            .field("workers", &self.workers.len())
            .finish()
    }
}

impl ExplorePool {
    /// Spawns `worker_count` isolated worker processes (pinned to distinct
    /// allowed host CPUs on Linux) and boots each to `root_until_ns` in
    /// parallel using default coverage settings (presence-only SanCov edges on
    /// all nodes).
    pub fn spawn(
        base_config: &ClusterConfig,
        root_until_ns: u64,
        worker_count: usize,
    ) -> Result<Self> {
        Self::spawn_with_coverage(
            base_config,
            root_until_ns,
            worker_count,
            EdgeBuckets::default(),
            Vec::new(),
        )
    }

    /// Spawns `worker_count` isolated worker processes with explicit SanCov
    /// edge bucketing (`edge_buckets`) and per-node edge mask
    /// (`edge_node_mask`, empty = all nodes enabled).
    pub fn spawn_with_coverage(
        base_config: &ClusterConfig,
        root_until_ns: u64,
        worker_count: usize,
        edge_buckets: EdgeBuckets,
        edge_node_mask: Vec<bool>,
    ) -> Result<Self> {
        Self::spawn_with_options(
            base_config,
            root_until_ns,
            worker_count,
            edge_buckets,
            edge_node_mask,
            None,
        )
    }

    /// Spawns `worker_count` isolated worker processes, optionally reusing or
    /// populating a persistent content-addressed warm-root snapshot cache at
    /// `warm_cache_dir` (and sharing a single warm boot across sibling workers
    /// even when `warm_cache_dir` is `None` and `worker_count > 1`).
    pub fn spawn_with_options(
        base_config: &ClusterConfig,
        root_until_ns: u64,
        worker_count: usize,
        edge_buckets: EdgeBuckets,
        edge_node_mask: Vec<bool>,
        warm_cache_dir: Option<PathBuf>,
    ) -> Result<Self> {
        Self::spawn_with_signal_and_options(
            base_config,
            root_until_ns,
            None,
            worker_count,
            edge_buckets,
            edge_node_mask,
            warm_cache_dir,
        )
    }

    /// Spawns `worker_count` isolated worker processes, optionally warming until
    /// a guest control signal (`warm_until_signal`) rather than a fixed virtual
    /// timestamp, and optionally reusing or populating a persistent warm-root
    /// snapshot cache at `warm_cache_dir`.
    pub fn spawn_with_signal_and_options(
        base_config: &ClusterConfig,
        root_until_ns: u64,
        warm_until_signal: Option<String>,
        worker_count: usize,
        edge_buckets: EdgeBuckets,
        edge_node_mask: Vec<bool>,
        warm_cache_dir: Option<PathBuf>,
    ) -> Result<Self> {
        let count = worker_count.max(1);
        let exe = match std::env::var_os("REWIND_EXPLORE_WORKER_BIN") {
            Some(p) if !p.is_empty() => PathBuf::from(p),
            _ => std::env::current_exe().context("locating current rewind executable")?,
        };
        let pin_cpus = if count > 1 && rewind_vmm::affinity::pin_enabled() {
            rewind_vmm::affinity::allowed_cpus()
        } else {
            Vec::new()
        };

        let pin_for = |wid: usize| (!pin_cpus.is_empty()).then(|| pin_cpus[wid % pin_cpus.len()]);

        // Share a single warm root across sibling workers (and across
        // invocations when `warm_cache_dir` is provided) whenever
        // `root_until_ns > 0` or `warm_until_signal` is set. Seal mutable
        // external kernel/image files once into `<cache_parent>/.inputs/<blake3>`
        // and compute the key from those exact bytes so publishers and cache-hit
        // restorers always open the identical immutable files (#3022).
        let mut ephemeral_dir: Option<EphemeralWarmDir> = None;
        let mut effective_config: Option<ClusterConfig> = None;
        let can_key_host_cpu = !base_config
            .nodes
            .iter()
            .any(|n| n.config.cpu == CpuModel::Host)
            || rewind_vmm::host_cpu_fingerprint().is_ok();
        let cache_plan = if (root_until_ns > 0 || warm_until_signal.is_some())
            && can_key_host_cpu
            && (warm_cache_dir.is_some() || count > 1)
        {
            let target_parent = match warm_cache_dir {
                Some(dir) => Some((dir, true)),
                None => create_private_unique_dir(&std::env::temp_dir(), "rewind-warm-root")
                    .ok()
                    .map(|tmp| {
                        ephemeral_dir = Some(EphemeralWarmDir(tmp.clone()));
                        (tmp, false)
                    }),
            };
            match target_parent {
                Some((parent, is_persistent)) => {
                    // Propagate input sealing / pinned disk digest mismatch
                    // errors fail-closed rather than silently bypassing (#3034).
                    let (sealed_cfg, key) = seal_config_and_cache_key(
                        &parent,
                        base_config,
                        root_until_ns,
                        warm_until_signal.as_deref(),
                    )?;
                    effective_config = Some(sealed_cfg);
                    Some((parent, key, is_persistent))
                }
                None => None,
            }
        } else {
            None
        };
        let worker_config = effective_config.as_ref().unwrap_or(base_config);
        let warm_sig_ref = warm_until_signal.as_deref();

        // Always launch workers (including worker 0) from short-lived scoped
        // threads so `affinity::pin_current_thread` never mutates the
        // coordinator thread's Linux CPU affinity (#3005).
        let spawn_parallel =
            |wids: std::ops::Range<usize>,
             warm_root: Option<(PathBuf, String)>|
             -> std::result::Result<Vec<WorkerHandle>, WorkerInitError> {
                let results: Vec<std::result::Result<WorkerHandle, WorkerInitError>> =
                    std::thread::scope(|s| {
                        let handles: Vec<_> = wids
                            .map(|wid| {
                                let exe_ref = &exe;
                                let mask = edge_node_mask.clone();
                                let pin = pin_for(wid);
                                let wr = warm_root.clone();
                                let ws = warm_sig_ref.map(str::to_string);
                                s.spawn(move || {
                                    WorkerHandle::spawn_and_init(
                                        exe_ref,
                                        worker_config,
                                        root_until_ns,
                                        ws,
                                        pin,
                                        edge_buckets,
                                        mask,
                                        wr,
                                        None,
                                    )
                                })
                            })
                            .collect();
                        handles
                            .into_iter()
                            .map(|h| h.join().expect("explore pool init thread panicked"))
                            .collect()
                    });
                let mut fatal: Option<anyhow::Error> = None;
                let mut corrupt: Option<anyhow::Error> = None;
                let mut out = Vec::with_capacity(results.len());
                for r in results {
                    match r {
                        Ok(w) => out.push(w),
                        Err(WorkerInitError::Fatal(e)) => {
                            if fatal.is_none() {
                                fatal = Some(e);
                            }
                        }
                        Err(WorkerInitError::WarmRootCorrupt(e)) => {
                            if corrupt.is_none() {
                                corrupt = Some(e);
                            }
                        }
                    }
                }
                if let Some(e) = fatal {
                    return Err(WorkerInitError::Fatal(e));
                }
                if let Some(e) = corrupt {
                    return Err(WorkerInitError::WarmRootCorrupt(e));
                }
                Ok(out)
            };

        let spawn_cold_publisher =
            |cache_parent: PathBuf, cache_key: String| -> Result<WorkerHandle> {
                let exe_ref = &exe;
                let mask = edge_node_mask.clone();
                let pin = pin_for(0);
                let ws = warm_sig_ref.map(str::to_string);
                std::thread::scope(|s| {
                    s.spawn(move || {
                        WorkerHandle::spawn_and_init(
                            exe_ref,
                            worker_config,
                            root_until_ns,
                            ws,
                            pin,
                            edge_buckets,
                            mask,
                            None,
                            Some((cache_parent, cache_key)),
                        )
                    })
                    .join()
                    .expect("explore pool worker-0 init thread panicked")
                })
                .map_err(WorkerInitError::into_anyhow)
            };

        let (workers, warm_cache_hit) = if let Some((cache_parent, cache_key, is_persistent)) =
            cache_plan
        {
            ensure_private_dir(&cache_parent)?;
            let lock_path = cache_parent.join(format!("{cache_key}.lock"));
            let open_lock = || -> Result<std::fs::File> {
                std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(&lock_path)
                    .with_context(|| format!("opening warm-root lock {}", lock_path.display()))
            };
            let entry_dir = cache_parent.join(&cache_key);

            // Phase 1: shared reader fast-path. Concurrent pools restore from
            // the same cache key in parallel while blocking any concurrent
            // recovery/removal of `entry_dir` (#3003).
            let mut failed_inode: Option<(u64, u64)> = None;
            let reader_hit = {
                let shared_guard = open_lock()?;
                shared_guard
                    .lock_shared()
                    .with_context(|| format!("locking warm-root {}", lock_path.display()))?;
                if warm_root_entry_looks_ready(&entry_dir) {
                    let seen_inode = dir_inode(&entry_dir);
                    match spawn_parallel(0..count, Some((entry_dir.clone(), cache_key.clone()))) {
                        Ok(ws) => Some(ws),
                        Err(WorkerInitError::WarmRootCorrupt(_)) => {
                            failed_inode = seen_inode;
                            None
                        }
                        Err(WorkerInitError::Fatal(e)) => return Err(e),
                    }
                } else {
                    None
                }
            };

            if let Some(ws) = reader_hit {
                (ws, is_persistent)
            } else {
                // Phase 2: exclusive writer / recovery path. Re-check after
                // acquiring the exclusive lock in case a concurrent pool just
                // published or repaired this key while we waited (#3003).
                enum Phase2 {
                    Replaced(Vec<WorkerHandle>),
                    Booted(WorkerHandle),
                }
                let phase2 = {
                    let excl_guard = open_lock()?;
                    excl_guard.lock().with_context(|| {
                        format!("exclusively locking warm-root {}", lock_path.display())
                    })?;
                    let replacement_ready = warm_root_entry_looks_ready(&entry_dir)
                        && (failed_inode.is_none() || dir_inode(&entry_dir) != failed_inode);
                    let replaced_ws = if replacement_ready {
                        match spawn_parallel(
                            0..count,
                            Some((entry_dir.clone(), cache_key.clone())),
                        ) {
                            Ok(ws) => Some(ws),
                            Err(WorkerInitError::WarmRootCorrupt(_)) => None,
                            Err(WorkerInitError::Fatal(e)) => return Err(e),
                        }
                    } else {
                        None
                    };
                    if let Some(ws) = replaced_ws {
                        Phase2::Replaced(ws)
                    } else {
                        // Remove any incomplete or corrupt directory under the
                        // exclusive lock so atomic rename succeeds cleanly.
                        if entry_dir.exists() {
                            let _ = std::fs::remove_dir_all(&entry_dir);
                        }
                        Phase2::Booted(spawn_cold_publisher(
                            cache_parent.clone(),
                            cache_key.clone(),
                        )?)
                    }
                };
                match phase2 {
                    Phase2::Replaced(ws) => (ws, is_persistent),
                    Phase2::Booted(w0) => {
                        let mut ws = Vec::with_capacity(count);
                        ws.push(w0);
                        if count > 1 {
                            let shared_guard = open_lock()?;
                            shared_guard.lock_shared().with_context(|| {
                                format!("re-locking warm-root {}", lock_path.display())
                            })?;
                            let rest_spec = warm_root_entry_looks_ready(&entry_dir)
                                .then(|| (entry_dir.clone(), cache_key.clone()));
                            ws.extend(
                                spawn_parallel(1..count, rest_spec)
                                    .map_err(WorkerInitError::into_anyhow)?,
                            );
                        }
                        (ws, false)
                    }
                }
            }
        } else {
            (
                spawn_parallel(0..count, None).map_err(WorkerInitError::into_anyhow)?,
                false,
            )
        };

        Ok(Self {
            workers,
            node_count: base_config.nodes.len(),
            warm_cache_hit,
            _ephemeral_dir: ephemeral_dir,
        })
    }

    /// True when this pool restored its workers from a pre-existing persistent
    /// warm-root cache entry under `$REWIND_HOME/cache/warm-roots`.
    pub fn warm_cache_hit(&self) -> bool {
        self.warm_cache_hit
    }

    /// Number of live warm worker processes in this pool.
    pub fn worker_count(&self) -> usize {
        self.workers.len()
    }

    /// Average cold-boot-to-root-checkpoint time across workers (ms).
    pub fn avg_boot_ms(&self) -> f64 {
        if self.workers.is_empty() {
            return 0.0;
        }
        self.workers.iter().map(|w| w.boot_ms).sum::<u64>() as f64 / self.workers.len() as f64
    }

    /// The root checkpoint's cluster virtual time.
    pub fn root_ns(&self) -> u64 {
        self.workers.first().map_or(0, |w| w.root_ns)
    }

    /// Runs `branches`, each a branch of the root, across every worker, and
    /// stops dispatching once one ends with `passed == stop_on_passed`.
    pub fn run_branches(
        &mut self,
        branches: &[BranchConfig],
        wall_timeout: Option<Duration>,
        stop_on_passed: Option<bool>,
        mut on_outcome: impl FnMut(&BranchOutcome),
    ) -> Result<Vec<BranchOutcome>> {
        let root_ns = self.root_ns();
        let next_idx = AtomicUsize::new(0);
        let stop_flag = AtomicBool::new(false);
        let (tx, rx) = mpsc::channel::<Result<BranchOutcome>>();
        let timeout_ms = wall_timeout.map(|d| d.as_millis() as u64);
        let mut outcomes = Vec::with_capacity(branches.len());
        let mut first_err: Option<anyhow::Error> = None;
        std::thread::scope(|s| {
            for worker in &mut self.workers {
                let tx = tx.clone();
                let (next_ref, stop_ref) = (&next_idx, &stop_flag);
                s.spawn(move || {
                    while !stop_ref.load(Ordering::Acquire) {
                        let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                        let Some(b) = branches.get(idx) else {
                            break;
                        };
                        let lineage = vec![LineageStep {
                            from_ns: root_ns,
                            seed: b.seed,
                            schedule: b.schedule,
                            buggify: b.buggify_enabled,
                            nemesis: b.nemesis.is_some(),
                            force_buggify: b.force_buggify.clone(),
                            faults: Vec::new(),
                            delayed_faults: Vec::new(),
                        }];
                        let res = worker
                            .run(&[(root_ns, b.clone())], None, false, timeout_ms)
                            .map(|r| match r {
                                Ok(r) => r.outcome,
                                Err(e) => BranchOutcome::errored(lineage, e),
                            });
                        match &res {
                            Ok(o) if stop_on_passed == Some(o.passed) => {
                                stop_ref.store(true, Ordering::Release)
                            }
                            Err(_) => stop_ref.store(true, Ordering::Release),
                            _ => {}
                        }
                        if tx.send(res).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(tx);
            for msg in rx {
                match msg {
                    Ok(o) => {
                        on_outcome(&o);
                        outcomes.push(o);
                    }
                    Err(e) => {
                        first_err.get_or_insert(e);
                        stop_flag.store(true, Ordering::Release);
                    }
                }
            }
        });
        match first_err {
            Some(e) => Err(e),
            None => Ok(outcomes),
        }
    }

    /// Runs a flat or coverage-guided search (see the module's docs) over
    /// every worker, sharing one virgin map and corpus.
    pub fn search(
        &mut self,
        cfg: &SearchConfig,
        mut on_outcome: impl FnMut(&BranchOutcome),
    ) -> Result<SearchResult> {
        let first_wave = self.workers.len();
        let search_state = Search::new(cfg, self.root_ns(), first_wave, self.node_count);
        let budget_deadline_mono_ns = cfg.time_budget.map(|b| {
            rewind_vmm::monotonic_now_ns()
                .saturating_add(b.as_nanos().min(u128::from(u64::MAX)) as u64)
        });
        let wall_timeout_ms = cfg.wall_timeout.map(|d| (d.as_millis() as u64).max(1));
        let search = Mutex::new(search_state);
        let sample_ns = match cfg.mode {
            ExploreMode::Guided => cfg.sample_ns,
            ExploreMode::Flat => None,
        };
        let (tx, rx) = mpsc::channel::<Result<BranchOutcome>>();
        let mut first_err: Option<anyhow::Error> = None;
        std::thread::scope(|s| {
            for (wid, worker) in self.workers.iter_mut().enumerate() {
                let tx = tx.clone();
                let search = &search;
                s.spawn(move || {
                    let mut burst: Option<Burst> = None;
                    loop {
                        let (job, steps, sancov_seen) = {
                            let mut st = search.lock().expect("explore search lock");
                            if budget_deadline_mono_ns
                                .is_some_and(|dl| rewind_vmm::monotonic_now_ns() >= dl)
                            {
                                break;
                            }
                            let Some(job) = st.next_job_in_burst(wid, &mut burst, FORK_BURST)
                            else {
                                break;
                            };
                            let steps = st.steps(&job.lineage);
                            let sancov_seen = st.sancov.sancov_modules > 0;
                            (job, steps, sancov_seen)
                        };
                        if budget_deadline_mono_ns
                            .is_some_and(|dl| rewind_vmm::monotonic_now_ns() >= dl)
                        {
                            break;
                        }
                        let mut run_out = worker.run_with_budget(
                            &steps,
                            sample_ns,
                            sancov_seen,
                            wall_timeout_ms,
                            budget_deadline_mono_ns,
                            None,
                        );
                        // A trial interrupted because the overall `time_budget`
                        // elapsed (not the per-branch `wall_timeout`) should
                        // not record a synthetic `TimedOut` failure, but must
                        // still preserve any independent guest failure (failed
                        // assertion or nonzero exit) observed before the cutoff.
                        let mut stop_after_budget = false;
                        if let Ok(Ok(ref mut r)) = run_out
                            && r.outcome.budget_cutoff
                        {
                            stop_after_budget = true;
                            if discard_budget_only_timeout(&mut r.outcome) {
                                break;
                            }
                        }
                        let res = run_out.map(|r| {
                            let mut st = search.lock().expect("explore search lock");
                            match r {
                                Ok(r) => st.take(job, r),
                                Err(e) => st.take_error(job, e),
                            }
                        });
                        let failed = res.is_err();
                        if tx.send(res).is_err() || failed || stop_after_budget {
                            break;
                        }
                    }
                });
            }
            drop(tx);
            for msg in rx {
                match msg {
                    Ok(o) => on_outcome(&o),
                    Err(e) => {
                        let mut st = search.lock().expect("explore search lock");
                        st.failed = true;
                        st.dispatched = usize::MAX;
                        first_err.get_or_insert(e);
                    }
                }
            }
        });
        if let Some(e) = first_err {
            return Err(e);
        }
        Ok(search
            .into_inner()
            .map_err(|_| anyhow!("explore search lock poisoned"))?
            .finish())
    }

    /// Evaluates a batch of candidate multi-step lineages across the warm worker
    /// pool, returning completed outcomes in input order alongside any worker
    /// transport error so surviving workers' verified reductions are kept (#1593).
    fn run_lineages(
        &mut self,
        lineages: &[Vec<LineageStep>],
        template: &BranchConfig,
        wall_timeout: Option<Duration>,
    ) -> BatchEval {
        if lineages.is_empty() {
            return BatchEval {
                outcomes: Vec::new(),
                transport_error: None,
            };
        }
        let next_idx = AtomicUsize::new(0);
        let stop_flag = AtomicBool::new(false);
        let (tx, rx) = mpsc::channel::<Result<(usize, BranchOutcome)>>();
        let timeout_ms = wall_timeout.map(|d| d.as_millis() as u64);
        let mut results: Vec<Option<BranchOutcome>> = vec![None; lineages.len()];
        let mut first_err: Option<anyhow::Error> = None;
        std::thread::scope(|s| {
            for worker in &mut self.workers {
                let tx = tx.clone();
                let (next_ref, stop_ref) = (&next_idx, &stop_flag);
                s.spawn(move || {
                    while !stop_ref.load(Ordering::Acquire) {
                        let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                        let Some(lineage) = lineages.get(idx) else {
                            break;
                        };
                        let steps: Vec<(u64, BranchConfig)> = lineage
                            .iter()
                            .map(|st| (st.from_ns, lineage_step_branch(template, st)))
                            .collect();
                        let res = worker
                            .run(&steps, None, false, timeout_ms)
                            .map(|r| {
                                let mut outcome = match r {
                                    Ok(r) => r.outcome,
                                    Err(e) => BranchOutcome::errored(lineage.clone(), e),
                                };
                                outcome.lineage = lineage.clone();
                                outcome.depth = lineage.len().saturating_sub(1);
                                (idx, outcome)
                            });
                        if res.is_err() {
                            stop_ref.store(true, Ordering::Release);
                        }
                        if tx.send(res).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(tx);
            for msg in rx {
                match msg {
                    Ok((idx, o)) => results[idx] = Some(o),
                    Err(e) => {
                        first_err.get_or_insert(e);
                        stop_flag.store(true, Ordering::Release);
                    }
                }
            }
        });
        if first_err.is_none()
            && let Some(idx) = results.iter().position(Option::is_none)
        {
            first_err = Some(anyhow!("missing lineage result for candidate {idx}"));
        }
        BatchEval {
            outcomes: results,
            transport_error: first_err.map(|e| e.to_string()),
        }
    }

    /// Replays a single lineage on worker 0 while capturing post-fork probe,
    /// edge, network, and console traces starting at `fork_at_ns`.
    fn run_traced_lineage(
        &mut self,
        lineage: &[LineageStep],
        fork_at_ns: u64,
        template: &BranchConfig,
        wall_timeout: Option<Duration>,
    ) -> Result<std::result::Result<RunResult, String>> {
        let steps: Vec<(u64, BranchConfig)> = lineage
            .iter()
            .map(|st| (st.from_ns, lineage_step_branch(template, st)))
            .collect();
        let timeout_ms = wall_timeout.map(|d| d.as_millis() as u64);
        let worker = self
            .workers
            .first_mut()
            .context("explore pool has no workers")?;
        let mut res = worker.run_with_trace(&steps, None, false, timeout_ms, Some(fork_at_ns))?;
        if let Ok(run) = &mut res {
            run.outcome.lineage = lineage.to_vec();
            run.outcome.depth = lineage.len().saturating_sub(1);
        }
        Ok(res)
    }

    /// Minimizes `fail` on the warm worker pool using delta debugging over
    /// `LineageStep`s, immediate/delayed faults, forced BUGGIFY sites, and step
    /// flags while verifying exact failure equivalence. Preserves verified
    /// progress if a worker exits mid-minimization (#1582).
    fn minimize_failure(
        &mut self,
        fail: &BranchOutcome,
        template: &BranchConfig,
        wall_timeout: Option<Duration>,
        max_trials: usize,
    ) -> MinimizeSummary {
        let root_ns = self.root_ns();
        let mut summary = minimize_lineage_with(root_ns, fail, max_trials, &mut |batch| {
            self.run_lineages(batch, template, wall_timeout)
        });
        if summary.error.is_none()
            && summary.trials < max_trials
            && let Some(first_nem_ns) = summary
                .outcome
                .lineage
                .iter()
                .find(|s| s.nemesis)
                .map(|s| s.from_ns)
        {
            match self.run_traced_lineage(
                &summary.outcome.lineage,
                first_nem_ns,
                template,
                wall_timeout,
            ) {
                Ok(Ok(traced)) => {
                    let nemesis_faults = traced
                        .trace
                        .map(|t| t.nemesis_faults)
                        .unwrap_or_default();
                    summary = try_materialize_and_minimize_nemesis(
                        root_ns,
                        fail,
                        summary,
                        &nemesis_faults,
                        max_trials,
                        &mut |batch| self.run_lineages(batch, template, wall_timeout),
                    );
                }
                Ok(Err(run_err)) => {
                    summary.error_trials += 1;
                    summary.incomplete = true;
                    summary.error = Some(run_err);
                }
                Err(err) => {
                    summary.error_trials += 1;
                    summary.incomplete = true;
                    summary.error = Some(err.to_string());
                }
            }
        }
        summary
    }

    /// Finds the closest passing parent/counterfactual/sibling for `fail`,
    /// replays both runs from their shared fork timestamp `fork_at_ns` on the
    /// warm worker pool, and computes their earliest probe/network/log
    /// divergence.
    fn diff_failure_divergence(
        &mut self,
        fail: &BranchOutcome,
        outcomes: &[BranchOutcome],
        node_names: &[String],
        template: &BranchConfig,
        wall_timeout: Option<Duration>,
    ) -> Result<Option<DivergenceDiff>> {
        if fail.lineage.is_empty() {
            return Ok(None);
        }
        let root_ns = self.root_ns();
        let candidates = select_passing_sibling_candidates(&fail.lineage, outcomes, root_ns);
        for (passing_lineage, fork_at_ns) in candidates {
            let Ok(pass_run) =
                self.run_traced_lineage(&passing_lineage, fork_at_ns, template, wall_timeout)?
            else {
                continue;
            };
            if !pass_run.outcome.passed {
                continue;
            }
            let Ok(fail_run) =
                self.run_traced_lineage(&fail.lineage, fork_at_ns, template, wall_timeout)?
            else {
                continue;
            };
            if !outcome_matches_failure(&fail_run.outcome, fail) {
                continue;
            }
            let (Some(pass_trace), Some(fail_trace)) = (pass_run.trace, fail_run.trace) else {
                continue;
            };
            return Ok(Some(compute_divergence_diff(
                fork_at_ns,
                node_names,
                passing_lineage,
                &pass_trace,
                &fail_trace,
            )));
        }
        Ok(None)
    }
}

/// Default cap on candidate replays during automatic failure minimization.
const MAX_MINIMIZE_TRIALS: usize = 64;

/// Current schema version for exported [`MinimizedReproducer`] JSON artifacts.
pub const MINIMIZED_REPRODUCER_VERSION: u32 = 1;

fn default_true() -> bool {
    true
}

fn default_reproducer_version() -> u32 {
    MINIMIZED_REPRODUCER_VERSION
}

/// Earliest coverage probe crossing where passing and failing sibling runs
/// diverged after their shared fork checkpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeDivergence {
    pub at_ns: u64,
    pub node: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passing: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failing: Option<String>,
}

/// Earliest switch network or fault event where passing and failing sibling
/// runs diverged after their shared fork checkpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetDivergence {
    pub at_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passing: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failing: Option<String>,
}

/// Earliest console/kmsg log line where passing and failing sibling runs
/// diverged after their shared fork checkpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogDivergence {
    #[serde(default)]
    pub at_ns: u64,
    pub node: String,
    pub line_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passing: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failing: Option<String>,
}

/// Side-by-side divergence summary between the minimized failing run and its
/// closest passing parent/sibling from their shared fork checkpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DivergenceDiff {
    pub fork_at_ns: u64,
    pub passing_lineage: Vec<LineageStep>,
    /// Whether both traced runs actually reached `fork_at_ns` before ending.
    #[serde(default = "default_true")]
    pub boundary_reached: bool,
    /// Whether any captured trace stream hit its capacity cap or truncated a
    /// log line, so an empty stream diff may not prove full post-fork identity.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trace_truncated: bool,
    /// Names of truncated trace streams (e.g. `"network"`, `"log"`, `"log_line"`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub truncated_streams: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earliest_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earliest_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_probe: Option<ProbeDivergence>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failing_only_probes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passing_only_probes: Vec<String>,
    #[serde(default)]
    pub divergent_edges: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_net_event: Option<NetDivergence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_log: Option<LogDivergence>,
}

/// Summary of automatic failure minimization and divergence diffing attached to
/// [`ExploreReport`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MinimizedFailure {
    pub original_steps: usize,
    pub minimized_steps: usize,
    pub original_mutations: usize,
    pub minimized_mutations: usize,
    /// Number of concrete nemesis-fired faults materialized into explicit
    /// `faults`/`delayed_faults` before delta-debugging (0 if nemesis was not
    /// materialized).
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub nemesis_materialized_faults: usize,
    pub trials: usize,
    /// Candidate replays during minimization that ended with a worker error
    /// rather than a clean pass/fail verdict.
    #[serde(default)]
    pub error_trials: usize,
    /// `true` when minimization did not finish exhaustively because either the
    /// trial budget was exhausted, a trial errored, or the worker pool failed.
    #[serde(default)]
    pub incomplete: bool,
    /// Worker/pool transport error encountered during minimization or
    /// divergence diffing, if any; verified reductions up to that point are
    /// preserved (#1582).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub elapsed_ms: u64,
    pub outcome: BranchOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub divergence: Option<DivergenceDiff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reproducer_path: Option<String>,
}

/// Immutable per-node input image identities captured from the prepared cluster
/// manifest when exporting a [`MinimizedReproducer`] so replay fails closed if
/// referenced root directories, Nix packages, or disk images changed (#1570).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReproducerNodeInput {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_image_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_image_hash: Option<String>,
}

impl ReproducerNodeInput {
    fn from_manifest(manifest: &rewind_trace::cluster::ClusterManifest) -> Vec<Self> {
        manifest
            .nodes
            .iter()
            .map(|n| Self {
                name: n.name.clone(),
                root_image: n.spec.image.as_ref().map(|p| p.display().to_string()),
                root_image_hash: n.spec.image_hash.clone(),
                disk_image: n.disk_image.as_ref().map(|p| p.display().to_string()),
                disk_image_hash: n.disk_image_hash.clone(),
            })
            .collect()
    }
}

/// Standalone JSON reproducer artifact exported when `minimize_out` is set.
/// Carries the full parsed [`ClusterSpecFile`], resolved guest `epoch`,
/// pinned input image hashes (`base_cluster_id` and `node_inputs`), effective
/// `wall_timeout_ms`, machine overrides, branch template overrides (jitter,
/// links, nemesis, disk faults), and minimized lineage so
/// [`replay_minimized_reproducer`] can reconstruct and validate the failure
/// from the artifact alone (#1551, #1569, #1570, #1571).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MinimizedReproducer {
    #[serde(default = "default_reproducer_version")]
    pub format_version: u32,
    pub name: String,
    pub spec: ClusterSpecFile,
    pub spec_dir: String,
    pub spec_source: String,
    pub warm_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm_until_signal: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub quiesce_ms: u64,
    pub root_ns: u64,
    pub seed: u64,
    /// Exact resolved guest boot epoch (seconds since Unix epoch) used to
    /// prepare the warm root, so replaying on a later UTC day produces the
    /// identical guest clock (#1569).
    pub epoch: u64,
    #[serde(default)]
    pub cpu: CpuModel,
    #[serde(default)]
    pub clock: ClockSource,
    #[serde(default)]
    pub mem_mib_override: Option<u64>,
    #[serde(default)]
    pub cores_override: Option<u32>,
    #[serde(default)]
    pub max_virtual_ms_override: Option<u64>,
    /// Effective per-run host wall timeout (ms) used during exploration so
    /// `TimedOut` failures keep their deadline on replay (#1571).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_timeout_ms: Option<u64>,
    /// Base prepared cluster ID hashing every resolved node spec, image,
    /// kernel, initrd, and network setting (#1570).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_cluster_id: String,
    /// Per-node prepared image paths and BLAKE3 hashes for fail-closed input
    /// verification on replay (#1570).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub node_inputs: Vec<ReproducerNodeInput>,
    pub branch_template: BranchConfig,
    pub lineage: Vec<LineageStep>,
    pub stop: ClusterStop,
    pub failure_reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub divergence: Option<DivergenceDiff>,
}

impl MinimizedReproducer {
    /// Single authority validating schema version and required immutable replay
    /// identity fields on both load and replay (#1584).
    pub fn validate(&self) -> Result<()> {
        if self.format_version != MINIMIZED_REPRODUCER_VERSION {
            bail!(
                "unsupported minimized reproducer format_version {} (expected {})",
                self.format_version,
                MINIMIZED_REPRODUCER_VERSION
            );
        }
        if self.base_cluster_id.trim().is_empty() {
            bail!("minimized reproducer is missing required base_cluster_id");
        }
        if self.node_inputs.len() != self.spec.nodes.len() {
            bail!(
                "minimized reproducer node_inputs count ({}) does not match spec.nodes ({})",
                self.node_inputs.len(),
                self.spec.nodes.len()
            );
        }
        for (spec_node, inp) in self.spec.nodes.iter().zip(&self.node_inputs) {
            if inp.name != spec_node.name {
                bail!(
                    "minimized reproducer node_inputs name mismatch: expected {:?}, got {:?}",
                    spec_node.name,
                    inp.name
                );
            }
            let needs_root_image = spec_node.root.is_some()
                || !spec_node.packages.is_empty()
                || !self.spec.packages.is_empty();
            if needs_root_image && inp.root_image_hash.is_none() {
                bail!(
                    "minimized reproducer missing required root_image_hash for node {:?}",
                    spec_node.name
                );
            }
            if spec_node.disk_image.is_some() && inp.disk_image_hash.is_none() {
                bail!(
                    "minimized reproducer missing required disk_image_hash for node {:?}",
                    spec_node.name
                );
            }
        }
        Ok(())
    }

    /// Loads and validates a [`MinimizedReproducer`] JSON file from disk.
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("reading minimized reproducer {}", path.display()))?;
        let repro: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("decoding minimized reproducer {}", path.display()))?;
        repro.validate()?;
        Ok(repro)
    }
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

/// Configures a deterministic final quiet/recovery tail of `quiesce_ms` at the
/// end of `cfg.max_virtual_ns`: returns `Some(quiesce_at_ns)` (to set as
/// `fault_window.end`) and appends explicit heal, unclog, resume, restart, and
/// baseline clock-drift restoration faults at `quiesce_at_ns`.
fn apply_quiesce_faults(
    cfg: &mut ClusterConfig,
    root_until_ns: u64,
    quiesce_ms: u64,
) -> Result<Option<u64>> {
    if quiesce_ms == 0 {
        return Ok(None);
    }
    let Some(max_ns) = cfg.max_virtual_ns else {
        bail!("quiesce_ms ({quiesce_ms}ms) requires max_virtual_ms to be set on the cluster");
    };
    let quiesce_ns = quiesce_ms.saturating_mul(1_000_000);
    if max_ns <= root_until_ns.saturating_add(quiesce_ns) {
        bail!(
            "quiesce_ms ({quiesce_ms}ms) + warm_ms ({}ms) must be less than max_virtual_ms ({}ms)",
            root_until_ns / 1_000_000,
            max_ns / 1_000_000
        );
    }
    let quiesce_at_ns = max_ns - quiesce_ns;
    let push = |faults: &mut Vec<rewind_vmm::net::ScheduledFault>, kind: FaultKind| {
        faults.push(rewind_vmm::net::ScheduledFault {
            at_ns: quiesce_at_ns,
            at_step: None,
            kind,
        });
    };
    push(&mut cfg.network.faults, FaultKind::SetNemesis { enabled: false });
    push(&mut cfg.network.faults, FaultKind::Heal);
    push(&mut cfg.network.faults, FaultKind::UnclogAll);
    for (idx, node) in cfg.nodes.iter().enumerate() {
        if node.role == NodeRole::Driver {
            continue;
        }
        push(&mut cfg.network.faults, FaultKind::Resume { node: idx });
        push(&mut cfg.network.faults, FaultKind::Restart { node: idx });
        push(
            &mut cfg.network.faults,
            FaultKind::SetClockDrift {
                node: idx,
                drift_ppm: node.clock_drift_ppm,
            },
        );
    }
    cfg.network.faults.sort_by_key(|f| f.at_ns);
    Ok(Some(quiesce_at_ns))
}

/// Replays a standalone [`MinimizedReproducer`] from its embedded cluster
/// specification, resolved epoch, pinned input hashes, effective timeout,
/// machine/branch configuration, and lineage steps, returning the observed
/// [`BranchOutcome`]. Fails closed if required identity fields are missing or
/// any referenced input image or cluster identity changed since export
/// (#1569, #1570, #1571, #1584).
pub fn replay_minimized_reproducer(
    home: &Home,
    guest: &Guest,
    repro: &MinimizedReproducer,
    wall_timeout: Option<Duration>,
) -> Result<BranchOutcome> {
    repro.validate()?;
    let effective_timeout =
        wall_timeout.or_else(|| repro.wall_timeout_ms.map(Duration::from_millis));
    let run_opts = ClusterRunOptions {
        seed: repro.seed,
        schedule: 0,
        epoch: Some(repro.epoch),
        cpu: repro.cpu,
        clock: repro.clock,
        mem_mib_override: repro.mem_mib_override,
        cores_override: repro.cores_override,
        max_virtual_ms_override: repro.max_virtual_ms_override,
        nemesis_enabled: false,
        buggify_enabled: false,
        keyframes: Keyframes::Skip,
        echo: false,
        wall_timeout: effective_timeout,
        ..ClusterRunOptions::default()
    };
    let spec_dir = Path::new(&repro.spec_dir);
    let mut spec_to_prepare = repro.spec.clone();
    // If an original source root directory or disk_image path was removed
    // after export but its prepared image file recorded in `node_inputs` still
    // exists on disk, fall back to the prepared image and still verify its
    // exact BLAKE3 hash below (#1570).
    for (node_spec, expected) in spec_to_prepare.nodes.iter_mut().zip(&repro.node_inputs) {
        if let Some(raw_root) = &node_spec.root
            && node_spec.packages.is_empty()
            && spec_to_prepare.packages.is_empty()
        {
            let resolved = if raw_root.is_absolute() {
                raw_root.clone()
            } else {
                spec_dir.join(raw_root)
            };
            if !resolved.exists()
                && let Some(pinned_img) = &expected.root_image
                && Path::new(pinned_img).is_file()
            {
                node_spec.root = Some(PathBuf::from(pinned_img));
            }
        }
        if let Some(raw_disk) = &node_spec.disk_image {
            let resolved = if raw_disk.is_absolute() {
                raw_disk.clone()
            } else {
                spec_dir.join(raw_disk)
            };
            if !resolved.is_file()
                && let Some(pinned_disk) = &expected.disk_image
                && Path::new(pinned_disk).is_file()
            {
                node_spec.disk_image = Some(PathBuf::from(pinned_disk));
            }
        }
    }
    let template = PreparedClusterTemplate::prepare(
        home,
        guest,
        &spec_to_prepare,
        spec_dir,
        &repro.spec_source,
        &run_opts,
    )?;
    let actual_nodes = &template.base_manifest().nodes;
    for (actual, expected) in actual_nodes.iter().zip(&repro.node_inputs) {
        if actual.spec.image_hash != expected.root_image_hash {
            bail!(
                "reproducer root image hash mismatch for node {:?}: expected {:?}, got {:?}",
                actual.name,
                expected.root_image_hash,
                actual.spec.image_hash
            );
        }
        if actual.disk_image_hash != expected.disk_image_hash {
            bail!(
                "reproducer disk image hash mismatch for node {:?}: expected {:?}, got {:?}",
                actual.name,
                expected.disk_image_hash,
                actual.disk_image_hash
            );
        }
    }
    if template.base_id().as_str() != repro.base_cluster_id {
        bail!(
            "reproducer base_cluster_id mismatch: expected {}, prepared {} (inputs or guest kernel/initrd changed since export)",
            repro.base_cluster_id,
            template.base_id().as_str()
        );
    }
    let mut base_cfg =
        template.materialize_config(repro.seed, 0, 0..u64::MAX, false, false, false);
    let (boot_until_ns, quiesce_at_ns) = if repro.warm_until_signal.is_some() {
        let q = apply_quiesce_faults(&mut base_cfg, 0, repro.quiesce_ms)?;
        (q.unwrap_or(0), q)
    } else {
        let root_until_ns = repro.warm_ms.saturating_mul(1_000_000);
        let q = apply_quiesce_faults(&mut base_cfg, root_until_ns, repro.quiesce_ms)?;
        (root_until_ns, q)
    };
    let (mut warm, _root_step) = WarmCluster::boot(
        base_cfg,
        boot_until_ns,
        repro.warm_until_signal.as_deref(),
        EdgeBuckets::default(),
        Vec::new(),
        None,
        None,
    )?;
    if let Some(q) = quiesce_at_ns
        && warm.root_ns >= q
    {
        bail!(
            "warm signal {:?} fired at {}ms, at or after quiesce start {}ms",
            repro.warm_until_signal.as_deref().unwrap_or(""),
            warm.root_ns / 1_000_000,
            q / 1_000_000
        );
    }
    let raw_steps: Vec<(u64, String)> = repro
        .lineage
        .iter()
        .map(|st| {
            let b = lineage_step_branch(&repro.branch_template, st);
            Ok((st.from_ns, serde_json::to_string(&b)?))
        })
        .collect::<Result<_>>()?;
    let timeout_ms = effective_timeout.map(|d| d.as_millis() as u64);
    let mut run = warm.run(&raw_steps, None, false, timeout_ms, None, None)?;
    run.outcome.lineage = repro.lineage.clone();
    run.outcome.depth = repro.lineage.len().saturating_sub(1);
    Ok(run.outcome)
}

/// Completed outcomes and optional worker transport error from evaluating one
/// minimization candidate batch (#1593).
struct BatchEval {
    outcomes: Vec<Option<BranchOutcome>>,
    transport_error: Option<String>,
}

/// Internal result of [`minimize_lineage_with`], keeping trial, error, and
/// completeness accounting together.
#[derive(Clone, Debug)]
struct MinimizeSummary {
    outcome: BranchOutcome,
    nemesis_materialized_faults: usize,
    trials: usize,
    error_trials: usize,
    incomplete: bool,
    error: Option<String>,
}

/// Replaces every `nemesis: true` step in `lineage` with `nemesis: false` and
/// explicit `faults` / `delayed_faults` drawn from the exact concrete faults
/// that stochastic nemesis ticks fired during the failing run.
fn materialize_nemesis_lineage(
    lineage: &[LineageStep],
    nemesis_faults: &[(u64, BranchFault)],
) -> Option<(Vec<LineageStep>, usize)> {
    if !lineage.iter().any(|s| s.nemesis) || nemesis_faults.is_empty() {
        return None;
    }
    let mut out = lineage.to_vec();
    let mut injected = 0usize;
    for i in 0..out.len() {
        if !out[i].nemesis {
            continue;
        }
        let start_ns = out[i].from_ns;
        let end_ns = out.get(i + 1).map_or(u64::MAX, |s| s.from_ns);
        out[i].nemesis = false;
        for (at_ns, fault) in nemesis_faults {
            if *at_ns < start_ns || *at_ns >= end_ns {
                continue;
            }
            if *at_ns == start_ns {
                out[i].faults.push(fault.clone());
            } else {
                out[i]
                    .delayed_faults
                    .push((*at_ns - start_ns, fault.clone()));
            }
            injected += 1;
        }
        out[i].delayed_faults.sort_by_key(|(delay, _)| *delay);
    }
    if injected == 0 {
        return None;
    }
    Some((out, injected))
}

/// Attempts to replace an opaque `nemesis: true` failing lineage with the exact
/// concrete faults fired by nemesis ticks, verifies reproduction, and runs a
/// second minimization pass (using `ddmin` chunk splitting) over the remaining
/// trial budget to isolate the minimal concrete fault subset.
fn try_materialize_and_minimize_nemesis(
    root_ns: u64,
    fail: &BranchOutcome,
    mut summary: MinimizeSummary,
    nemesis_faults: &[(u64, BranchFault)],
    max_trials: usize,
    eval_batch: &mut impl FnMut(&[Vec<LineageStep>]) -> BatchEval,
) -> MinimizeSummary {
    let Some((materialized, injected)) =
        materialize_nemesis_lineage(&summary.outcome.lineage, nemesis_faults)
    else {
        return summary;
    };
    if summary.trials >= max_trials {
        summary.incomplete = true;
        return summary;
    }
    let batch = eval_batch(std::slice::from_ref(&materialized));
    if let Some(err) = batch.transport_error {
        summary.error_trials += 1;
        summary.incomplete = true;
        summary.error = Some(err);
        return summary;
    }
    let Some(mut mat_out) = batch.outcomes.into_iter().next().flatten() else {
        return summary;
    };
    summary.trials += 1;
    if mat_out.error.is_some() {
        summary.error_trials += 1;
        summary.incomplete = true;
        return summary;
    }
    if !outcome_matches_failure(&mat_out, fail) {
        // Keep the verified pre-materialization reduction untouched.
        return summary;
    }
    mat_out.lineage = materialized;
    mat_out.depth = mat_out.lineage.len().saturating_sub(1);
    let remaining = max_trials.saturating_sub(summary.trials);
    let second = minimize_lineage_with(root_ns, &mat_out, remaining, eval_batch);
    MinimizeSummary {
        outcome: second.outcome,
        nemesis_materialized_faults: injected,
        trials: summary.trials + second.trials,
        error_trials: summary.error_trials + second.error_trials,
        incomplete: summary.incomplete || second.incomplete,
        error: second.error.or(summary.error),
    }
}

/// Strips volatile per-run step numbers (`step <N>: `) and dynamic SDK
/// assertion detail suffixes (`always "<id>" failed: <msg>` /
/// `unreachable "<id>" reached: <msg>`) from a formatted failure reason so
/// minimization (`ddmin`) and failure-signature deduplication treat the same
/// violated invariant on the same node as equivalent even when removing
/// irrelevant earlier faults shifts the failing guest step or detail text.
fn canonicalize_failure_reason(reason: &str) -> String {
    let (prefix, body) = if reason.starts_with("node ")
        && let Some(idx) = reason.find(": ")
    {
        (&reason[..idx + 2], &reason[idx + 2..])
    } else {
        ("", reason)
    };
    let normalized_parts: Vec<&str> = body
        .split("; ")
        .map(|part| {
            let without_step = if let Some(rest) = part.strip_prefix("step ")
                && let Some(colon) = rest.find(": ")
                && colon > 0
                && rest[..colon].bytes().all(|b| b.is_ascii_digit())
            {
                &rest[colon + 2..]
            } else {
                part
            };
            if let Some(after_prefix) = without_step.strip_prefix("always \"")
                && let Some(end) = after_prefix.find("\" failed")
            {
                &without_step[.."always \"".len() + end + "\" failed".len()]
            } else if let Some(after_prefix) = without_step.strip_prefix("unreachable \"")
                && let Some(end) = after_prefix.find("\" reached")
            {
                &without_step[.."unreachable \"".len() + end + "\" reached".len()]
            } else {
                without_step
            }
        })
        .collect();
    format!("{prefix}{}", normalized_parts.join("; "))
}

fn canonicalize_failure_reasons(reasons: &[String]) -> Vec<String> {
    reasons
        .iter()
        .map(|r| canonicalize_failure_reason(r))
        .collect()
}

/// Single authority for failure equivalence during minimization and
/// divergence diffing.
///
/// Compares canonicalized failure reasons (stripping volatile guest `step N:`
/// offsets and dynamic SDK assertion detail suffixes) so removing an irrelevant
/// earlier fault that shifts the failing step number still counts as
/// reproducing the same failure.
///
/// When `target.budget_cutoff` is set, the original trial observed real guest
/// failures (e.g. failed assertions) before the global search `time_budget`
/// interrupted it; an unconstrained rerun matches if it reproduces all of those
/// independent guest failures (ignoring any synthetic host wall-timeout reason
/// and regardless of whether the rerun completes or times out later).
fn outcome_matches_failure(candidate: &BranchOutcome, target: &BranchOutcome) -> bool {
    if !candidate.failed() || target.failure_reasons.is_empty() || candidate.failure_reasons.is_empty() {
        return false;
    }
    if target.budget_cutoff {
        return reasons_match_budget_cutoff(&candidate.failure_reasons, &target.failure_reasons);
    }
    candidate.stop == target.stop
        && canonicalize_failure_reasons(&candidate.failure_reasons)
            == canonicalize_failure_reasons(&target.failure_reasons)
}

fn reasons_match_budget_cutoff(candidate_reasons: &[String], target_reasons: &[String]) -> bool {
    let cand_guest: Vec<String> = candidate_reasons
        .iter()
        .filter(|r| r.as_str() != crate::cluster::CLUSTER_WALL_TIMEOUT_REASON)
        .map(|r| canonicalize_failure_reason(r))
        .collect();
    !cand_guest.is_empty()
        && target_reasons
            .iter()
            .all(|t| cand_guest.contains(&canonicalize_failure_reason(t)))
}

fn lineage_mutation_count(lineage: &[LineageStep]) -> usize {
    lineage
        .iter()
        .map(|s| {
            s.faults.len()
                + s.delayed_faults.len()
                + s.force_buggify.len()
                + usize::from(s.nemesis)
                + usize::from(s.buggify)
        })
        .sum()
}

/// Pure delta-debugging minimizer over a failing lineage. Strips redundant
/// `LineageStep`s (including collapsing to the empty unbranched warm root when
/// the failure reproduces without any branch step, #1581), immediate `faults`,
/// `delayed_faults`, `force_buggify` overrides, unnecessary `nemesis`/`buggify`
/// flags, and redundant pre-step baseline waits in a fixpoint loop until no
/// reduction succeeds (#1595). Preserves verified reductions from completed
/// candidates even if another worker fails in the same batch (#1582, #1593).
fn minimize_lineage_with(
    root_ns: u64,
    fail: &BranchOutcome,
    max_trials: usize,
    eval_batch: &mut impl FnMut(&[Vec<LineageStep>]) -> BatchEval,
) -> MinimizeSummary {
    let mut best_outcome = fail.clone();
    let mut best = fail.lineage.clone();
    if best.is_empty() {
        return MinimizeSummary {
            outcome: best_outcome,
            nemesis_materialized_faults: 0,
            trials: 0,
            error_trials: 0,
            incomplete: false,
            error: None,
        };
    }
    if max_trials == 0 {
        return MinimizeSummary {
            outcome: best_outcome,
            nemesis_materialized_faults: 0,
            trials: 0,
            error_trials: 0,
            incomplete: true,
            error: None,
        };
    }
    let mut trials = 0usize;
    let mut error_trials = 0usize;
    let mut budget_exhausted = false;
    let mut transport_error: Option<String> = None;

    let mut eval_winners = |cands: Vec<Vec<LineageStep>>,
                            trials: &mut usize,
                            error_trials: &mut usize,
                            budget_exhausted: &mut bool,
                            transport_error: &mut Option<String>|
     -> Vec<(usize, Vec<LineageStep>, BranchOutcome)> {
        if transport_error.is_some() || cands.is_empty() {
            return Vec::new();
        }
        let budget = max_trials.saturating_sub(*trials);
        if budget == 0 {
            *budget_exhausted = true;
            return Vec::new();
        }
        let mut to_run = cands;
        if to_run.len() > budget {
            *budget_exhausted = true;
            to_run.truncate(budget);
        }
        let batch = eval_batch(&to_run);
        let mut completed = 0usize;
        let mut winners = Vec::new();
        for (orig_idx, (cand, maybe_out)) in to_run.into_iter().zip(batch.outcomes).enumerate() {
            let Some(mut out) = maybe_out else {
                continue;
            };
            completed += 1;
            if out.error.is_some() {
                *error_trials += 1;
                continue;
            }
            if !outcome_matches_failure(&out, fail) {
                continue;
            }
            out.lineage = cand.clone();
            out.depth = cand.len().saturating_sub(1);
            winners.push((orig_idx, cand, out));
        }
        *trials += completed;
        if let Some(err) = batch.transport_error {
            *error_trials += 1;
            *transport_error = Some(err);
        }
        winners
    };

    let dedup_cands = |cands: Vec<Vec<LineageStep>>, best: &[LineageStep]| -> Vec<Vec<LineageStep>> {
        let mut all_unique: Vec<Vec<LineageStep>> = Vec::new();
        for c in cands {
            if c.as_slice() == best || all_unique.contains(&c) {
                continue;
            }
            all_unique.push(c);
        }
        all_unique
    };

    let accept_best = |winners: Vec<(usize, Vec<LineageStep>, BranchOutcome)>,
                       best: &mut Vec<LineageStep>,
                       best_outcome: &mut BranchOutcome,
                       transport_error: &Option<String>|
     -> bool {
        let picked = winners.into_iter().min_by_key(|(_, cand, _)| {
            (
                cand.len(),
                lineage_mutation_count(cand),
                cand.first().map_or(root_ns, |s| s.from_ns),
            )
        });
        if let Some((_, cand, out)) = picked {
            *best = cand;
            *best_outcome = out;
            return transport_error.is_none();
        }
        false
    };

    macro_rules! run_candidates {
        ($cands:expr) => {{
            if transport_error.is_some() {
                false
            } else {
                let unique = dedup_cands($cands, &best);
                let winners = eval_winners(
                    unique,
                    &mut trials,
                    &mut error_trials,
                    &mut budget_exhausted,
                    &mut transport_error,
                );
                accept_best(winners, &mut best, &mut best_outcome, &transport_error)
            }
        }};
    }

    // Fixpoint outer loop so simplifying a surviving step revisits step
    // deletion and earlier passes until convergence or budget cap (#1595).
    let mut tried_empty = false;
    loop {
        let round_start = best.clone();

        // Pass 1: drop redundant LineageSteps, including checking whether the
        // unbranched warm root (`Vec::new()`) already reproduces the failure (#1581).
        while !best.is_empty() && transport_error.is_none() {
            let mut cands = Vec::new();
            if !tried_empty {
                cands.push(Vec::new());
                tried_empty = true;
            }
            if best.len() > 1 {
                if let Some(last) = best.last() {
                    cands.push(vec![last.clone()]);
                    if last.from_ns > root_ns {
                        let mut at_root = last.clone();
                        at_root.from_ns = root_ns;
                        cands.push(vec![at_root]);
                    }
                }
                for i in 0..best.len() {
                    let mut reduced = best.clone();
                    reduced.remove(i);
                    cands.push(reduced);
                }
            }
            if !run_candidates!(cands) {
                break;
            }
        }

        // Pass 2a: coarse clear of entire faults / delayed_faults / force_buggify
        // vectors on each remaining step.
        while !best.is_empty() && transport_error.is_none() {
            let mut cands = Vec::new();
            for i in 0..best.len() {
                let s = &best[i];
                if !s.faults.is_empty() && !s.delayed_faults.is_empty() {
                    let mut c = best.clone();
                    c[i].faults.clear();
                    c[i].delayed_faults.clear();
                    c[i].force_buggify.clear();
                    cands.push(c);
                }
                if !s.faults.is_empty() {
                    let mut c = best.clone();
                    c[i].faults.clear();
                    cands.push(c);
                }
                if !s.delayed_faults.is_empty() {
                    let mut c = best.clone();
                    c[i].delayed_faults.clear();
                    cands.push(c);
                }
                if !s.force_buggify.is_empty() {
                    let mut c = best.clone();
                    c[i].force_buggify.clear();
                    cands.push(c);
                }
            }
            if !run_candidates!(cands) {
                break;
            }
        }

        // Pass 2a-ddmin: Zeller binary chunk delta-debugging for long
        // `delayed_faults` vectors (e.g. materialized nemesis traces with
        // 10..50 faults). Runs chunks first, then complements; when multiple
        // complements pass in one parallel batch, combines their removals in a
        // single union trial so shrinking N faults to a coupled k-fault trigger
        // takes O(k log N) trials.
        for i in 0..best.len() {
            let mut gran = 2usize;
            while transport_error.is_none()
                && i < best.len()
                && best[i].delayed_faults.len() >= 4
                && gran <= best[i].delayed_faults.len()
            {
                let len = best[i].delayed_faults.len();
                let ranges: Vec<(usize, usize)> = (0..gran)
                    .map(|k| (k * len / gran, (k + 1) * len / gran))
                    .filter(|(lo, hi)| hi > lo && hi - lo < len)
                    .collect();
                if ranges.is_empty() {
                    break;
                }
                // 1. Try keeping each chunk alone (fast halving).
                let chunk_cands: Vec<Vec<LineageStep>> = ranges
                    .iter()
                    .map(|&(lo, hi)| {
                        let mut c = best.clone();
                        c[i].delayed_faults = best[i].delayed_faults[lo..hi].to_vec();
                        c
                    })
                    .collect();
                if run_candidates!(chunk_cands) {
                    gran = 2;
                    continue;
                }
                if budget_exhausted || transport_error.is_some() {
                    break;
                }
                // 2. For gran > 2, try deleting each chunk (complements handle
                // coupled multi-fault triggers like Crash + Restart).
                if gran > 2 {
                    let comp_cands: Vec<Vec<LineageStep>> = ranges
                        .iter()
                        .map(|&(lo, hi)| {
                            let mut c = best.clone();
                            c[i].delayed_faults.drain(lo..hi);
                            c
                        })
                        .collect();
                    let winners = eval_winners(
                        comp_cands,
                        &mut trials,
                        &mut error_trials,
                        &mut budget_exhausted,
                        &mut transport_error,
                    );
                    if !winners.is_empty() {
                        let removable: Vec<(usize, usize)> =
                            winners.iter().map(|(idx, _, _)| ranges[*idx]).collect();
                        let single_pick = winners
                            .into_iter()
                            .min_by_key(|(_, cand, _)| cand[i].delayed_faults.len());
                        let mut union_accepted = false;
                        if removable.len() > 1 && transport_error.is_none() {
                            let mut union_cand = best.clone();
                            union_cand[i].delayed_faults = best[i]
                                .delayed_faults
                                .iter()
                                .enumerate()
                                .filter(|(idx, _)| {
                                    !removable.iter().any(|&(lo, hi)| *idx >= lo && *idx < hi)
                                })
                                .map(|(_, item)| item.clone())
                                .collect();
                            union_accepted = run_candidates!(vec![union_cand]);
                        }
                        if !union_accepted && let Some((_, cand, out)) = single_pick {
                            best = cand;
                            best_outcome = out;
                        }
                        gran = gran.saturating_sub(removable.len()).max(2);
                        continue;
                    }
                }
                if gran >= len {
                    break;
                }
                gran = gran.saturating_mul(2).min(len);
            }
        }

        // Pass 2b: fine element-wise removal for any remaining vector with > 1 item.
        while !best.is_empty() && transport_error.is_none() {
            let mut cands = Vec::new();
            for i in 0..best.len() {
                if best[i].faults.len() > 1 {
                    for j in 0..best[i].faults.len() {
                        let mut c = best.clone();
                        c[i].faults.remove(j);
                        cands.push(c);
                    }
                }
                if best[i].delayed_faults.len() > 1 {
                    for j in 0..best[i].delayed_faults.len() {
                        let mut c = best.clone();
                        c[i].delayed_faults.remove(j);
                        cands.push(c);
                    }
                }
                if best[i].force_buggify.len() > 1 {
                    for j in 0..best[i].force_buggify.len() {
                        let mut c = best.clone();
                        c[i].force_buggify.remove(j);
                        cands.push(c);
                    }
                }
            }
            if !run_candidates!(cands) {
                break;
            }
        }

        // Pass 3: turn off unnecessary nemesis / buggify flags on remaining steps.
        // Always try disabling `buggify` together with clearing `force_buggify` so
        // an override only needed while `buggify` was enabled does not pin `buggify`
        // on (#1563).
        while !best.is_empty() && transport_error.is_none() {
            let mut cands = Vec::new();
            for i in 0..best.len() {
                if best[i].nemesis {
                    let mut c = best.clone();
                    c[i].nemesis = false;
                    cands.push(c);
                }
                if best[i].buggify {
                    let mut c = best.clone();
                    c[i].buggify = false;
                    c[i].force_buggify.clear();
                    cands.push(c);
                }
            }
            if !run_candidates!(cands) {
                break;
            }
        }

        // Pass 4: tighten first step's from_ns back to root_ns if baseline wait is unused.
        if transport_error.is_none()
            && let Some(first) = best.first()
            && first.from_ns > root_ns
        {
            let mut c = best.clone();
            c[0].from_ns = root_ns;
            let _ = run_candidates!(vec![c]);
        }

        if best == round_start || best.is_empty() || transport_error.is_some() || trials >= max_trials
        {
            break;
        }
    }

    best_outcome.lineage = best.clone();
    best_outcome.depth = best.len().saturating_sub(1);
    MinimizeSummary {
        outcome: best_outcome,
        nemesis_materialized_faults: 0,
        trials,
        error_trials,
        incomplete: error_trials > 0 || budget_exhausted || transport_error.is_some(),
        error: transport_error,
    }
}

/// Ordered candidate `(passing_lineage, shared_fork_at_ns)` pairs for
/// passing-vs-failing divergence diffing: exact parent prefix first (including
/// the empty unbranched warm-root parent for single-step failures), then
/// fault-stripped counterfactual, then closest passing branch from the search.
fn select_passing_sibling_candidates(
    failing: &[LineageStep],
    outcomes: &[BranchOutcome],
    root_ns: u64,
) -> Vec<(Vec<LineageStep>, u64)> {
    let mut out: Vec<(Vec<LineageStep>, u64)> = Vec::new();
    let Some(last) = failing.last() else {
        return out;
    };
    let last_from = last.from_ns;

    // 1. Exact parent lineage (continuing past the fork without the failing step;
    //    for single-step failures this is the empty unbranched warm-root lineage, #1568).
    out.push((failing[..failing.len() - 1].to_vec(), last_from));

    // 2. Same seed/prefix with explicit faults & forced BUGGIFY stripped.
    if !last.faults.is_empty() || !last.delayed_faults.is_empty() || !last.force_buggify.is_empty()
    {
        let mut stripped = failing.to_vec();
        let tail = stripped.last_mut().expect("non-empty");
        tail.faults.clear();
        tail.delayed_faults.clear();
        tail.force_buggify.clear();
        out.push((stripped, last_from));
    }

    // 3. Same seed/prefix with all stochastic fault mechanisms disabled on tail.
    if last.nemesis || last.buggify {
        let mut quiet = failing.to_vec();
        let tail = quiet.last_mut().expect("non-empty");
        tail.faults.clear();
        tail.delayed_faults.clear();
        tail.force_buggify.clear();
        tail.nemesis = false;
        tail.buggify = false;
        if !out.iter().any(|(l, _)| l == &quiet) {
            out.push((quiet, last_from));
        }
    }

    // 4. Closest passing branch recorded during exploration (longest shared prefix).
    //    Use the EARLIER unshared step timestamp so divergence between an
    //    earlier passing step and a later failing step is never missed (#1554).
    let mut best_passing: Option<(usize, Vec<LineageStep>, u64)> = None;
    for o in outcomes {
        if !o.passed || o.lineage.is_empty() {
            continue;
        }
        let shared = failing
            .iter()
            .zip(o.lineage.iter())
            .take_while(|(a, b)| a == b)
            .count();
        let fork_at = if shared > 0 {
            match (
                failing.get(shared).map(|s| s.from_ns),
                o.lineage.get(shared).map(|s| s.from_ns),
            ) {
                (Some(a), Some(b)) => a.min(b),
                (Some(a), None) | (None, Some(a)) => a,
                (None, None) => root_ns,
            }
        } else {
            root_ns
        };
        let replace = match &best_passing {
            None => true,
            Some((best_shared, _, _)) => shared > *best_shared,
        };
        if replace {
            best_passing = Some((shared, o.lineage.clone(), fork_at));
        }
    }
    if let Some((_, lin, fork_at)) = best_passing
        && !out.iter().any(|(l, _)| l == &lin)
    {
        out.push((lin, fork_at));
    }
    out
}

fn node_label(node_names: &[String], idx: usize) -> String {
    node_names
        .get(idx)
        .cloned()
        .unwrap_or_else(|| format!("node{idx}"))
}

/// Compares post-fork probe crossings, sanitizer edges, network events, and
/// console log lines between a passing sibling and a failing run.
fn compute_divergence_diff(
    fork_at_ns: u64,
    node_names: &[String],
    passing_lineage: Vec<LineageStep>,
    passing: &RunTrace,
    failing: &RunTrace,
) -> DivergenceDiff {
    let boundary_reached = passing.reached_fork_boundary && failing.reached_fork_boundary;
    let effective_fork_at_ns = if boundary_reached {
        passing.actual_fork_ns.min(failing.actual_fork_ns)
    } else {
        fork_at_ns
    };

    let mut truncated_streams = Vec::new();
    if passing.probes_truncated || failing.probes_truncated {
        truncated_streams.push("probe".to_string());
    }
    if passing.edges_truncated || failing.edges_truncated {
        truncated_streams.push("edge".to_string());
    }
    if passing.net_truncated || failing.net_truncated {
        truncated_streams.push("network".to_string());
    }
    if passing.log_truncated || failing.log_truncated {
        truncated_streams.push("log".to_string());
    }
    if passing.console_lines.iter().any(|l| l.truncated)
        || failing.console_lines.iter().any(|l| l.truncated)
    {
        truncated_streams.push("log_line".to_string());
    }
    let trace_truncated = !truncated_streams.is_empty();

    if !boundary_reached {
        return DivergenceDiff {
            fork_at_ns: effective_fork_at_ns,
            passing_lineage,
            boundary_reached: false,
            trace_truncated,
            truncated_streams,
            earliest_kind: None,
            earliest_ns: None,
            first_probe: None,
            failing_only_probes: Vec::new(),
            passing_only_probes: Vec::new(),
            divergent_edges: 0,
            first_net_event: None,
            first_log: None,
        };
    }

    // 1. Earliest divergent probe crossing in virtual-time order, compared per
    //    node (preserving emission order on tied timestamps, #1575/#1577).
    let first_probe = {
        let mut pass_by_node: BTreeMap<u16, Vec<&(u64, u16, String, u8)>> = BTreeMap::new();
        let mut fail_by_node: BTreeMap<u16, Vec<&(u64, u16, String, u8)>> = BTreeMap::new();
        let mut nodes: BTreeSet<u16> = BTreeSet::new();
        for ev in &passing.probes {
            nodes.insert(ev.1);
            pass_by_node.entry(ev.1).or_default().push(ev);
        }
        for ev in &failing.probes {
            nodes.insert(ev.1);
            fail_by_node.entry(ev.1).or_default().push(ev);
        }
        for list in pass_by_node.values_mut().chain(fail_by_node.values_mut()) {
            list.sort_by_key(|ev| ev.0);
        }
        let fmt = |(t, n, label, b): &(u64, u16, String, u8)| {
            format!(
                "{}:{label} (bucket {b}) @ {:.1}ms",
                node_label(node_names, *n as usize),
                *t as f64 / 1e6
            )
        };
        let mut best: Option<(u64, u16, ProbeDivergence)> = None;
        for node in nodes {
            let p_list = pass_by_node.get(&node).map(Vec::as_slice).unwrap_or(&[]);
            let f_list = fail_by_node.get(&node).map(Vec::as_slice).unwrap_or(&[]);
            let max_len = p_list.len().max(f_list.len());
            for i in 0..max_len {
                let p = p_list.get(i).copied();
                let f = f_list.get(i).copied();
                if p == f {
                    continue;
                }
                let cand = match (p, f) {
                    (Some(pe), Some(fe)) => ProbeDivergence {
                        at_ns: pe.0.min(fe.0),
                        node: node_label(node_names, node as usize),
                        passing: Some(fmt(pe)),
                        failing: Some(fmt(fe)),
                    },
                    (Some(pe), None) => ProbeDivergence {
                        at_ns: pe.0,
                        node: node_label(node_names, node as usize),
                        passing: Some(fmt(pe)),
                        failing: None,
                    },
                    (None, Some(fe)) => ProbeDivergence {
                        at_ns: fe.0,
                        node: node_label(node_names, node as usize),
                        passing: None,
                        failing: Some(fmt(fe)),
                    },
                    (None, None) => unreachable!(),
                };
                if best
                    .as_ref()
                    .is_none_or(|(best_ns, best_node, _)| (cand.at_ns, node) < (*best_ns, *best_node))
                {
                    best = Some((cand.at_ns, node, cand));
                }
                break;
            }
        }
        best.map(|(_, _, d)| d)
    };

    let pass_probe_set: BTreeSet<String> = passing
        .probes
        .iter()
        .map(|(_, n, label, _)| format!("{}:{label}", node_label(node_names, *n as usize)))
        .collect();
    let fail_probe_set: BTreeSet<String> = failing
        .probes
        .iter()
        .map(|(_, n, label, _)| format!("{}:{label}", node_label(node_names, *n as usize)))
        .collect();
    let failing_only_probes: Vec<String> = fail_probe_set
        .difference(&pass_probe_set)
        .cloned()
        .collect();
    let passing_only_probes: Vec<String> = pass_probe_set
        .difference(&fail_probe_set)
        .cloned()
        .collect();

    // 2. Post-fork sanitizer edge symmetric difference count (#1557, #1573).
    let pass_edges: BTreeSet<(u16, u64, u32)> = passing.edges.iter().copied().collect();
    let fail_edges: BTreeSet<(u16, u64, u32)> = failing.edges.iter().copied().collect();
    let divergent_edges = pass_edges.symmetric_difference(&fail_edges).count();

    // 3. Earliest divergent network/fault event in virtual-time order (exact
    //    field fingerprint, stably sorted by `ns` to preserve phase order on
    //    ties, #1567/#1577).
    let first_net_event = {
        let mut pass_net: Vec<&TracedNetEvent> = passing.net_events.iter().collect();
        let mut fail_net: Vec<&TracedNetEvent> = failing.net_events.iter().collect();
        pass_net.sort_by_key(|ev| ev.ns);
        fail_net.sort_by_key(|ev| ev.ns);
        let max_len = pass_net.len().max(fail_net.len());
        let mut found = None;
        for i in 0..max_len {
            let p = pass_net.get(i).copied();
            let f = fail_net.get(i).copied();
            if p == f {
                continue;
            }
            let same_display = matches!(
                (p, f),
                (Some(pe), Some(fe)) if pe.summary == fe.summary && pe.frame_hash == fe.frame_hash && pe.ns == fe.ns
            );
            let fmt = |ev: &TracedNetEvent| {
                let mut s = match ev.frame_hash {
                    Some(h) => format!("{} [hash={h:016x}] @ {:.1}ms", ev.summary, ev.ns as f64 / 1e6),
                    None => format!("{} @ {:.1}ms", ev.summary, ev.ns as f64 / 1e6),
                };
                if same_display {
                    s.push_str(&format!(" [fp={:016x}]", ev.fingerprint));
                }
                s
            };
            found = Some(match (p, f) {
                (Some(pe), Some(fe)) => NetDivergence {
                    at_ns: pe.ns.min(fe.ns),
                    passing: Some(fmt(pe)),
                    failing: Some(fmt(fe)),
                },
                (Some(pe), None) => NetDivergence {
                    at_ns: pe.ns,
                    passing: Some(fmt(pe)),
                    failing: None,
                },
                (None, Some(fe)) => NetDivergence {
                    at_ns: fe.ns,
                    passing: None,
                    failing: Some(fmt(fe)),
                },
                (None, None) => unreachable!(),
            });
            break;
        }
        found
    };

    // 4. Earliest divergent console/kmsg line in virtual-time order, compared
    //    per node (full streaming hash past 512B and virtual timestamps,
    //    #1556/#1565/#1577).
    let first_log = {
        let mut pass_by_node: BTreeMap<usize, Vec<&TracedLogLine>> = BTreeMap::new();
        let mut fail_by_node: BTreeMap<usize, Vec<&TracedLogLine>> = BTreeMap::new();
        let mut nodes: BTreeSet<usize> = BTreeSet::new();
        for l in &passing.console_lines {
            nodes.insert(l.node);
            pass_by_node.entry(l.node).or_default().push(l);
        }
        for l in &failing.console_lines {
            nodes.insert(l.node);
            fail_by_node.entry(l.node).or_default().push(l);
        }
        for list in pass_by_node.values_mut().chain(fail_by_node.values_mut()) {
            list.sort_by_key(|l| l.at_ns);
        }
        let fmt_line = |l: &TracedLogLine, show_hash: bool| {
            let mut s = l.line.clone();
            if show_hash || l.truncated {
                s.push_str(&format!(" [truncated hash={:016x}]", l.line_hash));
            }
            s
        };
        let mut best: Option<(u64, usize, LogDivergence)> = None;
        for node in nodes {
            let p_list = pass_by_node.get(&node).map(Vec::as_slice).unwrap_or(&[]);
            let f_list = fail_by_node.get(&node).map(Vec::as_slice).unwrap_or(&[]);
            let max_len = p_list.len().max(f_list.len());
            for i in 0..max_len {
                let p = p_list.get(i).copied();
                let f = f_list.get(i).copied();
                let same = match (p, f) {
                    (Some(pl), Some(fl)) => pl.line_hash == fl.line_hash && pl.line == fl.line,
                    (None, None) => true,
                    _ => false,
                };
                if same {
                    continue;
                }
                let cand = match (p, f) {
                    (Some(pl), Some(fl)) => {
                        let show_hash = pl.line == fl.line && pl.line_hash != fl.line_hash;
                        LogDivergence {
                            at_ns: pl.at_ns.min(fl.at_ns),
                            node: node_label(node_names, node),
                            line_index: i,
                            passing: Some(fmt_line(pl, show_hash)),
                            failing: Some(fmt_line(fl, show_hash)),
                        }
                    }
                    (Some(pl), None) => LogDivergence {
                        at_ns: pl.at_ns,
                        node: node_label(node_names, node),
                        line_index: i,
                        passing: Some(fmt_line(pl, false)),
                        failing: None,
                    },
                    (None, Some(fl)) => LogDivergence {
                        at_ns: fl.at_ns,
                        node: node_label(node_names, node),
                        line_index: i,
                        passing: None,
                        failing: Some(fmt_line(fl, false)),
                    },
                    (None, None) => unreachable!(),
                };
                if best
                    .as_ref()
                    .is_none_or(|(best_ns, best_node, _)| (cand.at_ns, node) < (*best_ns, *best_node))
                {
                    best = Some((cand.at_ns, node, cand));
                }
                break;
            }
        }
        best.map(|(_, _, d)| d)
    };

    // Rank all three timestamped streams together so an earlier console log
    // divergence outranks a later network event or probe crossing (#1556).
    let mut timed: Vec<(u64, u8, &'static str)> = Vec::new();
    if let Some(p) = &first_probe {
        timed.push((p.at_ns, 0, "probe"));
    }
    if let Some(n) = &first_net_event {
        timed.push((n.at_ns, 1, "network"));
    }
    if let Some(l) = &first_log {
        timed.push((l.at_ns, 2, "log"));
    }
    timed.sort_unstable();
    let (earliest_kind, earliest_ns) = if let Some(&(ns, _, kind)) = timed.first() {
        (Some(kind.to_string()), Some(ns))
    } else if divergent_edges > 0 {
        (Some("edge".into()), None)
    } else {
        (None, None)
    };

    DivergenceDiff {
        fork_at_ns: effective_fork_at_ns,
        passing_lineage,
        boundary_reached: true,
        trace_truncated,
        truncated_streams,
        earliest_kind,
        earliest_ns,
        first_probe,
        failing_only_probes,
        passing_only_probes,
        divergent_edges,
        first_net_event,
        first_log,
    }
}

/// Monotonic counter ensuring concurrent writers in the same process never
/// collide on the same staged reproducer temp path (#1553).
static REPRODUCER_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Atomically writes a standalone [`MinimizedReproducer`] JSON artifact via an
/// exclusively created unique temporary file beside the destination followed
/// by `rename` (#1553).
fn write_reproducer_atomic(path: &Path, repro: &MinimizedReproducer) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating directory {}", parent.display()))?;
    }
    let bytes =
        serde_json::to_vec_pretty(repro).context("serializing minimized reproducer JSON")?;
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("reproducer.json");

    let mut created: Option<(PathBuf, std::fs::File)> = None;
    for _ in 0..64 {
        let seq = REPRODUCER_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = path.with_file_name(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => {
                created = Some((candidate, f));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("creating temporary reproducer {}", candidate.display())
                });
            }
        }
    }
    let (tmp, mut file) = created.ok_or_else(|| {
        anyhow!(
            "failed to allocate unique temporary reproducer beside {}",
            path.display()
        )
    })?;

    let write_res = (|| -> Result<()> {
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("committing reproducer to {}", path.display()));
    }
    Ok(())
}

/// Which nodes contribute sanitizer-coverage (`Point::Edge`) features during
/// exploration. Explicit `probe!`, `probe_max!`, and `BUGGIFY` sites are
/// always collected on every node regardless of this filter.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SancovFilter {
    /// Collect SanCov edges from all nodes (default).
    #[default]
    All,
    /// Collect SanCov edges only from `service` nodes (excluding `driver` noise).
    Services,
    /// Disable SanCov edge scoring on all nodes (explicit probes and BUGGIFY only).
    None,
    /// Collect SanCov edges only from the named nodes.
    Nodes(Vec<String>),
}

impl SancovFilter {
    /// Parses a named scope (`"all"`, `"services"`, `"none"`) and optional
    /// explicit node list into a single validated [`SancovFilter`].
    pub fn from_scope_and_nodes(
        scope: Option<&str>,
        nodes: Option<Vec<String>>,
    ) -> Result<Self> {
        let scope_str = scope.unwrap_or("all");
        if let Some(names) = nodes {
            if scope_str != "all" {
                bail!(
                    "cannot combine sancov scope {scope_str:?} with explicit sancov_nodes"
                );
            }
            if names.is_empty() {
                bail!("sancov_nodes must not be empty (use sancov=\"none\" to disable SanCov edges)");
            }
            return Ok(SancovFilter::Nodes(names));
        }
        match scope_str {
            "all" => Ok(SancovFilter::All),
            "services" | "service" => Ok(SancovFilter::Services),
            "none" => Ok(SancovFilter::None),
            other => bail!(
                "unknown sancov filter {other:?} (expected `all`, `services`, or `none`)"
            ),
        }
    }

    /// Resolves this filter into a per-node boolean mask for `nodes`, failing
    /// closed if any explicitly named node does not exist in the cluster.
    pub fn resolve_node_mask(&self, nodes: &[ClusterNodeConfig]) -> Result<Vec<bool>> {
        let meta: Vec<(&str, NodeRole)> = nodes
            .iter()
            .map(|n| (n.name.as_str(), n.role))
            .collect();
        self.resolve_node_mask_meta(&meta)
    }

    fn resolve_node_mask_meta(&self, nodes: &[(&str, NodeRole)]) -> Result<Vec<bool>> {
        match self {
            SancovFilter::All => Ok(vec![true; nodes.len()]),
            SancovFilter::Services => {
                Ok(nodes.iter().map(|(_, role)| *role == NodeRole::Service).collect())
            }
            SancovFilter::None => Ok(vec![false; nodes.len()]),
            SancovFilter::Nodes(names) => {
                if names.is_empty() {
                    bail!(
                        "sancov_nodes must not be empty (use sancov=\"none\" to disable SanCov edges)"
                    );
                }
                let mut mask = vec![false; nodes.len()];
                for name in names {
                    let idx = nodes
                        .iter()
                        .position(|(n, _)| *n == name.as_str())
                        .with_context(|| {
                            let known: Vec<&str> = nodes.iter().map(|(n, _)| *n).collect();
                            format!(
                                "unknown sancov node {name:?} (cluster nodes: {})",
                                known.join(", ")
                            )
                        })?;
                    mask[idx] = true;
                }
                Ok(mask)
            }
        }
    }
}

/// Default number of parallel exploration workers scaled by host CPU count and
/// cluster node count so multi-VM Go/Rust services do not oversubscribe the
/// host and trigger synthetic wall-clock timeouts.
pub fn default_explore_jobs(node_count: usize) -> usize {
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    (cpus / node_count.max(1)).max(1)
}

/// High-level options for [`explore_cluster_spec`] (shared by CLI
/// `rewind cluster explore` and gRPC `ClusterService.Explore`).
#[derive(Clone, Debug)]
pub struct ExploreSpecOptions {
    pub mode: ExploreMode,
    pub warm_ms: u64,
    /// Optional guest control signal (`http://rewind/signal/<name>`) that marks
    /// cluster readiness and triggers the warm-root snapshot instead of a fixed
    /// `warm_ms` timestamp.
    pub warm_until_signal: Option<String>,
    /// Optional final quiet/recovery tail (ms) at the end of `max_virtual_ms`
    /// where nemesis faults stop and partitions/clogs/pauses/crashes heal.
    pub quiesce_ms: u64,
    /// Reuse and populate the persistent warm-root snapshot cache under
    /// `$REWIND_HOME/cache/warm-roots` when `warm_ms > 0` or
    /// `warm_until_signal` is set.
    pub warm_cache: bool,
    pub branches: usize,
    /// Stop starting runs after this much wall time.
    pub time_budget: Option<Duration>,
    /// Coverage sample interval in cluster virtual time (guided mode).
    pub sample_ms: u64,
    /// How SanCov (`Point::Edge`) hit counts are bucketed (defaults to 1-bit
    /// presence; explicit `probe!` sites always keep full 8-bit AFL buckets).
    pub edge_buckets: EdgeBuckets,
    /// Which nodes contribute SanCov (`Point::Edge`) features.
    pub sancov_filter: SancovFilter,
    pub seed: u64,
    pub jobs: usize,
    pub epoch: Option<u64>,
    pub cpu: CpuModel,
    pub clock: ClockSource,
    pub mem_mib_override: Option<u64>,
    pub cores_override: Option<u32>,
    pub max_virtual_ms_override: Option<u64>,
    pub nemesis_enabled: bool,
    pub buggify_enabled: bool,
    pub jitter_ns: Option<u64>,
    pub link_overrides: Vec<LinkOverride>,
    pub disk_faults: Option<DiskFaultConfig>,
    pub run_all: bool,
    /// Stop dispatching once this many distinct canonical failure signatures
    /// have been observed (when `Some(n)` with `n > 0`).
    pub max_failure_groups: Option<usize>,
    /// Abort early when >= 80% of initial branches (after at least 10 runs)
    /// fail with the same canonical failure signature.
    pub abort_on_systematic_failure: bool,
    pub record_failure: bool,
    /// Minimize the first failing lineage on the warm worker pool and compute
    /// its passing-sibling divergence diff.
    pub minimize: bool,
    /// Optional host path to atomically export the minimized reproducer JSON.
    pub minimize_out: Option<PathBuf>,
    pub wall_timeout: Option<Duration>,
    /// Guest binaries (host paths) whose `rewind_sites` sections list every
    /// probe they have, so the report can name the ones no run reached.
    pub sites_from: Vec<PathBuf>,
}

/// Maximum number of distinct failure signatures recorded to disk when
/// `--record-failure` is combined with `--all`.
const MAX_RECORDED_FAILURE_GROUPS: usize = 16;

/// Canonical failure signature used to deduplicate failing exploration branches.
/// Strips volatile guest step numbers and dynamic SDK assertion detail suffixes
/// so runs violating the same invariant group together.
pub fn failure_signature(outcome: &BranchOutcome) -> String {
    let stop = format!("{:?}", outcome.stop);
    if outcome.failure_reasons.is_empty() {
        stop
    } else {
        let norm = canonicalize_failure_reasons(&outcome.failure_reasons);
        format!("{stop}: {}", norm.join("; "))
    }
}

/// Summary of one distinct failure signature observed during exploration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureGroup {
    pub signature: String,
    pub count: usize,
    pub first_seed: u64,
    pub first_schedule: u64,
    pub first_depth: usize,
    pub first_cluster_ns: u64,
    pub failure_reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_run_id: Option<String>,
}

/// Deduplicates failing outcomes by [`failure_signature`] in first-seen order,
/// returning each group alongside its first representative [`BranchOutcome`].
fn group_failures(outcomes: &[BranchOutcome]) -> Vec<(FailureGroup, BranchOutcome)> {
    let mut index_by_sig: HashMap<String, usize> = HashMap::new();
    let mut groups: Vec<(FailureGroup, BranchOutcome)> = Vec::new();
    for o in outcomes {
        if !o.failed() {
            continue;
        }
        let sig = failure_signature(o);
        if let Some(&idx) = index_by_sig.get(&sig) {
            groups[idx].0.count += 1;
        } else {
            let idx = groups.len();
            index_by_sig.insert(sig.clone(), idx);
            groups.push((
                FailureGroup {
                    signature: sig,
                    count: 1,
                    first_seed: o.seed,
                    first_schedule: o.schedule,
                    first_depth: o.depth,
                    first_cluster_ns: o.cluster_ns,
                    failure_reasons: o.failure_reasons.clone(),
                    recorded_run_id: None,
                },
                o.clone(),
            ));
        }
    }
    groups
}

/// Structured result returned by [`explore_cluster_spec`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExploreReport {
    pub name: String,
    pub mode: String,
    pub workers: usize,
    pub warm_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm_until_signal: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub quiesce_ms: u64,
    /// True when workers restored from a pre-existing persistent warm-root
    /// cache entry under `$REWIND_HOME/cache/warm-roots`.
    #[serde(default)]
    pub warm_cache_hit: bool,
    pub boot_ms: f64,
    pub elapsed_ms: u64,
    pub branches_per_sec: f64,
    pub total_branches: usize,
    pub passed: usize,
    pub failed: usize,
    /// (node, point, bucket) features reached, and (node, point) pairs: a
    /// point is a probe or an edge.
    pub features: usize,
    pub points: usize,
    pub corpus_size: usize,
    /// Every probe name a run reported reaching.
    pub probes: Vec<String>,
    /// Peak value reached for each continuous progress probe (`probe_max`).
    #[serde(default)]
    pub max_probes: BTreeMap<String, u64>,
    /// Distinct concurrent cross-node probe pairs observed across the search.
    #[serde(default)]
    pub cross_node_pairs: usize,
    /// Distinct black-box `NetSwitch` exchange/topology signatures observed.
    #[serde(default)]
    pub switch_features: usize,
    /// Distinct node-scoped guest syscall targets observed across the search.
    #[serde(default)]
    pub syscall_features: usize,
    /// Maximum dropped guest syscall coverage insertions observed in any run.
    #[serde(default)]
    pub syscalls_dropped: u64,
    /// The probes the `sites_from` binaries have that no run reached.
    pub unreached_probes: Vec<String>,
    pub sancov: RegionStats,
    pub avg_rewind_ms: f64,
    /// Mean wall execution time per branch in milliseconds.
    #[serde(default)]
    pub avg_branch_ms: f64,
    pub first_failure: Option<BranchOutcome>,
    /// Milliseconds into the search the first failure ended.
    pub first_failure_ms: Option<u64>,
    /// Automatic minimization + passing-sibling divergence diff for the first
    /// failing branch (populated when `--minimize` / `minimize=True` is set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimized_failure: Option<MinimizedFailure>,
    /// Distinct failure signatures observed across failing branches, in
    /// first-seen order. When `--record-failure` is enabled, up to 16 distinct
    /// signatures each receive a recorded cluster run ID.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failure_groups: Vec<FailureGroup>,
    /// Runs Rewind failed to make, and the first of them, with its lineage.
    pub errors: usize,
    pub first_error: Option<BranchOutcome>,
    /// Non-empty when exploration stopped early due to the systematic-failure
    /// circuit breaker (for example, a broken test harness failing every run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aborted_reason: Option<String>,
    pub recorded_run_id: Option<String>,
    pub growth: Vec<GrowthPoint>,
    pub corpus: Vec<CorpusEntry>,
    pub outcomes: Vec<BranchOutcome>,
}

/// Builds the exact [`BranchConfig`] for one [`LineageStep`] from `template`,
/// shared by [`SearchState::branch`] and `--record-failure` lineage replay.
fn lineage_step_branch(template: &BranchConfig, step: &LineageStep) -> BranchConfig {
    let mut b = template.clone();
    b.seed = step.seed;
    b.schedule = step.schedule;
    b.buggify_enabled = step.buggify;
    if !step.nemesis {
        b.nemesis = None;
    }
    b.force_buggify = step.force_buggify.clone();
    b.faults = step.faults.iter().map(BranchFault::to_fault_kind).collect();
    b.delayed_faults = step
        .delayed_faults
        .iter()
        .map(|(delay_ns, f)| (*delay_ns, f.to_fault_kind()))
        .collect();
    b
}

/// Returns `true` only when a recorded failure's verdict reproduces the exact
/// failure observed during exploration (matching failing node set, assertions,
/// exit statuses, and stop failure reasons rather than merely checking
/// `verdict.failed()`, #1424).
fn recorded_matches_failure(recorded: &ClusterVerdict, explored: &BranchOutcome) -> bool {
    let ClusterVerdict::Failed { reasons } = recorded else {
        return false;
    };
    if !explored.failed() || reasons.is_empty() || explored.failure_reasons.is_empty() {
        return false;
    }
    if explored.budget_cutoff {
        return reasons_match_budget_cutoff(reasons, &explored.failure_reasons);
    }
    reasons == &explored.failure_reasons
}

fn recorded_matches_failure_with_stop(
    recorded: &ClusterVerdict,
    stop: ClusterStop,
    explored: &BranchOutcome,
) -> bool {
    let stop_matches = explored.budget_cutoff || stop == explored.stop;
    stop_matches && recorded_matches_failure(recorded, explored)
}

/// Replays a failing exploration lineage from the exact baseline warm prefix
/// `[0, root_until_ns]` through every [`LineageStep`] (including multi-step
/// lineages, forced BUGGIFY sites, and disk faults) via [`ClusterSession`],
/// publishing the recorded run ID only when the recorded failure matches the
/// explored failure (#1424).
#[allow(
    clippy::too_many_arguments,
    reason = "internal helper threading explicit replay/quiesce parameters"
)]
fn record_failing_lineage(
    home: &Home,
    template: &PreparedClusterTemplate,
    branch_template: &BranchConfig,
    seed: u64,
    root_until_ns: u64,
    warm_until_signal: Option<&str>,
    quiesce_ms: u64,
    wall_timeout: Option<Duration>,
    fail: &BranchOutcome,
) -> Result<Option<String>> {
    let mut base_prep = template.materialize(seed, 0, 0..u64::MAX, false, false, false)?;
    let quiesce_at_ns = if warm_until_signal.is_some() {
        apply_quiesce_faults(&mut base_prep.cluster_config, 0, quiesce_ms)?
    } else {
        apply_quiesce_faults(&mut base_prep.cluster_config, root_until_ns, quiesce_ms)?
    };
    if quiesce_at_ns.is_some() {
        base_prep.manifest.network_json = serde_json::to_value(&base_prep.cluster_config.network)?;
    }
    let mut session = crate::cluster_session::ClusterSession::start_prepared(
        home.clone(),
        base_prep,
        Keyframes::Take,
        false,
    )?;
    let mut stopped = false;
    if let Some(sig) = warm_until_signal {
        let names = [sig.to_string()];
        let wait_res = session.wait_signal_with_deadlock(
            Some(&names),
            None,
            Some(false),
            quiesce_at_ns,
            true,
            None,
            false,
        )?;
        if !wait_res.matched {
            if !fail.lineage.is_empty() {
                return Ok(None);
            }
            stopped = true;
        }
    } else if root_until_ns > 0 {
        session.advance(None, Some(root_until_ns), None)?;
        if session.last_stop() != ClusterStop::Paused {
            if !fail.lineage.is_empty() {
                return Ok(None);
            }
            stopped = true;
        }
    }
    let started = Instant::now();
    let deadline = wall_timeout.map(|d| started + d);
    let remaining = |deadline: Option<Instant>| -> Option<Duration> {
        deadline.map(|dl| dl.saturating_duration_since(Instant::now()))
    };
    if !stopped {
        for step in &fail.lineage {
            if step.from_ns > session.cluster_ns() {
                session.advance(None, Some(step.from_ns), remaining(deadline))?;
                if session.last_stop() != ClusterStop::Paused {
                    stopped = true;
                    break;
                }
            }
            let branch = lineage_step_branch(branch_template, step);
            session.branch_in_place(&branch)?;
        }
    }
    if !stopped {
        session.advance(None, None, remaining(deadline))?;
    }
    // Validate verdict & stop before publishing so a mismatch never writes or
    // deletes another publisher's recording under `home.clusters()`.
    let run = session.finish_if(None, None, |verdict, stop| {
        recorded_matches_failure_with_stop(verdict, stop, fail)
    })?;
    Ok(run.map(|r| r.manifest.id.as_str().to_string()))
}

/// Warm multi-process exploration of a [`ClusterSpecFile`], flat or
/// coverage-guided.
pub fn explore_cluster_spec(
    home: &Home,
    guest: &Guest,
    spec: &ClusterSpecFile,
    spec_dir: &Path,
    spec_source: &str,
    opts: &ExploreSpecOptions,
    on_outcome: impl FnMut(&BranchOutcome),
) -> Result<ExploreReport> {
    if let Some(sig) = opts.warm_until_signal.as_deref()
        && sig.trim().is_empty()
    {
        bail!("warm_until_signal must not be empty");
    }
    let run_opts = ClusterRunOptions {
        seed: opts.seed,
        schedule: 0,
        epoch: opts.epoch,
        cpu: opts.cpu,
        clock: opts.clock,
        mem_mib_override: opts.mem_mib_override,
        cores_override: opts.cores_override,
        max_virtual_ms_override: opts.max_virtual_ms_override,
        nemesis_enabled: false,
        buggify_enabled: false,
        keyframes: Keyframes::Skip,
        echo: false,
        wall_timeout: opts.wall_timeout,
        ..ClusterRunOptions::default()
    };
    let template =
        PreparedClusterTemplate::prepare(home, guest, spec, spec_dir, spec_source, &run_opts)?;
    let mut base_cfg =
        template.materialize_config(opts.seed, 0, 0..u64::MAX, false, false, false);
    let (boot_until_ns, quiesce_at_ns) = if opts.warm_until_signal.is_some() {
        let q = apply_quiesce_faults(&mut base_cfg, 0, opts.quiesce_ms)?;
        (q.unwrap_or(0), q)
    } else {
        let root_until_ns = opts.warm_ms.saturating_mul(1_000_000);
        let q = apply_quiesce_faults(&mut base_cfg, root_until_ns, opts.quiesce_ms)?;
        (root_until_ns, q)
    };
    let branch_nemesis: Option<NemesisConfig> = if opts.nemesis_enabled {
        let mut nem_cfg = template.materialize_config(
            opts.seed,
            1,
            0..u64::MAX,
            true,
            opts.buggify_enabled,
            false,
        );
        nem_cfg.network.nemesis.take().or_else(|| {
            let eligible_nodes: Vec<usize> = base_cfg
                .nodes
                .iter()
                .enumerate()
                .filter(|(_, n)| n.role != NodeRole::Driver)
                .map(|(i, _)| i)
                .collect();
            Some(NemesisConfig {
                tick_ns: 100_000_000,
                partition_prob_ppm: 150_000,
                heal_prob_ppm: 250_000,
                crash_prob_ppm: 100_000,
                restart_prob_ppm: 300_000,
                max_crashed: 1,
                eligible_nodes,
                ..NemesisConfig::default()
            })
        })
    } else {
        None
    };

    let mut known_probes = BTreeSet::new();
    for bin in &opts.sites_from {
        let elf = std::fs::read(bin).with_context(|| format!("reading {}", bin.display()))?;
        let sites = crate::coverage::sites_in_elf(&elf)
            .with_context(|| format!("reading the sites of {}", bin.display()))?;
        known_probes.extend(
            sites
                .into_iter()
                .filter(|(kind, _)| *kind & (KIND_PROBE | KIND_MAX) != 0)
                .map(|(_, name)| name),
        );
    }

    let edge_node_mask = opts.sancov_filter.resolve_node_mask(&base_cfg.nodes)?;
    let workers = opts.jobs.max(1).min(opts.branches.max(1));
    let _in_use = home.in_use()?;
    let warm_cache_dir = opts.warm_cache.then(|| home.warm_roots());
    let mut pool = ExplorePool::spawn_with_signal_and_options(
        &base_cfg,
        boot_until_ns,
        opts.warm_until_signal.clone(),
        workers,
        opts.edge_buckets,
        edge_node_mask,
        warm_cache_dir,
    )?;
    // Keep `_in_use` held while `pool` is alive so `rewind gc` cannot remove
    // sealed `.inputs/` files used if a worker reboots a crashed node (#3022).
    let actual_root_ns = pool.root_ns();
    if let Some(q) = quiesce_at_ns
        && actual_root_ns >= q
    {
        bail!(
            "warm signal {:?} fired at {}ms, at or after quiesce start {}ms",
            opts.warm_until_signal.as_deref().unwrap_or(""),
            actual_root_ns / 1_000_000,
            q / 1_000_000
        );
    }
    let effective_warm_ms = if opts.warm_until_signal.is_some() {
        actual_root_ns / 1_000_000
    } else {
        opts.warm_ms
    };
    let branch_template = BranchConfig {
        seed: opts.seed,
        schedule: 1,
        fault_window: actual_root_ns..quiesce_at_ns.unwrap_or(u64::MAX),
        jitter_ns: opts.jitter_ns,
        nemesis: branch_nemesis,
        buggify_enabled: opts.buggify_enabled,
        link_overrides: opts.link_overrides.clone(),
        disk_faults: opts.disk_faults,
        force_buggify: Vec::new(),
        faults: Vec::new(),
        delayed_faults: Vec::new(),
    };
    let warm_cache_hit = pool.warm_cache_hit();
    let boot_ms = pool.avg_boot_ms();

    let cfg = SearchConfig {
        mode: opts.mode,
        max_branches: opts.branches.max(1),
        time_budget: opts.time_budget,
        base_seed: opts.seed,
        template: branch_template.clone(),
        sample_ns: (opts.sample_ms > 0).then(|| opts.sample_ms.saturating_mul(1_000_000)),
        stop_on_failure: !opts.run_all,
        max_failure_groups: opts.max_failure_groups,
        abort_on_systematic_failure: opts.abort_on_systematic_failure,
        wall_timeout: opts.wall_timeout,
    };
    let started = Instant::now();
    let found = pool.search(&cfg, on_outcome)?;
    let elapsed = started.elapsed();

    let first_failure = found.outcomes.iter().find(|o| o.failed()).cloned();
    let first_error = found.outcomes.iter().find(|o| o.error.is_some()).cloned();

    let do_minimize =
        (opts.minimize || opts.minimize_out.is_some()) && found.aborted_reason.is_none();
    let minimized_failure = if do_minimize {
        if let Some(fail) = first_failure.as_ref() {
            let min_started = Instant::now();
            let orig_steps = fail.lineage.len();
            let orig_mutations = lineage_mutation_count(&fail.lineage);
            let mut min_summary = pool.minimize_failure(
                fail,
                &branch_template,
                opts.wall_timeout,
                MAX_MINIMIZE_TRIALS,
            );
            let min_outcome = min_summary.outcome;
            let node_names: Vec<String> = base_cfg.nodes.iter().map(|n| n.name.clone()).collect();
            let divergence = if min_summary.error.is_none() {
                match pool.diff_failure_divergence(
                    &min_outcome,
                    &found.outcomes,
                    &node_names,
                    &branch_template,
                    opts.wall_timeout,
                ) {
                    Ok(diff) => diff,
                    Err(err) => {
                        min_summary.incomplete = true;
                        min_summary.error = Some(err.to_string());
                        None
                    }
                }
            } else {
                None
            };
            let reproducer_path = if let Some(out_path) = opts.minimize_out.as_ref() {
                let canonical_spec_dir =
                    std::fs::canonicalize(spec_dir).unwrap_or_else(|_| spec_dir.to_path_buf());
                let repro = MinimizedReproducer {
                    format_version: MINIMIZED_REPRODUCER_VERSION,
                    name: spec.name.clone(),
                    spec: spec.clone(),
                    spec_dir: canonical_spec_dir.display().to_string(),
                    spec_source: spec_source.to_string(),
                    warm_ms: effective_warm_ms,
                    warm_until_signal: opts.warm_until_signal.clone(),
                    quiesce_ms: opts.quiesce_ms,
                    root_ns: pool.root_ns(),
                    seed: opts.seed,
                    epoch: template.base_manifest().epoch,
                    cpu: opts.cpu,
                    clock: opts.clock,
                    mem_mib_override: opts.mem_mib_override,
                    cores_override: opts.cores_override,
                    max_virtual_ms_override: opts.max_virtual_ms_override,
                    wall_timeout_ms: opts.wall_timeout.map(|d| d.as_millis() as u64),
                    base_cluster_id: template.base_id().as_str().to_string(),
                    node_inputs: ReproducerNodeInput::from_manifest(template.base_manifest()),
                    branch_template: branch_template.clone(),
                    lineage: min_outcome.lineage.clone(),
                    stop: min_outcome.stop,
                    failure_reasons: min_outcome.failure_reasons.clone(),
                    divergence: divergence.clone(),
                };
                write_reproducer_atomic(out_path, &repro)?;
                Some(out_path.display().to_string())
            } else {
                None
            };
            Some(MinimizedFailure {
                original_steps: orig_steps,
                minimized_steps: min_outcome.lineage.len(),
                original_mutations: orig_mutations,
                minimized_mutations: lineage_mutation_count(&min_outcome.lineage),
                nemesis_materialized_faults: min_summary.nemesis_materialized_faults,
                trials: min_summary.trials,
                error_trials: min_summary.error_trials,
                incomplete: min_summary.incomplete,
                error: min_summary.error,
                elapsed_ms: min_started.elapsed().as_millis() as u64,
                outcome: min_outcome,
                divergence,
                reproducer_path,
            })
        } else {
            None
        }
    } else {
        None
    };
    drop(pool);

    let total_branches = found.outcomes.len();
    let passed = found.outcomes.iter().filter(|o| o.passed).count();
    let errors = found.outcomes.iter().filter(|o| o.error.is_some()).count();
    let avg_rewind_ms = if total_branches > 0 {
        found.outcomes.iter().map(|o| o.rewind_us).sum::<u64>() as f64
            / total_branches as f64
            / 1000.0
    } else {
        0.0
    };
    let avg_branch_ms = if total_branches > 0 {
        found.outcomes.iter().map(|o| o.wall_ms).sum::<u64>() as f64 / total_branches as f64
    } else {
        0.0
    };
    let branches_per_sec = if elapsed.as_secs_f64() > 0.0 {
        total_branches as f64 / elapsed.as_secs_f64()
    } else {
        0.0
    };

    // Deduplicate failing outcomes by signature in first-seen order. When
    // `--record-failure` is enabled, record one representative cluster (with
    // keyframes) per distinct signature, preferring the minimized lineage for
    // the first signature (#1424).
    let mut grouped = group_failures(&found.outcomes);
    if opts.record_failure {
        for (idx, (group, rep)) in grouped
            .iter_mut()
            .take(MAX_RECORDED_FAILURE_GROUPS)
            .enumerate()
        {
            let target = if idx == 0 {
                minimized_failure
                    .as_ref()
                    .map(|m| &m.outcome)
                    .unwrap_or(rep)
            } else {
                rep
            };
            group.recorded_run_id = record_failing_lineage(
                home,
                &template,
                &branch_template,
                opts.seed,
                actual_root_ns,
                opts.warm_until_signal.as_deref(),
                opts.quiesce_ms,
                opts.wall_timeout,
                target,
            )?;
        }
    }
    let failure_groups: Vec<FailureGroup> = grouped.into_iter().map(|(g, _)| g).collect();
    let recorded_run_id = failure_groups
        .first()
        .and_then(|g| g.recorded_run_id.clone());

    Ok(ExploreReport {
        name: spec.name.clone(),
        mode: opts.mode.as_str().to_string(),
        workers,
        warm_ms: effective_warm_ms,
        warm_until_signal: opts.warm_until_signal.clone(),
        quiesce_ms: opts.quiesce_ms,
        warm_cache_hit,
        boot_ms,
        elapsed_ms: elapsed.as_millis() as u64,
        branches_per_sec,
        total_branches,
        passed,
        failed: total_branches - passed - errors,
        features: found.features,
        points: found.points,
        corpus_size: found.corpus.len(),
        unreached_probes: known_probes
            .into_iter()
            .filter(|p| !found.probes.contains(p))
            .collect(),
        probes: found.probes,
        max_probes: found.max_probes,
        cross_node_pairs: found.cross_node_pairs,
        switch_features: found.switch_features,
        syscall_features: found.syscall_features,
        syscalls_dropped: found.syscalls_dropped,
        sancov: found.sancov,
        avg_rewind_ms,
        avg_branch_ms,
        first_failure_ms: first_failure.as_ref().map(|f| f.at_ms),
        first_failure,
        minimized_failure,
        failure_groups,
        errors,
        first_error,
        aborted_reason: found.aborted_reason,
        recorded_run_id,
        growth: found.growth,
        corpus: found.corpus,
        outcomes: found.outcomes,
    })
}

/// Computes the worker-side execution deadline from the per-branch
/// `wall_timeout_ms` and the search-wide `CLOCK_MONOTONIC` nanosecond cutoff
/// `budget_deadline_mono_ns`.
///
/// Enforcing the monotonic cutoff directly in the worker process ensures IPC
/// serialization, pipe buffering, and worker descheduling cannot extend the
/// global `time_budget`. Returns `None` once `now_mono_ns >= budget_deadline_mono_ns`,
/// `Some((deadline, true))` when `budget_deadline_mono_ns` caps the branch
/// sooner than `wall_timeout_ms`, and `Some((deadline, false))` when
/// `wall_timeout_ms` (or unbounded execution) governs the branch.
fn effective_worker_deadline(
    wall_timeout_ms: Option<u64>,
    budget_deadline_mono_ns: Option<u64>,
    now_mono_ns: u64,
    started: Instant,
) -> Option<(Option<Instant>, bool)> {
    let wall_dur = wall_timeout_ms.map(Duration::from_millis);
    let Some(dl_mono) = budget_deadline_mono_ns else {
        return Some((wall_dur.map(|d| started + d), false));
    };
    let rem_ns = dl_mono.saturating_sub(now_mono_ns);
    if rem_ns == 0 {
        return None;
    }
    let rem_dur = Duration::from_nanos(rem_ns);
    match wall_dur {
        Some(w) if w <= rem_dur => Some((Some(started + w), false)),
        _ => Some((Some(started + rem_dur), true)),
    }
}

/// Strips the synthetic host wall-timeout reason from a branch interrupted by
/// the global `time_budget`. Returns `true` if no independent guest failures
/// remain (so the incomplete trial should be discarded), or `false` if a real
/// assertion/exit failure was already observed and must be kept (with
/// `budget_cutoff = true` so reproduction and minimization match it cleanly).
fn discard_budget_only_timeout(outcome: &mut BranchOutcome) -> bool {
    outcome
        .failure_reasons
        .retain(|reason| reason != crate::cluster::CLUSTER_WALL_TIMEOUT_REASON);
    if outcome.failure_reasons.is_empty() {
        true
    } else {
        outcome.passed = false;
        outcome.budget_cutoff = true;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_frame_rejects_non_protocol_stdout() {
        let mut garbage: &[u8] = b"not an explore frame\n";
        let err = read_frame::<_, ExploreResp>(&mut garbage)
            .err()
            .expect("must reject non-protocol stdout");
        assert!(
            err.to_string().contains("invalid explore worker IPC magic"),
            "{err}"
        );
    }

    #[test]
    fn write_and_read_frame_roundtrip() {
        let mut buf = Vec::new();
        write_frame(
            &mut buf,
            &ExploreResp::Ready {
                root_ns: 50_000_000,
                root_step: 42,
                boot_ms: 120,
            },
        )
        .expect("writing a frame");
        let mut slice = buf.as_slice();
        assert!(matches!(
            read_frame::<_, ExploreResp>(&mut slice).expect("reading a frame"),
            Some(ExploreResp::Ready {
                root_ns: 50_000_000,
                root_step: 42,
                boot_ms: 120,
            })
        ));
    }

    /// The worker's results cross the pipe as bincode, which has no field
    /// names: every field must be written, empty or not, for the frame to
    /// read back.
    #[test]
    fn run_results_round_trip_through_the_worker_pipe() {
        let mut errored = BranchOutcome::errored(
            vec![LineageStep {
                from_ns: 5,
                seed: 1,
                schedule: 2,
                buggify: true,
                nemesis: false,
                force_buggify: Vec::new(),
                faults: Vec::new(),
                delayed_faults: Vec::new(),
            }],
            "cluster scheduler made no progress".into(),
        );
        errored.at_ms = 7;
        let mut forced = result(&[(feature(3), 9)], 10);
        forced.coverage.max_values.push((0, 77, 42, 8));
        forced.outcome.lineage = vec![LineageStep {
            from_ns: 1,
            seed: 2,
            schedule: 3,
            buggify: true,
            nemesis: true,
            force_buggify: vec![(42, true)],
            faults: vec![
                BranchFault::Partition {
                    groups: vec![vec![0], vec![1, 2]],
                },
                BranchFault::AsymmetricPartition {
                    blocked: vec![(0, 1)],
                },
                BranchFault::Heal,
                BranchFault::Pause { node: 1 },
            ],
            delayed_faults: vec![
                (100_000_000, BranchFault::Heal),
                (100_000_000, BranchFault::Resume { node: 1 }),
            ],
        }];
        forced.trace = Some(RunTrace {
            reached_fork_boundary: true,
            actual_fork_ns: 10_000_000,
            probes: vec![(10_000_000, 0, "p".into(), 1)],
            edges: vec![(0, 1, 2)],
            nemesis_faults: Vec::new(),
            net_events: vec![
                TracedNetEvent {
                    ns: 10_000_000,
                    fingerprint: 0x1111,
                    summary: "partition".into(),
                    frame_hash: None,
                },
                TracedNetEvent {
                    ns: 11_000_000,
                    fingerprint: 0x2222,
                    summary: "tx".into(),
                    frame_hash: Some(0xdeadbeef),
                },
            ],
            console_lines: vec![TracedLogLine {
                at_ns: 10_500_000,
                node: 0,
                line: "hello".into(),
                line_hash: 0x1234,
                truncated: false,
            }],
            probes_truncated: false,
            edges_truncated: false,
            net_truncated: false,
            log_truncated: false,
        });
        let mut budget_cut = forced.clone();
        budget_cut.outcome.passed = false;
        budget_cut.outcome.budget_cutoff = true;
        budget_cut.outcome.failure_reasons = vec!["node n0: failed assertion x".into()];
        for run in [
            RunResult {
                outcome: errored,
                coverage: RunCoverage::default(),
                trace: None,
            },
            forced,
            budget_cut,
        ] {
            let mut buf = Vec::new();
            write_frame(&mut buf, &ExploreResp::Run(Box::new(Ok(run.clone()))))
                .expect("writing a frame");
            let Some(ExploreResp::Run(back)) =
                read_frame::<_, ExploreResp>(&mut buf.as_slice()).expect("reading a frame")
            else {
                panic!("not a run frame");
            };
            let back = (*back).expect("a run");
            assert_eq!(back.outcome.lineage, run.outcome.lineage);
            assert_eq!(back.outcome.budget_cutoff, run.outcome.budget_cutoff);
            assert_eq!(back.outcome.error, run.outcome.error);
            assert_eq!(back.coverage.features, run.coverage.features);
            assert_eq!(back.coverage.max_values, run.coverage.max_values);
            assert_eq!(
                back.trace.as_ref().map(|t| &t.net_events),
                run.trace.as_ref().map(|t| &t.net_events)
            );
        }
        for deadline in [None, Some(123_456_789)] {
            let mut buf = Vec::new();
            write_frame(
                &mut buf,
                &ExploreReq::Run {
                    steps: vec![(0, "{}".into())],
                    sample_ns: Some(1_000_000),
                    sancov_seen: true,
                    wall_timeout_ms: Some(5_000),
                    budget_deadline_mono_ns: deadline,
                    capture_trace_from_ns: Some(500),
                },
            )
            .expect("writing req frame");
            let Some(ExploreReq::Run {
                budget_deadline_mono_ns,
                capture_trace_from_ns,
                ..
            }) = read_frame::<_, ExploreReq>(&mut buf.as_slice()).expect("reading req frame")
            else {
                panic!("not a run req frame");
            };
            assert_eq!(budget_deadline_mono_ns, deadline);
            assert_eq!(capture_trace_from_ns, Some(500));
        }
        for (eb, mask) in [
            (EdgeBuckets::Presence, vec![true, false]),
            (EdgeBuckets::Afl, Vec::new()),
        ] {
            let mut buf = Vec::new();
            write_frame(
                &mut buf,
                &ExploreReq::Init {
                    nodes: Vec::new(),
                    network_json: "{}".into(),
                    stop_when: StopWhen::All,
                    max_virtual_ns: Some(10_000),
                    stop_at_step: None,
                    slice_ns: 1_000,
                    root_until_ns: 500,
                    warm_until_signal: None,
                    edge_buckets: eb,
                    edge_node_mask: mask.clone(),
                    warm_root: None,
                    save_warm_root: None,
                },
            )
            .expect("writing init frame");
            let Some(ExploreReq::Init {
                edge_buckets,
                edge_node_mask,
                ..
            }) = read_frame::<_, ExploreReq>(&mut buf.as_slice()).expect("reading init frame")
            else {
                panic!("not an init req frame");
            };
            assert_eq!(edge_buckets, eb);
            assert_eq!(edge_node_mask, mask);
        }
    }

    fn config(mode: ExploreMode) -> SearchConfig {
        SearchConfig {
            mode,
            max_branches: 100,
            time_budget: None,
            base_seed: 9,
            template: BranchConfig {
                buggify_enabled: true,
                ..BranchConfig::default()
            },
            sample_ns: Some(1_000_000),
            stop_on_failure: true,
            max_failure_groups: None,
            abort_on_systematic_failure: false,
            wall_timeout: None,
        }
    }

    fn result(features: &[(Feature, u64)], end_ns: u64) -> RunResult {
        RunResult {
            outcome: BranchOutcome {
                seed: 0,
                schedule: 0,
                passed: true,
                stop: ClusterStop::Completed,
                cluster_ns: end_ns,
                cluster_step: 0,
                wall_ms: 0,
                rewind_us: 0,
                pages_rewritten: 0,
                failure_reasons: Vec::new(),
                depth: 0,
                lineage: Vec::new(),
                features: features.len(),
                new_features: 0,
                corpus_entry: None,
                at_ms: 0,
                budget_cutoff: false,
                error: None,
            },
            coverage: RunCoverage {
                features: features.to_vec(),
                ..RunCoverage::default()
            },
            trace: None,
        }
    }

    fn feature(probe: u16) -> Feature {
        Feature {
            node: 0,
            point: Point::Probe(u64::from(probe)),
            bucket: 1,
        }
    }

    /// The first wave branches the root as a flat sweep does; a run joins
    /// the corpus only with a feature no run set, and the next runs fork it
    /// at times along it, after its own fork.
    #[test]
    fn guided_search_keeps_novel_runs_and_forks_them() {
        let cfg = config(ExploreMode::Guided);
        let mut s = Search::new(&cfg, 50, 1, 1);
        let first = s.next_job().expect("a first job");
        assert_eq!(first.parent, None);
        assert_eq!(
            first.lineage,
            [LineageStep {
                from_ns: 50,
                seed: 10,
                schedule: 1,
                buggify: true,
                nemesis: false,
                force_buggify: Vec::new(),
                faults: Vec::new(),
                delayed_faults: Vec::new(),
            }]
        );
        let out = s.take(first, result(&[(feature(1), 60), (feature(2), 900)], 1_000));
        assert_eq!((out.new_features, out.corpus_entry), (2, Some(0)));

        for _ in 0..20 {
            let job = s.next_job().expect("a job");
            assert_eq!(job.parent, Some(0));
            let last = job.lineage.last().expect("a step");
            // At or after where the parent first found something new.
            assert!((60..=1_000).contains(&last.from_ns), "{last:?}");
            assert_ne!(last.seed, 10);
            let again = s.take(job, result(&[(feature(1), 60)], 1_000));
            assert_eq!(again.corpus_entry, None);
        }
        assert_eq!(s.corpus.len(), 1);
        assert_eq!(s.corpus[0].report.picks, 20);
        assert_eq!(s.earliest[&feature(1)], (0, 60));
        assert_eq!(s.earliest[&feature(2)], (0, 900));
    }

    /// Of two features of the same kind, the one whose entry's run took a
    /// tenth the time is picked about ten times as often.
    #[test]
    fn cheap_entries_are_picked_more() {
        let cfg = config(ExploreMode::Guided);
        let mut s = Search::new(&cfg, 0, 0, 1);
        for (probe, wall_ms) in [(1u16, 100u64), (2, 1_000)] {
            let job = s.next_job().expect("a job");
            let mut r = result(&[(feature(probe), 5)], 10);
            r.outcome.wall_ms = wall_ms;
            s.take(job, r);
        }
        let mut picks = [0u32; 2];
        for _ in 0..11_000 {
            picks[s.pick_target(0).1] += 1;
            s.feature_picks.clear();
        }
        assert!(picks[0] > picks[1] * 8, "{picks:?}");
    }

    /// Structured fault mutations stay strictly inside `NemesisConfig`'s
    /// enabled fault types and eligible nodes, and MOpt adaptive weights shift
    /// picks toward the operator discovering new coverage.
    #[test]
    fn fault_mutations_respect_nemesis_and_adapt_weights() {
        let mut cfg = config(ExploreMode::Guided);
        cfg.max_branches = 1_000;
        cfg.template.buggify_enabled = false;
        cfg.template.nemesis = Some(NemesisConfig {
            tick_ns: 50_000_000,
            partition_prob_ppm: 30_000,
            heal_prob_ppm: 450_000,
            crash_prob_ppm: 0,
            restart_prob_ppm: 0,
            max_crashed: 1,
            eligible_nodes: vec![0, 1, 2],
            clog_prob_ppm: 0,
            pause_prob_ppm: 20_000,
            ..NemesisConfig::default()
        });
        let mut s = Search::new(&cfg, 50, 1, 4);
        let first = s.next_job().expect("root");
        s.take(first, result(&[(feature(1), 100)], 1_000));

        let mut saw_partition = false;
        let mut saw_asymmetric = false;
        let mut saw_timed = false;
        let mut saw_heal = false;
        let mut saw_pause = false;
        for _ in 0..300 {
            let job = s.next_job().expect("fork");
            let step = job.lineage.last().expect("step");
            if !step.delayed_faults.is_empty() {
                saw_timed = true;
            }
            for f in step
                .faults
                .iter()
                .chain(step.delayed_faults.iter().map(|(delay_ns, f)| {
                    assert!(*delay_ns > 0, "delayed fault must have positive delay");
                    f
                }))
            {
                match f {
                    BranchFault::Partition { groups } => {
                        saw_partition = true;
                        assert_eq!(groups.len(), 2);
                        assert_eq!(groups[0].len() + groups[1].len(), 4);
                    }
                    BranchFault::AsymmetricPartition { blocked } => {
                        saw_asymmetric = true;
                        assert!(!blocked.is_empty());
                        for &(a, b) in blocked {
                            assert!(
                                [0, 1, 2].contains(&a) && [0, 1, 2].contains(&b) && a != b,
                                "asymmetric pair ({a}, {b}) touched protected node"
                            );
                        }
                    }
                    BranchFault::Heal => saw_heal = true,
                    BranchFault::Pause { node } | BranchFault::Resume { node } => {
                        if matches!(f, BranchFault::Pause { .. }) {
                            saw_pause = true;
                        }
                        assert!([0, 1, 2].contains(node), "protected node {node}");
                    }
                    BranchFault::Crash { .. } | BranchFault::Restart { .. } => {
                        panic!("crash_prob_ppm is 0")
                    }
                    BranchFault::ClogNode { .. } | BranchFault::UnclogAll => {
                        panic!("clog_prob_ppm is 0")
                    }
                    BranchFault::StepClock { .. } => panic!("clock_step_prob_ppm is 0"),
                    BranchFault::SetClockDrift { .. } => panic!("clock_drift_prob_ppm is 0"),
                }
            }
            // Credit `MutOp::Isolate` with wins to verify MOpt adaptation.
            let r = if job.op == Some(MutOp::Isolate) {
                let id = (s.completed_runs as u16).saturating_add(10);
                result(&[(feature(id), 200)], 1_000)
            } else {
                result(&[(feature(1), 100)], 1_000)
            };
            s.take(job, r);
        }
        assert!(
            saw_partition && saw_asymmetric && saw_timed && saw_heal && saw_pause,
            "missing op: part={saw_partition} asym={saw_asymmetric} timed={saw_timed} heal={saw_heal} pause={saw_pause}"
        );
        // After Isolate consistently wins, MOpt picks Isolate more often than
        // Heal or Pause.
        let mut counts: HashMap<MutOp, usize> = HashMap::new();
        for _ in 0..600 {
            let op = s.pick_mut_op(true, false);
            *counts.entry(op).or_insert(0) += 1;
        }
        assert!(
            counts.get(&MutOp::Isolate).copied().unwrap_or(0)
                > counts.get(&MutOp::Heal).copied().unwrap_or(0) * 2,
            "{counts:?}"
        );
    }

    /// A worker whose RAM cache already holds `(entry, t)` gets a cost
    /// discount for that entry and picks it more often than an identical cold
    /// entry.
    #[test]
    fn worker_affinity_prefers_cached_checkpoints() {
        let cfg = config(ExploreMode::Guided);
        let mut s = Search::new(&cfg, 0, 2, 1);
        for probe in [1u16, 2] {
            let job = s.next_job().expect("root");
            let mut r = result(&[(feature(probe), 800)], 1_000);
            r.outcome.wall_ms = 500;
            s.take(job, r);
        }
        s.note_worker_cache(0, 0, 800);
        let mut w0 = [0u32; 2];
        let mut w1 = [0u32; 2];
        for _ in 0..4_000 {
            w0[s.pick_target(0).1] += 1;
            s.feature_picks.clear();
            w1[s.pick_target(1).1] += 1;
            s.feature_picks.clear();
        }
        assert!(w0[0] > w0[1] * 3, "cached worker 0: {w0:?}");
        assert!(
            (w1[0] as i64 - w1[1] as i64).abs() < 600,
            "cold worker 1 should be balanced: {w1:?}"
        );
    }

    #[test]
    fn best_fork_matches_exact_ancestor_and_earlier_time() {
        let s0 = (0u64, "step0".to_string());
        let s1 = (5_000u64, "step1".to_string());
        let s2 = (9_000u64, "step2".to_string());
        let p_a = vec![s0.clone()];
        let p_b = vec![s0.clone(), s1.clone()];
        let p_other = vec![(0u64, "other0".to_string())];
        let forks = vec![
            // Fork 0: prefix [s0], paused at 3_000 (overshot to 3_005)
            ForkMeta {
                prefix: &p_a,
                requested_at_ns: 3_000,
                cluster_ns: 3_005,
            },
            // Fork 1: prefix [s0], exact boundary at 5_000 (overshot to 5_003)
            ForkMeta {
                prefix: &p_a,
                requested_at_ns: 5_000,
                cluster_ns: 5_003,
            },
            // Fork 2: prefix [s0, s1], exact boundary at 9_000 (overshot to 9_002)
            ForkMeta {
                prefix: &p_b,
                requested_at_ns: 9_000,
                cluster_ns: 9_002,
            },
            // Fork 3: unrelated prefix
            ForkMeta {
                prefix: &p_other,
                requested_at_ns: 5_000,
                cluster_ns: 5_000,
            },
        ];

        // Exact depth-1 match hits Fork 1.
        assert_eq!(
            select_best_fork(&forks, &[s0.clone(), (5_000, "child".into())]),
            Some((1, 1))
        );
        // Jittered later time on [s0] at 6_000 reuses Fork 1 (5_003 <= 6_000).
        assert_eq!(
            select_best_fork(&forks, &[s0.clone(), (6_000, "child".into())]),
            Some((1, 1))
        );
        // Slightly earlier than Fork 1's overshoot (5_002 < 5_003) must NOT
        // reuse Fork 1; falls back to Fork 0 (3_005 <= 5_002).
        assert_eq!(
            select_best_fork(&forks, &[s0.clone(), (5_002, "child".into())]),
            Some((0, 1))
        );
        // Depth-2 child of [s0, s1] at 12_000 reuses Fork 2 (deepest prefix).
        assert_eq!(
            select_best_fork(&forks, &[s0.clone(), s1.clone(), (12_000, "grand".into())]),
            Some((2, 2))
        );
        // Depth-2 child at 7_000 (before Fork 2's 9_002) falls back to ancestor Fork 1.
        assert_eq!(
            select_best_fork(&forks, &[s0.clone(), s1.clone(), (7_000, "grand".into())]),
            Some((1, 1))
        );
        // Depth-3 grandchild [s0, s1, s2, s3] reuses Fork 2 at step index 2.
        assert_eq!(
            select_best_fork(&forks, &[s0, s1, s2, (15_000, "great".into())]),
            Some((2, 2))
        );
        // Root-only run (len 1) never matches a fork.
        assert_eq!(select_best_fork(&forks, &[(0, "step0".into())]), None);
    }

    #[test]
    fn worker_cached_ns_credits_ancestor_and_earlier_time() {
        let cfg = config(ExploreMode::Guided);
        let mut s = Search::new(&cfg, 100, 1, 1);
        let root_job = s.next_job().expect("root");
        s.take(root_job, result(&[(feature(1), 5_000)], 10_000));
        // Fork entry 0 at 5_000 to create child entry 1 reaching probe 2 at 8_000.
        let child_job = s.fork_from(0, 5_000, 0);
        s.take(
            child_job,
            result(&[(feature(1), 5_000), (feature(2), 8_000)], 10_000),
        );

        // Cold worker gets root_ns.
        assert_eq!(s.worker_cached_ns(0, 1, 8_000), 100);
        // Caching (parent=0, at=5_000) credits child entry 1 up to 5_000 and
        // jittered forks of entry 0 at 6_500 up to 5_000.
        s.note_worker_cache(0, 0, 5_000);
        assert_eq!(s.worker_cached_ns(0, 0, 6_500), 5_000);
        assert_eq!(s.worker_cached_ns(0, 1, 8_000), 5_000);
        // Caching (parent=1, at=8_000) gives exact hit on entry 1 at 8_000 and
        // preserves ancestor (0, 5_000).
        s.note_worker_cache(1, 1, 8_000);
        assert_eq!(s.worker_cached_ns(1, 1, 8_000), 8_000);
        assert_eq!(s.worker_cached_ns(1, 0, 5_000), 5_000);
    }

    /// A flat sweep numbers seeds and schedules as before, from the root.
    #[test]
    fn flat_search_branches_only_the_root() {
        let cfg = config(ExploreMode::Flat);
        let mut s = Search::new(&cfg, 50, 1, 1);
        for i in 1..=5u64 {
            let job = s.next_job().expect("a job");
            assert_eq!(job.parent, None);
            assert_eq!(
                (
                    job.lineage.len(),
                    job.lineage[0].seed,
                    job.lineage[0].schedule
                ),
                (1, 9 + i, i)
            );
            s.take(job, result(&[(feature(i as u16), 60)], 1_000));
        }
        assert_eq!(s.corpus.len(), 5);
    }

    /// A run Rewind failed to make is reported with its lineage and stops
    /// nothing; the guest's own failure stops the search.
    #[test]
    fn an_errored_run_is_reported_and_the_search_goes_on() {
        let cfg = config(ExploreMode::Flat);
        let mut s = Search::new(&cfg, 0, 1, 1);
        let job = s.next_job().expect("a job");
        let lineage = job.lineage.clone();
        let out = s.take_error(job, "cluster scheduler made no progress".into());
        assert_eq!(out.lineage, lineage);
        assert!(!out.failed());
        assert!(s.next_job().is_some());
    }

    /// The search stops at its run budget and at its first failure.
    #[test]
    fn search_stops_at_budget_and_failure() {
        let mut cfg = config(ExploreMode::Flat);
        cfg.max_branches = 3;
        let mut s = Search::new(&cfg, 0, 1, 1);
        let jobs: Vec<Job> = std::iter::from_fn(|| s.next_job()).collect();
        assert_eq!(jobs.len(), 3);

        let cfg = config(ExploreMode::Flat);
        let mut s = Search::new(&cfg, 0, 1, 1);
        let job = s.next_job().expect("a job");
        let mut failing = result(&[], 10);
        failing.outcome.passed = false;
        s.take(job, failing);
        assert!(s.next_job().is_none());
    }

    /// Finding #1293: a probe-only first branch must never permanently disable
    /// edge sampling; once any branch (or sibling worker) observes a sancov
    /// module, periodic edge sampling stays enabled.
    #[test]
    fn sancov_sampling_recovers_after_probe_only_branch() {
        let mut worker1 = SancovSampling::default();
        let mut worker2 = SancovSampling::default();
        let sample_ns = Some(10_000_000);
        let probe_only = RegionStats::default();
        let with_sancov = RegionStats {
            sancov_modules: 1,
            ..RegionStats::default()
        };

        // Run 0 samples to check for sancov, then sees probe-only.
        assert_eq!(worker1.effective_sample_ns(sample_ns, false), sample_ns);
        worker1.record_run(&probe_only);
        assert_eq!(worker1.effective_sample_ns(sample_ns, false), None);

        // Even if run 1 skips mid-run sampling, observing a dynamically loaded
        // sancov module at run completion immediately turns sampling ON.
        worker1.record_run(&with_sancov);
        assert_eq!(worker1.effective_sample_ns(sample_ns, false), sample_ns);

        // Propagating `cluster_observed = true` enables sampling on worker 2
        // even after worker 2 previously saw a probe-only branch.
        assert_eq!(worker2.effective_sample_ns(sample_ns, false), sample_ns);
        worker2.record_run(&probe_only);
        assert_eq!(worker2.effective_sample_ns(sample_ns, true), sample_ns);
        assert_eq!(worker2.effective_sample_ns(sample_ns, false), sample_ns);

        // Cold roots (`--warm-ms 0`), pre-setup warm roots (`None`), and
        // syscall-capable kernels all keep unconditional sampling on.
        assert!(should_always_sample(0, &[None]));
        assert!(should_always_sample(1_000_000, &[None]));
        let mut with_sc = Coverage::default();
        with_sc.syscalls.arch = rewind_vmm::coverage::SYSCALL_ARCH_X86_64;
        assert!(should_always_sample(10_000_000, &[Some(with_sc)]));
        // Only a post-setup legacy kernel (valid region, syscall arch == 0)
        // falls back to SancovSampling backoff.
        assert!(!should_always_sample(
            10_000_000,
            &[Some(Coverage::default())]
        ));

        // With guest syscall coverage active (or cold root), sampling cadence
        // never backs off after a probe-only branch on a worker regardless of
        // prior worker history or edge masks.
        let mut sc_worker = SancovSampling::default();
        assert_eq!(
            effective_branch_sample_ns(true, true, &mut sc_worker, sample_ns, false),
            sample_ns
        );
        sc_worker.record_run(&probe_only);
        assert_eq!(
            effective_branch_sample_ns(true, true, &mut sc_worker, sample_ns, false),
            sample_ns
        );
        assert_eq!(
            effective_branch_sample_ns(true, false, &mut sc_worker, sample_ns, false),
            sample_ns
        );
    }

    /// Finding #1294: organic rarity checks a point's earliest hit time
    /// (`point_first_ns`), not its final bucket's crossing time, so a probe
    /// first hit at 10ms that later reaches bucket 7 at 90ms is treated as
    /// inherited for a child forked at 50ms.
    #[test]
    fn organic_rarity_uses_point_first_hit_not_final_bucket_time() {
        let cfg = config(ExploreMode::Guided);
        let mut s = Search::new(&cfg, 0, 1, 1);
        let parent_job = s.next_job().expect("root job");

        let p = Point::Probe(1);
        let final_bucket = Feature {
            node: 0,
            point: p,
            bucket: 1 << 7,
        };
        let mut parent_res = result(&[(final_bucket, 90_000_000)], 100_000_000);
        parent_res.coverage.point_first_ns = vec![((0, p), 10_000_000)];
        let out = s.take(parent_job, parent_res);
        assert_eq!(out.corpus_entry, Some(0));
        assert_eq!(s.organic_point_runs.get(&(0, p)), Some(&1));

        // Child forks parent at 50ms and also finishes with probe `p` in bucket 7.
        let child_job = s.fork_from(0, 50_000_000, 0);
        assert_eq!(child_job.lineage.last().unwrap().from_ns, 50_000_000);
        let mut child_res = result(&[(final_bucket, 90_000_000)], 100_000_000);
        child_res.coverage.point_first_ns = vec![((0, p), 10_000_000)];
        s.take(child_job, child_res);

        // `(0, p)` was already hit at 10ms <= 50ms, so the child inherited it and
        // must NOT increment `organic_point_runs[(0, p)]`.
        assert_eq!(s.inherited_point_runs.get(&(0, p)), Some(&1));
        assert_eq!(s.organic_point_runs.get(&(0, p)), Some(&1));
    }

    /// Finding #1295: forced BUGGIFY sites on a child forked at `fork_at` must
    /// only come from sites already drawn in the parent at or before `fork_at`,
    /// never sites drawn later or only seen in unrelated runs.
    #[test]
    fn fork_only_forces_buggify_sites_present_at_fork_time() {
        let cfg = config(ExploreMode::Guided);
        let mut s = Search::new(&cfg, 0, 2, 1);

        // Entry 0: early site at 10ms (active), late site at 80ms (active).
        let j0 = s.next_job().expect("j0");
        let mut r0 = result(&[(feature(1), 20)], 100);
        r0.coverage.buggify_sites = vec![
            DrawnSite {
                hash: 0x1111,
                active: true,
                first_ns: 10,
                until_ns: u64::MAX,
            },
            DrawnSite {
                hash: 0x2222,
                active: true,
                first_ns: 80,
                until_ns: u64::MAX,
            },
        ];
        s.take(j0, r0);

        // Entry 1: unrelated site 0x3333 drawn in another run at 5ms.
        let j1 = s.next_job().expect("j1");
        let mut r1 = result(&[(feature(2), 20)], 100);
        r1.coverage.buggify_sites = vec![DrawnSite {
            hash: 0x3333,
            active: true,
            first_ns: 5,
            until_ns: u64::MAX,
        }];
        s.take(j1, r1);

        // Fork entry 0 at 30ms many times: only 0x1111 may ever be forced;
        // 0x2222 (drawn at 80ms > 30ms) and 0x3333 (never drawn in entry 0)
        // must NEVER appear in `force_buggify`.
        let mut saw_early = false;
        for _ in 0..200 {
            let child = s.fork_from(0, 30, 0);
            let step = child.lineage.last().unwrap();
            for &(hash, _active) in &step.force_buggify {
                assert_eq!(
                    hash, 0x1111,
                    "forced absent BUGGIFY site {hash:#x} at fork_at=30"
                );
                saw_early = true;
            }
        }
        assert!(saw_early, "expected early present site 0x1111 to be forced");
    }

    /// The probe maze (examples/cluster/probe_maze) as the search sees it,
    /// without VMs, so a search's design can be measured in milliseconds.
    ///
    /// Each round the client asks both replicas; they draw their delays when
    /// the request reaches them, 1 ms after it was sent, from the kernel RNG
    /// the lineage step covering that moment seeded; the reply comes 1 ms
    /// after the delay, the client probes "round", and "streak-k" when
    /// replica 2 has now won k rounds running, sleeps 5 ms and goes on. A
    /// run fails at a streak of `depth`. Coverage is sampled every
    /// `sample_ns`, as `run_sampled` does, and a run costs its virtual time
    /// from the root, as replaying its lineage from the root checkpoint does.
    mod sim {
        use super::*;
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;

        const MS: u64 = 1_000_000;
        const ROOT_NS: u64 = 5 * MS;
        const ROUNDS: u64 = 40;
        /// How long the cluster runs a node before the next slice.
        const SLICE_NS: u64 = MS / 2;

        fn mix(mut z: u64) -> u64 {
            z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        /// The draw the step covering `t` makes for round `round`.
        fn draw(lineage: &[LineageStep], t: u64, round: u64) -> u64 {
            let step = lineage
                .iter()
                .rev()
                .find(|s| s.from_ns <= t)
                .unwrap_or(&lineage[0]);
            mix(mix(step.seed ^ step.schedule.rotate_left(32)) ^ round)
        }

        struct Maze {
            depth: u64,
            /// Probes that have nothing to do with the streak, as a real
            /// program has: noise probe i is hit in a round with chance
            /// 1 / (2 + i), so its count, and the bucket it lands in,
            /// varies from run to run.
            noise: u64,
            /// When true, report streak progress via a single continuous
            /// `probe_max("streak", streak)` instead of separate discrete
            /// `streak-k` probes, alongside a constant max-probe and a noisy
            /// random max-probe to verify neither distracts the climb.
            use_max_probe: bool,
        }

        impl Maze {
            fn features(counts: &BTreeMap<u64, u64>) -> Vec<Feature> {
                counts
                    .iter()
                    .map(|(&k, &c)| Feature {
                        node: 0,
                        point: Point::Probe(k),
                        bucket: crate::coverage::bucket(c),
                    })
                    .collect()
            }

            fn run(&self, lineage: &[LineageStep]) -> RunResult {
                // Probe 0 is "round", probe k "streak-k". A probe's count
                // entering a bucket is logged with the time the slice it
                // happened in began, as the coverage region's event log
                // has it.
                let mut counts: BTreeMap<u64, u64> = BTreeMap::new();
                let mut first_seen: HashMap<Feature, u64> = HashMap::new();
                let sample = |t: u64| t / SLICE_NS * SLICE_NS;
                let mut hit = |counts: &mut BTreeMap<u64, u64>, k: u64, t: u64| {
                    let c = counts.entry(k).or_insert(0);
                    *c += 1;
                    let f = Feature {
                        node: 0,
                        point: Point::Probe(k),
                        bucket: crate::coverage::bucket(*c),
                    };
                    first_seen.entry(f).or_insert(sample(t));
                };
                let mut t = ROOT_NS;
                let mut streak = 0;
                let mut best_streak = 0u64;
                let mut best_streak_at = ROOT_NS;
                let mut noisy_max = 0u64;
                let mut noisy_max_at = ROOT_NS;
                let mut failed = false;
                for round in 0..ROUNDS {
                    let at_server = t + MS;
                    let d = draw(lineage, at_server, round);
                    let probe_at = at_server + (d >> 1) % (2 * MS) + MS;
                    hit(&mut counts, 0, probe_at);
                    for i in 0..self.noise {
                        if mix(d ^ (i + 1)).is_multiple_of(2 + i) {
                            hit(&mut counts, 1000 + i, probe_at);
                        }
                    }
                    if self.use_max_probe {
                        let rv = mix(d ^ 0xbeef);
                        if rv > noisy_max {
                            noisy_max = rv;
                            noisy_max_at = sample(probe_at);
                        }
                    }
                    if d & 1 == 1 {
                        streak += 1;
                        if self.use_max_probe {
                            if streak > best_streak {
                                best_streak = streak;
                                best_streak_at = sample(probe_at);
                            }
                        } else {
                            hit(&mut counts, streak, probe_at);
                        }
                    } else {
                        streak = 0;
                    }
                    t = probe_at;
                    if streak >= self.depth {
                        failed = true;
                        break;
                    }
                    t += 5 * MS;
                }
                let features: Vec<(Feature, u64)> = Self::features(&counts)
                    .into_iter()
                    .map(|f| (f, first_seen.get(&f).copied().unwrap_or(t)))
                    .collect();
                let mut point_first: BTreeMap<(u16, Point), u64> = BTreeMap::new();
                for (f, ft) in &first_seen {
                    let e = point_first.entry((f.node, f.point)).or_insert(*ft);
                    *e = (*e).min(*ft);
                }
                let mut r = result(&features, t);
                r.coverage.point_first_ns = point_first.into_iter().collect();
                if self.use_max_probe {
                    r.coverage.max_values.push((0, 9001, best_streak, best_streak_at));
                    // Constant saturated max-probe (like ops_completed = 40).
                    r.coverage.max_values.push((0, 9002, ROUNDS, sample(t)));
                    // Random high-entropy noise max-probe.
                    r.coverage.max_values.push((0, 9003, noisy_max, noisy_max_at));
                }
                r.outcome.wall_ms = (t - ROOT_NS) / MS;
                if failed {
                    r.outcome.passed = false;
                    r.outcome.failure_reasons = vec!["streak".into()];
                }
                r
            }
        }

        /// Runs a search on `workers` simulated workers using the same burst
        /// scheduler as `ExplorePool::search`, until the first failure or
        /// `max_runs`: the runs it took and the virtual milliseconds spent.
        fn search(
            maze: &Maze,
            mode: ExploreMode,
            seed: u64,
            max_runs: usize,
        ) -> (Option<usize>, u64) {
            const WORKERS: usize = 4;
            let cfg = SearchConfig {
                mode,
                max_branches: max_runs,
                time_budget: None,
                base_seed: seed,
                template: BranchConfig::default(),
                sample_ns: Some(20 * MS),
                stop_on_failure: true,
                max_failure_groups: None,
                abort_on_systematic_failure: false,
                wall_timeout: None,
            };
            let mut s = Search::new(&cfg, ROOT_NS, WORKERS, 1);
            let mut bursts: Vec<Option<Burst>> = (0..WORKERS).map(|_| None).collect();
            // Runs under way: (end_clock, order, worker_id).
            let mut running: BinaryHeap<Reverse<(u64, u64, usize)>> = BinaryHeap::new();
            let mut jobs: HashMap<u64, (Job, RunResult)> = HashMap::new();
            let mut order = 0u64;
            let mut start = |s: &mut Search,
                             bursts: &mut [Option<Burst>],
                             running: &mut BinaryHeap<Reverse<(u64, u64, usize)>>,
                             jobs: &mut HashMap<u64, (Job, RunResult)>,
                             wid: usize,
                             clock: u64| {
                let was_hit = bursts[wid]
                    .as_ref()
                    .is_some_and(|b| b.remaining > 0 && b.epoch == s.novel_point_epoch);
                if let Some(job) = s.next_job_in_burst(wid, &mut bursts[wid], FORK_BURST) {
                    let mut r = maze.run(&job.lineage);
                    if was_hit {
                        let fork_at = job.lineage.last().map_or(ROOT_NS, |st| st.from_ns);
                        r.outcome.wall_ms = r.outcome.cluster_ns.saturating_sub(fork_at) / MS;
                    }
                    order += 1;
                    running.push(Reverse((clock + r.outcome.wall_ms.max(1), order, wid)));
                    jobs.insert(order, (job, r));
                }
            };
            for wid in 0..WORKERS {
                start(&mut s, &mut bursts, &mut running, &mut jobs, wid, 0);
            }
            let mut runs = 0;
            while let Some(Reverse((clock, id, wid))) = running.pop() {
                runs += 1;
                let (job, r) = jobs.remove(&id).expect("a run under way");
                if s.take(job, r).failed() {
                    return (Some(runs), clock);
                }
                start(&mut s, &mut bursts, &mut running, &mut jobs, wid, clock);
            }
            (None, 0)
        }

        /// The runs each of 8 seeds took to fail the maze at `depth`, or
        /// None where it had not in 20,000, sorted.
        fn runs_to_fail(
            depth: u64,
            noise: u64,
            use_max_probe: bool,
            mode: ExploreMode,
        ) -> Vec<Option<usize>> {
            let maze = Maze {
                depth,
                noise,
                use_max_probe,
            };
            let mut runs: Vec<Option<usize>> = (1..=8)
                .map(|seed| search(&maze, mode, seed, 20_000).0)
                .collect();
            runs.sort_unstable_by_key(|r| r.unwrap_or(usize::MAX));
            runs
        }

        /// Guided search climbs the maze a streak level at a time where
        /// flat search needs the whole streak in one run: at depth 16 flat
        /// takes thousands of runs and guided about a hundred, and at
        /// depth 20, where flat would take about 100,000 (one run in
        /// 2^21 / 22), guided takes a few hundred even with 100 noise probes.
        /// `cargo nextest run -E 'test(guided_climbs)' --no-capture` prints
        /// the runs.
        #[test]
        fn guided_climbs_the_maze_flat_cannot() {
            let flat16 = runs_to_fail(16, 0, false, ExploreMode::Flat);
            let guided16 = runs_to_fail(16, 0, false, ExploreMode::Guided);
            let guided20 = runs_to_fail(20, 0, false, ExploreMode::Guided);
            eprintln!("depth 16 flat   {flat16:?}");
            eprintln!("depth 16 guided {guided16:?}");
            eprintln!("depth 20 guided {guided20:?}");
            let noisy20 = runs_to_fail(20, 20, false, ExploreMode::Guided);
            let noisy100 = runs_to_fail(20, 100, false, ExploreMode::Guided);
            eprintln!("depth 20 guided,  20 noise probes {noisy20:?}");
            eprintln!("depth 20 guided, 100 noise probes {noisy100:?}");
            let median = |runs: &[Option<usize>]| runs[runs.len() / 2].expect("most seeds fail it");
            assert!(
                median(&guided16) * 10 < median(&flat16),
                "guided {guided16:?} against flat {flat16:?}"
            );
            assert!(median(&guided20) < 500, "{guided20:?}");
            assert!(median(&noisy100) < 500, "{noisy100:?}");
        }

        /// A single continuous `probe_max("streak", streak)` climbs to depth
        /// 20 with zero per-level discrete probes, even alongside 100 noise
        /// probes, a constant saturated max-probe, and a random noise
        /// max-probe.
        #[test]
        fn guided_climbs_with_single_max_probe() {
            let max20 = runs_to_fail(20, 0, true, ExploreMode::Guided);
            let max20_noisy = runs_to_fail(20, 100, true, ExploreMode::Guided);
            eprintln!("depth 20 max-probe (0 noise)   {max20:?}");
            eprintln!("depth 20 max-probe (100 noise) {max20_noisy:?}");
            let median = |runs: &[Option<usize>]| runs[runs.len() / 2].expect("most seeds fail it");
            assert!(median(&max20) < 600, "{max20:?}");
            assert!(median(&max20_noisy) < 800, "{max20_noisy:?}");
        }
    }

    /// Finding #1353: a failed rewind on a cache hit or a failed release on
    /// eviction must NOT remove or orphan the cached `Fork` entry.
    #[test]
    fn fork_cache_preserves_entries_when_rewind_or_release_fails() {
        let mk_steps = |key: u64| vec![(0u64, format!("step-{key}")), (1_000, "child".into())];
        let mk_fork = |key: u64, cp: u64| Fork {
            prefix: vec![(0u64, format!("step-{key}"))],
            requested_at_ns: 1_000,
            cluster_ns: 1_000,
            checkpoint: cp,
            observer: InMemoryJudgeObserver::new(1),
            sampler: Sampler::default(),
            releasing: false,
        };
        let mut cache: ForkCache<u64> = ForkCache::default();
        cache
            .insert_and_evict(mk_fork(10, 100), 2, |_, _| Some(Ok(())))
            .unwrap();
        cache
            .insert_and_evict(mk_fork(20, 200), 2, |_, _| Some(Ok(())))
            .unwrap();
        assert_eq!(cache.entries.len(), 2);

        // Failed cache-hit rewind must leave entry 0 in place (not removed).
        let (idx, _) = cache.best_fork(&mk_steps(10)).expect("key 10 present");
        let err = cache.rewind_hit(idx, |_| -> Result<u64> { bail!("injected rewind failure") });
        assert!(err.is_err());
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.entries[0].checkpoint, 100);
        assert_eq!(cache.entries[1].checkpoint, 200);

        // Subsequent retry succeeds and promotes key 10 to MRU.
        let (val, _, _) = cache.rewind_hit(0, |cp| Ok(cp + 1)).unwrap();
        assert_eq!(val, 101);
        assert_eq!(cache.entries[0].checkpoint, 200);
        assert_eq!(cache.entries[1].checkpoint, 100);

        // Failed eviction release must NOT remove LRU entry (key 20, cp 200),
        // must mark it releasing so lookups skip it, and subsequent evictions
        // must retry releasing it and drain back down to `max_kept`.
        let mut seen_evict = None;
        let err = cache.insert_and_evict(mk_fork(30, 300), 2, |old, _| {
            seen_evict = Some(old);
            Some(Err(anyhow!("injected release failure")))
        });
        assert!(err.is_err());
        assert_eq!(seen_evict, Some(200));
        assert_eq!(
            cache.entries.iter().map(|f| f.checkpoint).collect::<Vec<_>>(),
            vec![200, 100, 300],
            "LRU checkpoint 200 must remain tracked after failed release"
        );
        assert!(
            cache.best_fork(&mk_steps(20)).is_none(),
            "releasing LRU entry must not be selected for rewind"
        );

        let mut released_order = Vec::new();
        cache
            .insert_and_evict(mk_fork(40, 400), 2, |old, _| {
                released_order.push(old);
                Some(Ok(()))
            })
            .expect("retry eviction drains both 200 and 100");
        assert_eq!(released_order, vec![200, 100]);
        assert_eq!(
            cache.entries.iter().map(|f| f.checkpoint).collect::<Vec<_>>(),
            vec![300, 400]
        );
    }

    /// Finding #1359: a BUGGIFY site drawn on boot 1 before a crash at t=30ms
    /// has its live interval capped before boot 2, so `fork_from` can select it
    /// at t=20ms (boot 1) but never selects it at t=40ms (boot 2).
    #[test]
    fn dead_boot_buggify_site_is_not_selected_after_crash_and_reboot() {
        let site_b1 = 0xaaaa_u64;
        let site_b2 = 0xbbbb_u64;
        let cov_with = |hashes: &[u64]| -> Coverage {
            let mut c = Coverage::default();
            for &h in hashes {
                c.sites.insert(
                    h,
                    rewind_vmm::coverage::Site {
                        hash: h,
                        name: None,
                        kind: KIND_BUGGIFY,
                        state: STATE_ACTIVE,
                        calls: 1,
                        hits: 0,
                    },
                );
            }
            c
        };

        let mut sampler = Sampler::default();
        // Boot 1 (vm_gen = 1): site_b1 live at 10ms and 20ms.
        sampler.record_live_buggify(10_000_000, &[1], &[Some(cov_with(&[site_b1]))]);
        sampler.record_live_buggify(20_000_000, &[1], &[Some(cov_with(&[site_b1]))]);
        // Crash at 30ms: node 0 has no live VM.
        sampler.record_live_buggify(30_000_000, &[1], &[None]);
        // Boot 2 (vm_gen = 2): fresh region at 40ms with no BUGGIFY sites yet.
        sampler.record_live_buggify(40_000_000, &[2], &[Some(cov_with(&[]))]);
        // Boot 2 draws site_b2 at 50ms and stays live through run end at 60ms.
        sampler.record_live_buggify(50_000_000, &[2], &[Some(cov_with(&[site_b2]))]);
        let drawn =
            sampler.finish_live_buggify(60_000_000, &[2], &[Some(cov_with(&[site_b2]))]);

        assert_eq!(
            drawn,
            vec![
                DrawnSite {
                    hash: site_b1,
                    active: true,
                    first_ns: 10_000_000,
                    until_ns: 20_000_001,
                },
                DrawnSite {
                    hash: site_b2,
                    active: true,
                    first_ns: 50_000_000,
                    until_ns: u64::MAX,
                },
            ]
        );

        let cfg = config(ExploreMode::Guided);
        let mut s = Search::new(&cfg, 0, 1, 1);
        let j0 = s.next_job().expect("j0");
        let mut r0 = result(&[(feature(1), 20_000_000)], 60_000_000);
        r0.coverage.buggify_sites = drawn;
        s.take(j0, r0);

        // Forking at t=20ms (boot 1) can select site_b1 and never site_b2.
        let mut saw_b1_at_20 = false;
        for _ in 0..200 {
            let child = s.fork_from(0, 20_000_000, 0);
            for &(h, _) in &child.lineage.last().unwrap().force_buggify {
                assert_eq!(h, site_b1);
                saw_b1_at_20 = true;
            }
        }
        assert!(saw_b1_at_20, "expected boot 1 site to be eligible at t=20ms");

        // Forking at t=40ms (boot 2, before site_b2) must NEVER force any site.
        for _ in 0..200 {
            let child = s.fork_from(0, 40_000_000, 0);
            assert!(
                child.lineage.last().unwrap().force_buggify.is_empty(),
                "dead boot 1 site must never be forced at t=40ms: {:?}",
                child.lineage.last().unwrap().force_buggify
            );
        }

        // Forking at t=55ms (boot 2, after site_b2) selects only site_b2.
        let mut saw_b2_at_55 = false;
        for _ in 0..200 {
            let child = s.fork_from(0, 55_000_000, 0);
            for &(h, _) in &child.lineage.last().unwrap().force_buggify {
                assert_eq!(h, site_b2);
                saw_b2_at_55 = true;
            }
        }
        assert!(saw_b2_at_55, "expected boot 2 site to be eligible at t=55ms");
    }

    /// Finding #1362: `--record-failure` skips lineages or branch overrides
    /// that single-run recording cannot represent, propagates the failing
    /// Finding #1424: failure recording must verify exact failure equivalence
    /// (matching failing node, assertion/exit status, and stop failure reason)
    /// rather than accepting any arbitrary failed verdict, and
    /// `lineage_step_branch` must preserve every step override including
    /// `force_buggify`, `jitter_ns`, `link_overrides`, and `disk_faults`.
    #[test]
    fn recorded_matches_failure_requires_exact_failure_equivalence() {
        let mut explored_assert = result(&[], 100_000_000).outcome;
        explored_assert.passed = false;
        explored_assert.failure_reasons =
            vec!["node db: step 120: assertion 'linearizable' failed".into()];

        // Exact same assertion failure matches.
        assert!(recorded_matches_failure(
            &ClusterVerdict::Failed {
                reasons: vec!["node db: step 120: assertion 'linearizable' failed".into()],
            },
            &explored_assert,
        ));

        // Assertion failure vs. wall-clock timeout does NOT match.
        assert!(!recorded_matches_failure(
            &ClusterVerdict::Failed {
                reasons: vec!["cluster timed out on host wall clock".into()],
            },
            &explored_assert,
        ));

        // Different failed assertion name does NOT match.
        assert!(!recorded_matches_failure(
            &ClusterVerdict::Failed {
                reasons: vec!["node db: step 120: assertion 'other-invariant' failed".into()],
            },
            &explored_assert,
        ));

        // Node 0 nonzero exit vs. node 1 nonzero exit does NOT match.
        let mut node0_exit = result(&[], 100_000_000).outcome;
        node0_exit.passed = false;
        node0_exit.failure_reasons = vec!["node n0: exited with code 1".into()];
        assert!(!recorded_matches_failure(
            &ClusterVerdict::Failed {
                reasons: vec!["node n1: exited with code 1".into()],
            },
            &node0_exit,
        ));
        assert!(recorded_matches_failure(
            &ClusterVerdict::Failed {
                reasons: vec!["node n0: exited with code 1".into()],
            },
            &node0_exit,
        ));

        // Passing or unfinished verdicts never match.
        assert!(!recorded_matches_failure(&ClusterVerdict::Passed, &explored_assert));
        assert!(!recorded_matches_failure(&ClusterVerdict::Unfinished, &explored_assert));

        // `lineage_step_branch` preserves forced BUGGIFY sites, disk faults,
        // jitter, link overrides, and toggles nemesis/buggify per step.
        let template = BranchConfig {
            seed: 1,
            schedule: 1,
            fault_window: 50_000_000..u64::MAX,
            jitter_ns: Some(250_000),
            nemesis: Some(NemesisConfig {
                tick_ns: 100_000_000,
                partition_prob_ppm: 150_000,
                heal_prob_ppm: 250_000,
                crash_prob_ppm: 100_000,
                restart_prob_ppm: 300_000,
                max_crashed: 1,
                eligible_nodes: vec![0],
                ..NemesisConfig::default()
            }),
            buggify_enabled: true,
            link_overrides: vec![LinkOverride {
                from: 0,
                to: 1,
                latency_ns: Some(5_000_000),
                jitter_ns: None,
                drop_ppm: Some(10_000),
                duplicate_ppm: None,
            }],
            disk_faults: Some(DiskFaultConfig {
                io_error_ppm: 50_000,
                ..DiskFaultConfig::default()
            }),
            force_buggify: Vec::new(),
            faults: Vec::new(),
            delayed_faults: Vec::new(),
        };
        let step = LineageStep {
            from_ns: 75_000_000,
            seed: 42,
            schedule: 7,
            buggify: true,
            nemesis: false,
            force_buggify: vec![(0x1234, true)],
            faults: vec![BranchFault::Heal],
            delayed_faults: vec![(50_000_000, BranchFault::Resume { node: 0 })],
        };
        let branch = lineage_step_branch(&template, &step);
        assert_eq!(branch.seed, 42);
        assert_eq!(branch.schedule, 7);
        assert!(branch.buggify_enabled);
        assert!(branch.nemesis.is_none());
        assert_eq!(branch.force_buggify, vec![(0x1234, true)]);
        assert_eq!(branch.faults, vec![FaultKind::Heal]);
        assert_eq!(
            branch.delayed_faults,
            vec![(50_000_000, FaultKind::Resume { node: 0 })]
        );
        assert_eq!(branch.jitter_ns, Some(250_000));
        assert_eq!(branch.link_overrides.len(), 1);
        assert!(branch.disk_faults.as_ref().is_some_and(DiskFaultConfig::is_active));
    }

    /// Finding #1426: failed worker startup (child exits with EOF or stays
    /// alive without speaking `Ready`) must kill and reap the child process
    /// before returning so zero zombies remain.
    #[test]
    fn failed_worker_startup_reaps_child_without_leaving_zombies() {
        let true_bin = ["/usr/bin/true", "/bin/true"]
            .into_iter()
            .map(PathBuf::from)
            .find(|p| p.exists())
            .expect("system `true` binary");
        let sleep_bin = ["/bin/sleep", "/usr/bin/sleep"]
            .into_iter()
            .map(PathBuf::from)
            .find(|p| p.exists())
            .expect("system `sleep` binary");

        // Case 1: `WorkerHandle::spawn_and_init` against a process that exits
        // immediately with EOF returns Err and leaves no unreaped handle.
        let base_cfg = ClusterConfig {
            nodes: Vec::new(),
            network: NetSwitchConfig::default(),
            stop_when: StopWhen::All,
            max_virtual_ns: None,
            stop_at_step: None,
            slice_ns: 1_000_000,
            parallel: false,
        };
        let err = WorkerHandle::spawn_and_init(
            &true_bin,
            &base_cfg,
            0,
            None,
            None,
            EdgeBuckets::default(),
            Vec::new(),
            None,
            None,
        )
        .map_err(WorkerInitError::into_anyhow)
        .err()
        .expect("EOF worker must fail startup");
        assert!(
            err.to_string().contains("exited unexpectedly during init")
                || err.to_string().contains("Broken pipe"),
            "unexpected error: {err:#}"
        );

        // Case 2: unready WorkerHandle holding a child that already exited
        // (would become a zombie if dropped without `wait()`).
        let mut child_eof = Command::new(&true_bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn true");
        let pid_eof = child_eof.id();
        let stdin_eof = child_eof.stdin.take().unwrap();
        let stdout_eof = child_eof.stdout.take().unwrap();
        let mut handle_eof = WorkerHandle {
            child: child_eof,
            stdin: Some(BufWriter::new(stdin_eof)),
            stdout: BufReader::new(stdout_eof),
            ready: false,
            boot_ms: 0,
            root_ns: 0,
        };
        assert!(read_frame::<_, ExploreResp>(&mut handle_eof.stdout).unwrap().is_none());
        drop(handle_eof);
        // `process_alive` stays true for unreaped zombies (both `/proc/<pid>` on
        // Linux and `kill(pid, 0)` on macOS) and turns false only once reaped.
        assert!(
            !rewind_vmm::process_alive(pid_eof),
            "exited worker child {pid_eof} was not reaped"
        );

        // Case 3: unready WorkerHandle holding a hung child (`sleep 60`) must
        // kill and reap it promptly on Drop without hanging or leaving a zombie.
        let mut child_hung = Command::new(&sleep_bin)
            .arg("60")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn sleep");
        let pid_hung = child_hung.id();
        let stdin_hung = child_hung.stdin.take().unwrap();
        let stdout_hung = child_hung.stdout.take().unwrap();
        let handle_hung = WorkerHandle {
            child: child_hung,
            stdin: Some(BufWriter::new(stdin_hung)),
            stdout: BufReader::new(stdout_hung),
            ready: false,
            boot_ms: 0,
            root_ns: 0,
        };
        let t0 = Instant::now();
        drop(handle_hung);
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "dropping unready WorkerHandle hung waiting for child"
        );
        assert!(
            !rewind_vmm::process_alive(pid_hung),
            "hung worker child {pid_hung} was not killed/reaped"
        );
    }

    /// Finding #1365: warm-up failed assertions and exit marks recorded into
    /// `root_observer` must survive cloning onto every root rewind and fail
    /// the branch verdict even if the branch exits cleanly afterward.
    #[test]
    fn warmup_observer_preserves_pre_root_assertions_and_exits() {
        use rewind_vmm::cluster::ClusterObserver;

        const REC_MARK: u16 = 10;
        let mk_mark_record = |pid: u32, tid: u32, text: &[u8]| -> Vec<u8> {
            let len = (28 + text.len()) as u32;
            let mut rec = Vec::with_capacity(len as usize);
            rec.extend_from_slice(&len.to_le_bytes());
            rec.extend_from_slice(&REC_MARK.to_le_bytes());
            rec.extend_from_slice(&0u16.to_le_bytes()); // flags
            rec.extend_from_slice(&pid.to_le_bytes());
            rec.extend_from_slice(&tid.to_le_bytes());
            rec.extend_from_slice(&0u32.to_le_bytes()); // aux
            rec.extend_from_slice(&1_000u64.to_le_bytes()); // ns
            rec.extend_from_slice(text);
            rec
        };

        let mut root_observer = InMemoryJudgeObserver::new(2);
        // Simulate a failed SDK assertion on service node 0 during warm-up.
        let rec = mk_mark_record(10, 10, b"rewind-sdk 1 always fail warmup-invariant bad=1");
        root_observer.node_record(0, 5, &rec);

        // Simulate service node 0 exiting with non-zero status during warm-up.
        let exit_rec = mk_mark_record(
            rewind_init::INIT_PID,
            rewind_init::INIT_PID,
            b"rewind-exit 7",
        );
        root_observer.node_record(0, 6, &exit_rec);

        // Two independent branches clone `root_observer` and drain assertions
        // with `std::mem::take` just like `WarmCluster::run`.
        for _ in 0..2 {
            let mut branch_obs = root_observer.clone();
            let assertions = std::mem::take(&mut branch_obs.failed_assertions[0]);
            assert_eq!(assertions.len(), 1);
            assert_eq!(branch_obs.statuses[0], Some(7));
            let verdict = judge_cluster_node_with_assertions(
                NodeRole::Service,
                StopWhen::Driver,
                ClusterStop::Completed,
                branch_obs.statuses[0],
                false,
                assertions,
            );
            assert!(
                matches!(verdict, Verdict::Failed { .. }),
                "branch verdict must fail on warm-up assertion: {verdict:?}"
            );
        }
    }

    /// Finding #1365 (real KVM): an assertion failure emitted during warm-up
    /// before `root_until_ns` must stay visible in every branch run by
    /// `WarmCluster`, even when the guest exits 0 after the checkpoint.
    #[cfg(target_os = "linux")]
    #[test]
    fn warm_cluster_preserves_warmup_assertion_in_kvm_branches() {
        let Ok(kvm) = rewind_vmm::kvm::open() else {
            return;
        };
        let Ok(guest) = Guest::from_env() else {
            return;
        };
        let cpu = rewind_vmm::cpu::default_model(&kvm).expect("default cpu model");
        let seq = std::process::id();
        let dir = std::env::temp_dir().join(format!("rewind-warmup-assert-{seq}"));
        let root_dir = dir.join("root");
        let home_dir = dir.join("home");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&root_dir).expect("create root dir");

        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
        let status = Command::new(&cc)
            .args(["-static", "-O2", "-o"])
            .arg(root_dir.join("cov_probes"))
            .arg("-I")
            .arg(repo.join("sdk/c"))
            .arg(repo.join("crates/rewind-core/tests/guest/cov_probes.c"))
            .status()
            .expect("compile cov_probes");
        assert!(status.success(), "{cc} failed compiling cov_probes");

        let home = Home::at(home_dir).expect("create home");
        let spec = ClusterSpecFile {
            name: "warmup-assert-test".into(),
            mem_mib: Some(128),
            cores: Some(1),
            stop_when: Some("driver".into()),
            max_virtual_ms: Some(10_000),
            slice_us: None,
            packages: Vec::new(),
            network: rewind_trace::cluster::NetworkSpecFile {
                subnet: Some("10.0.0.0/24".into()),
                latency_ms: None,
                latency_us: Some(1_000),
                jitter_ms: None,
                jitter_us: None,
                drop_ppm: None,
                duplicate_ppm: None,
                links: Vec::new(),
            },
            faults: Vec::new(),
            nemesis: None,
            nodes: vec![rewind_trace::cluster::NodeSpecFile {
                name: "n1".into(),
                ip: Some("10.0.0.1".into()),
                root: Some(root_dir.clone()),
                packages: Vec::new(),
                cwd: None,
                command: vec!["/cov_probes".into(), "warmup-fail".into()],
                env: Vec::new(),
                uid: None,
                gid: None,
                mem_mib: Some(128),
                cores: Some(1),
                clock_skew_ms: 0,
                clock_drift_ppm: 0,
                role: Some("driver".into()),
                zone: None,
                rack: None,
                dc: None,
                display: false,
                display_width: None,
                display_height: None,
                disk_mib: None,
                disk_image: None,
                disk_mount: None,
                nested_kvm: false,
                files: Vec::new(),
            }],
        };
        let src = serde_json::to_string(&spec).expect("encode spec");
        let opts = ClusterRunOptions {
            seed: 7,
            epoch: Some(1_700_000_000),
            cpu,
            clock: ClockSource::Exits,
            keyframes: Keyframes::Skip,
            ..ClusterRunOptions::default()
        };
        let mut prep = crate::cluster::prepare_cluster(
            &home,
            &guest,
            &spec,
            Path::new("."),
            &src,
            &opts,
        )
        .expect("prepare");
        prep.cluster_config.parallel = false;

        // Warm up past the assertion (emitted immediately) while the guest is
        // still inside its 120ms sleep.
        let (mut warm, _) = WarmCluster::boot(
            prep.cluster_config,
            50_000_000,
            None,
            EdgeBuckets::default(),
            Vec::new(),
            None,
            None,
        )
            .expect("warm boot");
        assert!(
            !warm.root_observer.failed_assertions[0].is_empty(),
            "root_observer must capture pre-root failed assertion"
        );

        for seed in [11u64, 12] {
            let b = BranchConfig {
                seed,
                schedule: seed,
                ..BranchConfig::default()
            };
            let raw = vec![(warm.root_ns, serde_json::to_string(&b).unwrap())];
            let res = warm
                .run(&raw, None, false, Some(30_000), None, None)
                .expect("branch run");
            assert!(
                !res.outcome.passed,
                "branch with seed {seed} must fail due to warm-up assertion"
            );
            assert!(
                res.outcome
                    .failure_reasons
                    .iter()
                    .any(|r| r.contains("warmup-invariant")),
                "missing warmup-invariant in {:?}",
                res.outcome.failure_reasons
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_cross_node_pairs_respects_window_and_canonicalizes() {
        use rewind_vmm::coverage::Event;

        let mut c0 = Coverage::default();
        c0.events.push(Event {
            hash: 100,
            bucket: 1,
            time_ns: 10_000_000,
        });
        c0.events.push(Event {
            hash: 200,
            bucket: 1,
            time_ns: 120_000_000,
        });

        let mut c1 = Coverage::default();
        c1.events.push(Event {
            hash: 200,
            bucket: 1,
            time_ns: 40_000_000,
        });
        c1.events.push(Event {
            hash: 100,
            bucket: 1,
            time_ns: 100_000_000,
        });

        // Node 2 fires well outside the 50ms window after 120ms.
        let mut c2 = Coverage::default();
        c2.events.push(Event {
            hash: 300,
            bucket: 1,
            time_ns: 300_000_000,
        });

        let pairs = extract_cross_node_pairs(
            &[Some(c0), Some(c1), Some(c2)],
            &[],
            &[],
            CONCURRENT_PAIR_WINDOW_NS,
        );
        assert_eq!(
            pairs,
            vec![
                (0, 100, 1, 200, 40_000_000, 1),
                (0, 200, 1, 100, 120_000_000, 0),
            ],
            "distinct per-node assignments ((0:100, 1:200) vs (0:200, 1:100)) stay distinct, \
             and out-of-window events do not pair"
        );
    }

    #[test]
    fn extract_cross_node_pairs_preserves_tied_order_and_resets_across_crashes() {
        use rewind_vmm::coverage::Event;

        // Node 0 emits hash 500 then hash 100 at the SAME timestamp 10ms;
        // emission order must keep 100 as node 0's active phase rather than
        // sorting by hash (#1559).
        let mut c0 = Coverage::default();
        c0.events.push(Event {
            hash: 500,
            bucket: 1,
            time_ns: 10_000_000,
        });
        c0.events.push(Event {
            hash: 100,
            bucket: 1,
            time_ns: 10_000_000,
        });

        let mut c1 = Coverage::default();
        c1.events.push(Event {
            hash: 900,
            bucket: 1,
            time_ns: 20_000_000,
        });

        let pairs = extract_cross_node_pairs(
            &[Some(c0.clone()), Some(c1.clone())],
            &[],
            &[],
            50_000_000,
        );
        assert_eq!(
            pairs,
            vec![(0, 100, 1, 900, 20_000_000, 1)],
            "node 0's latest emitted probe at tied timestamp must win over higher hash"
        );

        // If node 0 crashes at the EXACT SAME timestamp 10ms as its pre-crash
        // probes, Crash must sort AFTER the pre-crash probes so the dead node
        // never pairs with node 1 at 20ms (#1560, #1574).
        let after_equal_time_crash = extract_cross_node_pairs(
            &[Some(c0.clone()), Some(c1.clone())],
            &[],
            &[(10_000_000, 0, LifecycleResetKind::Crash)],
            50_000_000,
        );
        assert!(
            after_equal_time_crash.is_empty(),
            "equal-time NodeCrash must clear pre-crash phase: {after_equal_time_crash:?}"
        );

        // If node 0 crashes at 10ms, restarts at 15ms, and re-emits probe 100
        // in its fresh boot (present in live_coverage even if merged coverage
        // suppressed bucket 1), it must pair with node 1 at 20ms (#1574).
        let mut live0 = Coverage::default();
        live0.events.push(Event {
            hash: 100,
            bucket: 1,
            time_ns: 18_000_000,
        });
        let after_restart = extract_cross_node_pairs(
            &[Some(c0), Some(c1.clone())],
            &[Some(live0), Some(c1)],
            &[
                (10_000_000, 0, LifecycleResetKind::Crash),
                (15_000_000, 0, LifecycleResetKind::Restart),
            ],
            50_000_000,
        );
        assert_eq!(
            after_restart,
            vec![(0, 100, 1, 900, 20_000_000, 1)],
            "post-restart repeated probe in live_coverage must pair with live peer"
        );

        // Peer reboot count must NOT reorder equal-time probes vs crashes (#1590):
        // Node 0 rebooted twice before t=50ms; Node 1 never rebooted and both
        // emit at t=50ms right before Node 1 crashes at t=50ms. Node 0 and Node 1
        // must still pair at t=50ms before Node 1's crash takes effect.
        let mut r0 = Coverage::default();
        r0.events.push(Event {
            hash: 111,
            bucket: 1,
            time_ns: 50_000_000,
        });
        let mut r1 = Coverage::default();
        r1.events.push(Event {
            hash: 222,
            bucket: 1,
            time_ns: 50_000_000,
        });
        let peer_reboots = extract_cross_node_pairs(
            &[Some(r0.clone()), Some(r1.clone())],
            &[Some(r0), Some(r1)],
            &[
                (10_000_000, 0, LifecycleResetKind::Crash),
                (12_000_000, 0, LifecycleResetKind::Restart),
                (20_000_000, 0, LifecycleResetKind::Crash),
                (22_000_000, 0, LifecycleResetKind::Restart),
                (50_000_000, 1, LifecycleResetKind::Crash),
            ],
            50_000_000,
        );
        assert_eq!(
            peer_reboots,
            vec![(0, 111, 1, 222, 50_000_000, 1)],
            "peer reboot count must not push node 0's equal-time probe behind node 1's crash (#1590)"
        );
    }

    #[test]
    fn secondary_frontier_evicts_stale_common_pairs_and_readmits_newly_rare_ones() {
        let mut cfg = config(ExploreMode::Guided);
        cfg.max_branches = 400;
        let mut s = Search::new(&cfg, 0, 1, 3);

        // First run populates MAX_SECONDARY_FRONTIER_INSTRUMENTED pairs
        // involving node 0 probe hash 10 (which will become common).
        let j0 = s.next_job().expect("j0");
        let mut r0 = result(&[(feature(1), 10_000_000), (feature(10), 10_000_000)], 100_000_000);
        for i in 0..(MAX_SECONDARY_FRONTIER_INSTRUMENTED as u64) {
            r0.coverage
                .cross_node_pairs
                .push((0, 10, 1, 100 + i, 20_000_000, 0));
        }
        s.take(j0, r0);
        assert_eq!(s.secondary_frontier.len(), MAX_SECONDARY_FRONTIER_INSTRUMENTED);

        // Repeat probe 10 on node 0 across enough runs that it becomes common,
        // evicting all (0:10, 1:100+i) pairs, then emit a brand-new rare pair
        // (0:7777, 1:8888) (#1558).
        for _ in 0..6 {
            let j = s.next_job().expect("job");
            let r = result(&[(feature(10), 10_000_000)], 100_000_000);
            s.take(j, r);
        }
        let j_rare = s.next_job().expect("j_rare");
        let mut r_rare = result(
            &[
                (feature(7777), 12_000_000),
                (
                    Feature {
                        node: 1,
                        point: Point::Probe(8888),
                        bucket: 1,
                    },
                    14_000_000,
                ),
            ],
            100_000_000,
        );
        r_rare
            .coverage
            .cross_node_pairs
            .push((0, 7777, 1, 8888, 14_000_000, 1));
        s.take(j_rare, r_rare);
        assert!(
            s.secondary_frontier
                .contains_key(&SecondaryKey::CrossNodePair {
                    lo_node: 0,
                    lo_hash: 7777,
                    hi_node: 1,
                    hi_hash: 8888,
                }),
            "newly discovered rare pair must not be crowded out by stale common pairs"
        );
        assert!(
            !s.secondary_frontier
                .contains_key(&SecondaryKey::CrossNodePair {
                    lo_node: 0,
                    lo_hash: 10,
                    hi_node: 1,
                    hi_hash: 100,
                }),
            "stale common pair must be evicted"
        );

        // Run many additional branches without probe 10 so probe 10 drops back
        // below the 25% rarity threshold, then emit (0:10, 1:100) again: it
        // must be re-admitted to secondary_frontier even though it was
        // previously seen and evicted (#1579).
        for _ in 0..30 {
            let j = s.next_job().expect("job");
            let r = result(&[(feature(1), 10_000_000)], 100_000_000);
            s.take(j, r);
        }
        let j_readmit = s.next_job().expect("j_readmit");
        let mut r_readmit = result(&[(feature(10), 10_000_000)], 100_000_000);
        r_readmit
            .coverage
            .cross_node_pairs
            .push((0, 10, 1, 100, 20_000_000, 0));
        s.take(j_readmit, r_readmit);
        assert!(
            s.secondary_frontier
                .contains_key(&SecondaryKey::CrossNodePair {
                    lo_node: 0,
                    lo_hash: 10,
                    hi_node: 1,
                    hi_hash: 100,
                }),
            "previously evicted pair must re-enter secondary_frontier when rare again (#1579)"
        );
    }

    #[test]
    fn uninstrumented_switch_coverage_drives_guided_search() {
        let mut cfg = config(ExploreMode::Guided);
        cfg.max_branches = 80;
        let mut s = Search::new(&cfg, 0, 2, 3);

        let mut saw_secondary_fork = false;
        let mut max_depth = 0usize;
        while let Some(job) = s.next_job() {
            let depth = job.lineage.len().saturating_sub(1);
            max_depth = max_depth.max(depth);
            if matches!(job.target, Some(Target::Secondary(SecondaryKey::SwitchSig(_)))) {
                saw_secondary_fork = true;
            }
            let mut r = result(&[], 100_000_000);
            // Every new depth unlocks a distinct switch signature.
            let sig = 0x1000 + (depth as u64) * 100 + (job.lineage.last().unwrap().seed % 3);
            r.coverage.switch_sigs.push((sig, 20_000_000 + depth as u64 * 10_000_000, 0));
            s.take(job, r);
        }
        let finished = s.finish();
        assert!(
            saw_secondary_fork,
            "uninstrumented cluster must fork on black-box NetSwitch signatures"
        );
        assert!(
            max_depth >= 2,
            "black-box switch coverage must climb deeper lineages (got depth {max_depth})"
        );
        assert!(finished.switch_features >= 3);
        assert!(!finished.corpus.is_empty());
    }

    #[test]
    fn secondary_pool_does_not_preempt_or_dilute_rare_primary_probes() {
        let mut cfg = config(ExploreMode::Guided);
        cfg.max_branches = 400;
        let mut s = Search::new(&cfg, 0, 1, 3);

        // Seed 1 rare primary probe + 1 common primary probe + > MAX_SECONDARY_FRONTIER_INSTRUMENTED
        // cross-node pairs + switch sigs (switch sigs must stay out of secondary_frontier
        // once primary probes exist).
        let j0 = s.next_job().expect("j0");
        let mut r0 = result(&[(feature(1), 10_000_000), (feature(2), 15_000_000)], 100_000_000);
        for i in 0..(MAX_SECONDARY_FRONTIER_INSTRUMENTED as u64 + 64) {
            r0.coverage
                .cross_node_pairs
                .push((0, 10, 1, 20 + i, 20_000_000, 0));
            r0.coverage.switch_sigs.push((i + 1, 20_000_000, 0));
        }
        s.take(j0, r0);
        assert_eq!(
            s.secondary_frontier.len(),
            MAX_SECONDARY_FRONTIER_INSTRUMENTED,
            "secondary frontier must respect MAX_SECONDARY_FRONTIER_INSTRUMENTED cap"
        );
        assert!(
            s.secondary_frontier
                .keys()
                .all(|k| matches!(k, SecondaryKey::CrossNodePair { .. })),
            "raw SwitchSig entries must not enter secondary_frontier when primary probes exist"
        );

        // Make feature(1) common across 10 runs while feature(2) stays rare,
        // injecting a brand-new secondary pair each run; novel_point_epoch must NOT bump.
        let epoch_before = s.novel_point_epoch;
        for step in 0..10u64 {
            let j = s.next_job().expect("job");
            let mut r = result(&[(feature(1), 10_000_000)], 100_000_000);
            r.coverage
                .cross_node_pairs
                .push((0, 1000 + step, 1, 2000 + step, 30_000_000, 1));
            s.take(j, r);
        }
        assert_eq!(
            s.novel_point_epoch, epoch_before,
            "secondary pairs/switch sigs must not preempt active primary probe bursts"
        );

        // Sample 160 target picks while rare primary probe exists: primary probes keep >= 75%.
        let mut primary_picks = 0usize;
        let mut secondary_picks = 0usize;
        for _ in 0..160 {
            let (target, _, _, _) = s.pick_target(0);
            match target {
                Target::Feature(_) => primary_picks += 1,
                Target::Secondary(_) => secondary_picks += 1,
                Target::Max { .. } => {}
            }
        }
        assert!(
            primary_picks >= 120,
            "rare primary probes must retain >= 75% share (primary={primary_picks}, secondary={secondary_picks})"
        );
    }

    #[test]
    fn minimize_lineage_strips_steps_faults_delayed_buggify_and_flags() {
        let essential_fault = BranchFault::Crash { node: 1 };
        let essential_delayed = (50_000_000u64, BranchFault::Heal);
        let target_reason = "node driver: assertion failed: linearizability".to_string();

        let original = vec![
            LineageStep {
                from_ns: 50_000_000,
                seed: 1,
                schedule: 1,
                buggify: true,
                nemesis: true,
                force_buggify: vec![(0x1111, true)],
                faults: vec![BranchFault::Pause { node: 0 }],
                delayed_faults: Vec::new(),
            },
            LineageStep {
                from_ns: 90_000_000,
                seed: 2,
                schedule: 2,
                buggify: true,
                nemesis: true,
                force_buggify: Vec::new(),
                faults: vec![BranchFault::Heal],
                delayed_faults: Vec::new(),
            },
            LineageStep {
                from_ns: 140_000_000,
                seed: 3,
                schedule: 3,
                buggify: true,
                nemesis: true,
                force_buggify: vec![(0x2222, true), (0x3333, false)],
                faults: vec![BranchFault::Pause { node: 2 }, essential_fault.clone()],
                delayed_faults: vec![
                    (10_000_000, BranchFault::Resume { node: 2 }),
                    essential_delayed.clone(),
                ],
            },
        ];

        let mk_outcome = |lineage: &[LineageStep], failed: bool, reason: &str| BranchOutcome {
            seed: lineage.last().map_or(0, |s| s.seed),
            schedule: lineage.last().map_or(0, |s| s.schedule),
            passed: !failed,
            stop: ClusterStop::Completed,
            cluster_ns: 300_000_000,
            cluster_step: 100,
            wall_ms: 5,
            rewind_us: 100,
            pages_rewritten: 0,
            failure_reasons: if failed { vec![reason.into()] } else { Vec::new() },
            depth: lineage.len().saturating_sub(1),
            lineage: lineage.to_vec(),
            features: 0,
            new_features: 0,
            corpus_entry: None,
            at_ms: 0,
            budget_cutoff: false,
            error: None,
        };

        let fail = mk_outcome(&original, true, &target_reason);
        let summary = minimize_lineage_with(50_000_000, &fail, 64, &mut |batch| BatchEval {
            outcomes: batch
                .iter()
                .map(|lin| {
                    let has_fault = lin
                        .iter()
                        .any(|s| s.faults.contains(&essential_fault));
                    let has_delayed = lin
                        .iter()
                        .any(|s| s.delayed_faults.contains(&essential_delayed));
                    Some(mk_outcome(lin, has_fault && has_delayed, &target_reason))
                })
                .collect(),
            transport_error: None,
        });

        assert!(summary.trials > 0 && summary.trials <= 64);
        assert_eq!(summary.error_trials, 0);
        assert!(!summary.incomplete);
        assert!(summary.error.is_none());
        let min = summary.outcome;
        assert_eq!(min.lineage.len(), 1, "redundant prefix steps must be stripped");
        let step = &min.lineage[0];
        assert_eq!(step.from_ns, 50_000_000, "unused baseline wait collapses to root_ns");
        assert_eq!(step.faults, vec![essential_fault.clone()]);
        assert_eq!(step.delayed_faults, vec![essential_delayed]);
        assert!(step.force_buggify.is_empty());
        assert!(!step.nemesis);
        assert!(!step.buggify);
        assert_eq!(min.failure_reasons, vec![target_reason.clone()]);

        // Warm-up failure reproducible on the unbranched root must collapse to
        // an empty 0-step lineage (#1581).
        let root_fail = minimize_lineage_with(50_000_000, &fail, 64, &mut |batch| BatchEval {
            outcomes: batch
                .iter()
                .map(|lin| Some(mk_outcome(lin, true, &target_reason)))
                .collect(),
            transport_error: None,
        });
        assert!(
            root_fail.outcome.lineage.is_empty(),
            "unbranched warm-root failure must minimize to 0 steps"
        );
        assert!(!root_fail.incomplete);

        // Partial batch failure (#1582, #1593): worker 1 completes a verified
        // 1-step reduction in the same batch where worker 2 dies; the verified
        // reduction from the surviving worker must be kept!
        let partial = minimize_lineage_with(50_000_000, &fail, 64, &mut |batch| {
            let mut outcomes = vec![None; batch.len()];
            for (i, lin) in batch.iter().enumerate() {
                if lin.len() == 1 && lin[0].faults.contains(&essential_fault) {
                    outcomes[i] = Some(mk_outcome(lin, true, &target_reason));
                }
            }
            BatchEval {
                outcomes,
                transport_error: Some("explore worker pipe broken".into()),
            }
        });
        assert_eq!(
            partial.outcome.lineage.len(),
            1,
            "verified reduction completed by surviving worker in a partially failed batch must be preserved (#1593)"
        );
        assert!(partial.incomplete);
        assert!(partial.error_trials > 0);
        assert!(
            partial
                .error
                .as_deref()
                .is_some_and(|e| e.contains("worker pipe broken"))
        );

        // Fixpoint outer loop (#1595): step 0 cannot be dropped while step 1
        // still has `nemesis = true`, but once Pass 3 clears `nemesis` on step 1,
        // revisiting Pass 1 drops step 0 cleanly.
        let fixpoint_orig = vec![
            LineageStep {
                from_ns: 50_000_000,
                seed: 1,
                schedule: 1,
                buggify: false,
                nemesis: false,
                force_buggify: Vec::new(),
                faults: Vec::new(),
                delayed_faults: Vec::new(),
            },
            LineageStep {
                from_ns: 90_000_000,
                seed: 2,
                schedule: 2,
                buggify: false,
                nemesis: true,
                force_buggify: Vec::new(),
                faults: Vec::new(),
                delayed_faults: Vec::new(),
            },
        ];
        let fp_fail = mk_outcome(&fixpoint_orig, true, &target_reason);
        let fp_min = minimize_lineage_with(50_000_000, &fp_fail, 64, &mut |batch| BatchEval {
            outcomes: batch
                .iter()
                .map(|lin| {
                    let reproduces = match lin.as_slice() {
                        [a, b] => a.seed == 1 && b.seed == 2,
                        [b] => b.seed == 2 && !b.nemesis,
                        _ => false,
                    };
                    Some(mk_outcome(lin, reproduces, &target_reason))
                })
                .collect(),
            transport_error: None,
        });
        assert_eq!(
            fp_min.outcome.lineage.len(),
            1,
            "fixpoint pass must revisit step deletion after Pass 3 simplifies step 1 (#1595)"
        );
        assert!(!fp_min.outcome.lineage[0].nemesis);
    }

    #[test]
    fn minimize_lineage_removes_coupled_buggify_and_reports_errors_and_budget() {
        let original = vec![LineageStep {
            from_ns: 50_000_000,
            seed: 7,
            schedule: 7,
            buggify: true,
            nemesis: false,
            force_buggify: vec![(0xdead, false)],
            faults: Vec::new(),
            delayed_faults: Vec::new(),
        }];
        let fail = BranchOutcome {
            seed: 7,
            schedule: 7,
            passed: false,
            stop: ClusterStop::Completed,
            cluster_ns: 200_000_000,
            cluster_step: 50,
            wall_ms: 1,
            rewind_us: 1,
            pages_rewritten: 0,
            failure_reasons: vec!["node driver: coupled bug".into()],
            depth: 0,
            lineage: original.clone(),
            features: 0,
            new_features: 0,
            corpus_entry: None,
            at_ms: 0,
            budget_cutoff: false,
            error: None,
        };

        // Failure reproduces when `buggify` is false (no overrides), OR when
        // `buggify` is true WITH `(0xdead, false)` pinning the site off; it
        // passes when `buggify` is true without the override, and passes on the
        // empty lineage. Pass 3 must disable `buggify` + clear `force_buggify`
        // together (#1563).
        let coupled = minimize_lineage_with(50_000_000, &fail, 64, &mut |batch| BatchEval {
            outcomes: batch
                .iter()
                .map(|lin| {
                    let reproduces = lin.first().is_some_and(|s| {
                        !s.buggify || s.force_buggify.contains(&(0xdead, false))
                    });
                    let mut out = fail.clone();
                    out.lineage = lin.clone();
                    out.passed = !reproduces;
                    if !reproduces {
                        out.failure_reasons.clear();
                    }
                    Some(out)
                })
                .collect(),
            transport_error: None,
        });
        assert_eq!(coupled.outcome.lineage.len(), 1);
        assert!(!coupled.outcome.lineage[0].buggify);
        assert!(coupled.outcome.lineage[0].force_buggify.is_empty());
        assert_eq!(coupled.error_trials, 0);
        assert!(!coupled.incomplete);

        // Worker errors during minimization must be counted and mark the
        // summary incomplete (#1562).
        let errored = minimize_lineage_with(50_000_000, &fail, 64, &mut |batch| BatchEval {
            outcomes: batch
                .iter()
                .map(|lin| Some(BranchOutcome::errored(lin.clone(), "worker timed out".into())))
                .collect(),
            transport_error: None,
        });
        assert!(errored.error_trials > 0);
        assert!(errored.incomplete);
    }

    #[test]
    fn minimize_lineage_rejects_different_failure_reason_and_respects_budget() {
        let mk_step = |from_ns: u64, seed: u64| LineageStep {
            from_ns,
            seed,
            schedule: seed,
            buggify: false,
            nemesis: true,
            force_buggify: Vec::new(),
            faults: vec![BranchFault::Heal],
            delayed_faults: Vec::new(),
        };
        let original = vec![mk_step(50_000_000, 1), mk_step(100_000_000, 2)];
        let fail = BranchOutcome {
            seed: 2,
            schedule: 2,
            passed: false,
            stop: ClusterStop::Completed,
            cluster_ns: 200_000_000,
            cluster_step: 50,
            wall_ms: 1,
            rewind_us: 1,
            pages_rewritten: 0,
            failure_reasons: vec!["node driver: bug A".into()],
            depth: 1,
            lineage: original.clone(),
            features: 0,
            new_features: 0,
            corpus_entry: None,
            at_ms: 0,
            budget_cutoff: false,
            error: None,
        };

        // Any shrunk candidate triggers a different failure ("bug B"), so the
        // minimizer must reject it and keep the original 2-step lineage.
        let kept = minimize_lineage_with(50_000_000, &fail, 64, &mut |batch| BatchEval {
            outcomes: batch
                .iter()
                .map(|lin| {
                    let mut out = fail.clone();
                    out.lineage = lin.clone();
                    out.failure_reasons = vec!["node driver: bug B".into()];
                    Some(out)
                })
                .collect(),
            transport_error: None,
        });
        assert_eq!(kept.outcome.lineage, original);
        assert!(!kept.incomplete);

        // Hard trial cap must never be exceeded and must flag `incomplete`.
        let mut evaluated = 0usize;
        let capped = minimize_lineage_with(50_000_000, &fail, 2, &mut |batch| {
            evaluated += batch.len();
            BatchEval {
                outcomes: batch
                    .iter()
                    .map(|lin| {
                        let mut out = fail.clone();
                        out.passed = true;
                        out.failure_reasons.clear();
                        out.lineage = lin.clone();
                        Some(out)
                    })
                    .collect(),
                transport_error: None,
            }
        });
        assert!(capped.trials <= 2 && evaluated <= 2);
        assert!(capped.incomplete);
    }

    #[test]
    fn compute_divergence_diff_reports_earliest_probe_network_and_log() {
        let node_names = vec!["node0".into(), "node1".into()];
        let passing = RunTrace {
            reached_fork_boundary: true,
            actual_fork_ns: 100_000_000,
            probes: vec![
                (110_000_000, 0, "heartbeat".into(), 1),
                (140_000_000, 0, "commit-ok".into(), 1),
            ],
            edges: vec![(0, 1, 10), (0, 1, 11)],
            nemesis_faults: Vec::new(),
            net_events: vec![
                TracedNetEvent {
                    ns: 105_000_000,
                    fingerprint: 1,
                    summary: "tx node0 (64B): UDP 10.0.0.1:7000 -> 10.0.0.2:7001".into(),
                    frame_hash: Some(0xaaaa),
                },
                TracedNetEvent {
                    ns: 125_000_000,
                    fingerprint: 2,
                    summary: "tx node1 (64B): UDP 10.0.0.2:7001 -> 10.0.0.1:7000".into(),
                    frame_hash: Some(0xbbbb),
                },
            ],
            console_lines: vec![
                TracedLogLine {
                    at_ns: 108_000_000,
                    node: 0,
                    line: "leader steady".into(),
                    line_hash: 10,
                    truncated: false,
                },
                TracedLogLine {
                    at_ns: 135_000_000,
                    node: 0,
                    line: "write committed".into(),
                    line_hash: 11,
                    truncated: false,
                },
            ],
            probes_truncated: false,
            edges_truncated: false,
            net_truncated: false,
            log_truncated: false,
        };
        let failing = RunTrace {
            reached_fork_boundary: true,
            actual_fork_ns: 100_000_000,
            probes: vec![
                (110_000_000, 0, "heartbeat".into(), 1),
                (131_000_000, 1, "election-started".into(), 1),
            ],
            edges: vec![(0, 1, 10), (1, 1, 42)],
            nemesis_faults: Vec::new(),
            net_events: vec![
                TracedNetEvent {
                    ns: 105_000_000,
                    fingerprint: 1,
                    summary: "tx node0 (64B): UDP 10.0.0.1:7000 -> 10.0.0.2:7001".into(),
                    frame_hash: Some(0xaaaa),
                },
                TracedNetEvent {
                    ns: 120_000_000,
                    fingerprint: 3,
                    summary: "partition (blocked=2, asymmetric=false)".into(),
                    frame_hash: None,
                },
            ],
            console_lines: vec![
                TracedLogLine {
                    at_ns: 108_000_000,
                    node: 0,
                    line: "leader steady".into(),
                    line_hash: 10,
                    truncated: false,
                },
                TracedLogLine {
                    at_ns: 136_000_000,
                    node: 1,
                    line: "split-brain elected".into(),
                    line_hash: 12,
                    truncated: false,
                },
            ],
            probes_truncated: false,
            edges_truncated: false,
            net_truncated: false,
            log_truncated: false,
        };

        let diff = compute_divergence_diff(
            100_000_000,
            &node_names,
            Vec::new(),
            &passing,
            &failing,
        );
        assert!(diff.boundary_reached);
        assert!(!diff.trace_truncated);
        assert_eq!(diff.earliest_kind.as_deref(), Some("network"));
        assert_eq!(diff.earliest_ns, Some(120_000_000));
        let p = diff.first_probe.expect("probe divergence");
        assert_eq!(p.at_ns, 131_000_000);
        assert_eq!(p.node, "node1");
        assert_eq!(diff.failing_only_probes, vec!["node1:election-started"]);
        assert_eq!(diff.passing_only_probes, vec!["node0:commit-ok"]);
        assert_eq!(diff.divergent_edges, 2);
        let n = diff.first_net_event.expect("net divergence");
        assert_eq!(n.at_ns, 120_000_000);
        assert!(n.failing.as_deref().unwrap().contains("partition"));
        let l = diff.first_log.expect("log divergence");
        assert_eq!(l.at_ns, 135_000_000);
        assert_eq!(l.line_index, 1);
        assert_eq!(l.node, "node0");

        // Earlier log line must outrank a later network event (#1556),
        // truncated lines sharing a 512B prefix must still diverge by hash (#1565),
        // network events with distinct exact fingerprints must diverge (#1567),
        // probe/edge truncation flags must propagate (#1576),
        // tied-timestamp probe order A,B vs B,A must diverge (#1575), and
        // node1 mismatch at 110ms must beat node0 mismatch at 150ms (#1577).
        let mut earlier_log_pass = passing.clone();
        earlier_log_pass.probes = vec![
            (115_000_000, 0, "alpha".into(), 1),
            (115_000_000, 0, "beta".into(), 1),
        ];
        earlier_log_pass.console_lines = vec![
            TracedLogLine {
                at_ns: 150_000_000,
                node: 0,
                line: "node0-late-pass".into(),
                line_hash: 0x3333,
                truncated: false,
            },
            TracedLogLine {
                at_ns: 110_000_000,
                node: 1,
                line: "long-prefix".into(),
                line_hash: 0x1111,
                truncated: true,
            },
        ];
        earlier_log_pass.net_events[1] = TracedNetEvent {
            ns: 125_000_000,
            fingerprint: 0xaaa1,
            summary: "same-summary".into(),
            frame_hash: None,
        };
        let mut earlier_log_fail = failing.clone();
        earlier_log_fail.probes = vec![
            (115_000_000, 0, "beta".into(), 1),
            (115_000_000, 0, "alpha".into(), 1),
        ];
        earlier_log_fail.console_lines = vec![
            TracedLogLine {
                at_ns: 150_000_000,
                node: 0,
                line: "node0-late-fail".into(),
                line_hash: 0x4444,
                truncated: false,
            },
            TracedLogLine {
                at_ns: 111_000_000,
                node: 1,
                line: "long-prefix".into(),
                line_hash: 0x2222,
                truncated: true,
            },
        ];
        earlier_log_fail.net_events[1] = TracedNetEvent {
            ns: 125_000_000,
            fingerprint: 0xbbb2,
            summary: "same-summary".into(),
            frame_hash: None,
        };
        earlier_log_fail.probes_truncated = true;
        earlier_log_fail.edges_truncated = true;
        earlier_log_fail.net_truncated = true;
        let diff2 = compute_divergence_diff(
            99_000_000,
            &node_names,
            Vec::new(),
            &earlier_log_pass,
            &earlier_log_fail,
        );
        assert_eq!(diff2.fork_at_ns, 100_000_000, "actual paused fork time must be reported");
        assert_eq!(diff2.earliest_kind.as_deref(), Some("log"));
        assert_eq!(diff2.earliest_ns, Some(110_000_000));
        assert_eq!(
            diff2.first_log.as_ref().unwrap().node,
            "node1",
            "node1 110ms mismatch must beat node0 150ms mismatch (#1577)"
        );
        assert_eq!(
            diff2.first_probe.as_ref().unwrap().at_ns,
            115_000_000,
            "tied-timestamp probe reorder A,B vs B,A must diverge (#1575)"
        );
        assert!(diff2.trace_truncated);
        assert!(diff2.truncated_streams.contains(&"probe".to_string()));
        assert!(diff2.truncated_streams.contains(&"edge".to_string()));
        assert!(diff2.truncated_streams.contains(&"network".to_string()));
        assert!(diff2.truncated_streams.contains(&"log_line".to_string()));
        assert!(diff2.first_net_event.is_some());
        assert!(
            diff2
                .first_net_event
                .as_ref()
                .unwrap()
                .failing
                .as_deref()
                .unwrap()
                .contains("fp=")
        );

        // Unreached fork boundary must report boundary_reached = false (#1557).
        let unreached = RunTrace {
            reached_fork_boundary: false,
            actual_fork_ns: 0,
            probes: Vec::new(),
            edges: Vec::new(),
            net_events: Vec::new(),
            nemesis_faults: Vec::new(),
            console_lines: Vec::new(),
            probes_truncated: false,
            edges_truncated: false,
            net_truncated: false,
            log_truncated: false,
        };
        let diff3 = compute_divergence_diff(
            200_000_000,
            &node_names,
            Vec::new(),
            &passing,
            &unreached,
        );
        assert!(!diff3.boundary_reached);
        assert_eq!(diff3.divergent_edges, 0);
        assert!(diff3.earliest_kind.is_none());
    }

    #[test]
    fn observer_captures_console_records_timestamps_and_lifecycle_resets() {
        use rewind_trace::EVENT_HEADER_LEN;
        use rewind_vmm::cluster::ClusterObserver;
        use rewind_vmm::net::NetEvent;

        let mut obs = InMemoryJudgeObserver::new(2);
        obs.enable_trace(100_000_000);
        obs.node_slice_time(0, 105_000_000);
        let msg = b"kernel panic: test\n";
        let total_len = (EVENT_HEADER_LEN + msg.len()) as u32;
        let mut raw_rec = Vec::with_capacity(total_len as usize);
        raw_rec.extend_from_slice(&total_len.to_le_bytes());
        raw_rec.extend_from_slice(&1u16.to_le_bytes()); // kind::CONSOLE
        raw_rec.extend_from_slice(&0u16.to_le_bytes()); // flags
        raw_rec.extend_from_slice(&1u32.to_le_bytes()); // pid
        raw_rec.extend_from_slice(&1u32.to_le_bytes()); // tid
        raw_rec.extend_from_slice(&0u32.to_le_bytes()); // aux
        raw_rec.extend_from_slice(&105_000_000u64.to_le_bytes()); // ns
        raw_rec.extend_from_slice(msg);
        obs.node_record(0, 1, &raw_rec);

        // Unterminated partial line written at 110ms followed by a silent slice
        // at 200ms must retain 110ms when flushed at end-of-run (#1578).
        obs.node_slice_time(1, 110_000_000);
        for &b in b"partial-no-newline" {
            obs.node_serial(1, 2, b);
        }
        obs.node_slice_time(1, 200_000_000);

        obs.net_event(&NetEvent::LinkUpdated {
            ns: 108_000_000,
            from: 0,
            to: 1,
            latency_ns: 1_000_000,
            jitter_ns: 250_000,
            drop_ppm: 0,
            duplicate_ppm: 50_000,
        });
        obs.net_event(&NetEvent::LinkUpdated {
            ns: 108_000_000,
            from: 0,
            to: 1,
            latency_ns: 1_000_000,
            jitter_ns: 500_000,
            drop_ppm: 0,
            duplicate_ppm: 10_000,
        });
        obs.net_event(&NetEvent::NodeCrash {
            ns: 110_000_000,
            node: 1,
        });
        assert_eq!(
            obs.lifecycle_resets,
            vec![(110_000_000, 1, LifecycleResetKind::Crash)]
        );

        let captured = obs.take_trace().expect("trace enabled");
        assert_eq!(captured.console_lines.len(), 2);
        assert_eq!(captured.console_lines[0].at_ns, 105_000_000);
        assert_eq!(captured.console_lines[0].line, "kernel panic: test");
        assert_eq!(captured.console_lines[1].node, 1);
        assert_eq!(captured.console_lines[1].line, "partial-no-newline");
        assert_eq!(
            captured.console_lines[1].at_ns, 110_000_000,
            "unterminated line must keep last-byte timestamp rather than 200ms silent slice (#1578)"
        );
        assert_eq!(captured.net_events.len(), 3);
        assert_ne!(
            captured.net_events[0].fingerprint,
            captured.net_events[1].fingerprint,
            "jitter_ns and duplicate_ppm changes must yield distinct net fingerprints"
        );
    }

    #[test]
    fn select_passing_siblings_and_atomic_reproducer_roundtrip() {
        let s0 = LineageStep {
            from_ns: 50_000_000,
            seed: 1,
            schedule: 1,
            buggify: false,
            nemesis: true,
            force_buggify: Vec::new(),
            faults: Vec::new(),
            delayed_faults: Vec::new(),
        };
        let s1 = LineageStep {
            from_ns: 200_000_000,
            seed: 2,
            schedule: 2,
            buggify: true,
            nemesis: true,
            force_buggify: vec![(0x99, true)],
            faults: vec![BranchFault::Crash { node: 0 }],
            delayed_faults: Vec::new(),
        };
        let s1_earlier_pass = LineageStep {
            from_ns: 120_000_000,
            seed: 9,
            schedule: 9,
            buggify: false,
            nemesis: false,
            force_buggify: Vec::new(),
            faults: Vec::new(),
            delayed_faults: Vec::new(),
        };
        let passing_sibling = BranchOutcome {
            seed: 9,
            schedule: 9,
            passed: true,
            stop: ClusterStop::Completed,
            cluster_ns: 300_000_000,
            cluster_step: 50,
            wall_ms: 1,
            rewind_us: 1,
            pages_rewritten: 0,
            failure_reasons: Vec::new(),
            depth: 1,
            lineage: vec![s0.clone(), s1_earlier_pass.clone()],
            features: 0,
            new_features: 0,
            corpus_entry: None,
            at_ms: 0,
            budget_cutoff: false,
            error: None,
        };
        let cands = select_passing_sibling_candidates(
            &[s0.clone(), s1.clone()],
            &[passing_sibling],
            50_000_000,
        );
        assert_eq!(cands[0], (vec![s0.clone()], 200_000_000));
        assert_eq!(cands[1].1, 200_000_000);
        assert!(cands[1].0[1].faults.is_empty());
        assert!(cands[1].0[1].force_buggify.is_empty());
        assert!(!cands[2].0[1].nemesis && !cands[2].0[1].buggify);
        // Closest passing sibling with shared prefix s0 stepped earlier at 120ms,
        // so fork_at must be min(200ms, 120ms) = 120ms (#1554).
        assert_eq!(cands[3], (vec![s0.clone(), s1_earlier_pass], 120_000_000));

        // Single-step failure with no faults/nemesis/buggify must still try the
        // empty unbranched warm-root parent (#1568).
        let single_quiet = LineageStep {
            from_ns: 50_000_000,
            seed: 4,
            schedule: 4,
            buggify: false,
            nemesis: false,
            force_buggify: Vec::new(),
            faults: Vec::new(),
            delayed_faults: Vec::new(),
        };
        let single_cands =
            select_passing_sibling_candidates(&[single_quiet], &[], 50_000_000);
        assert_eq!(single_cands, vec![(Vec::new(), 50_000_000)]);

        let dir = std::env::temp_dir().join(format!(
            "rewind-repro-atomic-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let out_path = dir.join("nested/reproducer.json");
        std::fs::create_dir_all(out_path.parent().unwrap()).expect("mkdir");
        // Pre-create a colliding legacy temp path to verify exclusive unique
        // staging never truncates or deletes another file (#1553).
        let sentinel = out_path.with_file_name(format!(".reproducer.json.{}.tmp", std::process::id()));
        std::fs::write(&sentinel, b"do-not-clobber").expect("write sentinel");

        let spec = ClusterSpecFile {
            name: "demo".into(),
            mem_mib: Some(128),
            cores: Some(1),
            stop_when: Some("all".into()),
            max_virtual_ms: Some(500),
            slice_us: None,
            packages: Vec::new(),
            network: Default::default(),
            faults: Vec::new(),
            nemesis: None,
            nodes: Vec::new(),
        };
        let branch_template = BranchConfig {
            jitter_ns: Some(250_000),
            ..BranchConfig::default()
        };
        let repro = MinimizedReproducer {
            format_version: MINIMIZED_REPRODUCER_VERSION,
            name: "demo".into(),
            spec,
            spec_dir: dir.display().to_string(),
            spec_source: "demo.toml".into(),
            warm_ms: 50,
            warm_until_signal: None,
            quiesce_ms: 0,
            root_ns: 50_000_000,
            seed: 7,
            epoch: 1_700_000_000,
            cpu: CpuModel::V3,
            clock: ClockSource::Exits,
            mem_mib_override: Some(256),
            cores_override: Some(2),
            max_virtual_ms_override: Some(1_000),
            wall_timeout_ms: Some(15_000),
            base_cluster_id: "0123456789abcdef".into(),
            node_inputs: Vec::new(),
            branch_template,
            lineage: vec![s0, s1],
            stop: ClusterStop::Completed,
            failure_reasons: vec!["node driver: failed".into()],
            divergence: None,
        };
        write_reproducer_atomic(&out_path, &repro).expect("atomic write");
        assert_eq!(
            std::fs::read(&sentinel).expect("sentinel preserved"),
            b"do-not-clobber"
        );
        let decoded = MinimizedReproducer::load(&out_path).expect("load reproducer");
        assert_eq!(decoded.format_version, MINIMIZED_REPRODUCER_VERSION);
        assert_eq!(decoded.name, "demo");
        assert_eq!(decoded.epoch, 1_700_000_000);
        assert_eq!(decoded.wall_timeout_ms, Some(15_000));
        assert_eq!(decoded.base_cluster_id, "0123456789abcdef");
        assert_eq!(decoded.branch_template.jitter_ns, Some(250_000));
        assert_eq!(decoded.mem_mib_override, Some(256));
        assert_eq!(decoded.lineage.len(), 2);

        // Missing base_cluster_id must fail closed on load (#1584).
        let mut missing_id = decoded;
        missing_id.base_cluster_id.clear();
        let bad_path = dir.join("nested/bad_repro.json");
        write_reproducer_atomic(&bad_path, &missing_id).expect("write bad repro");
        assert!(
            MinimizedReproducer::load(&bad_path).is_err(),
            "reproducer without base_cluster_id must fail closed on load (#1584)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn effective_worker_deadline_enforces_monotonic_budget_across_ipc() {
        let started = Instant::now();
        let now_mono = 10_000_000_000u64;
        // Neither wall_timeout nor budget: unbounded.
        assert_eq!(
            effective_worker_deadline(None, None, now_mono, started),
            Some((None, false))
        );
        // Only wall_timeout: governed by wall_timeout.
        assert_eq!(
            effective_worker_deadline(Some(500), None, now_mono, started),
            Some((Some(started + Duration::from_millis(500)), false))
        );
        // Only monotonic budget: bounded by remaining budget.
        assert_eq!(
            effective_worker_deadline(None, Some(now_mono + 1_200_000_000), now_mono, started),
            Some((Some(started + Duration::from_millis(1200)), true))
        );
        // wall_timeout shorter than remaining budget: wall_timeout wins.
        assert_eq!(
            effective_worker_deadline(Some(500), Some(now_mono + 1_200_000_000), now_mono, started),
            Some((Some(started + Duration::from_millis(500)), false))
        );
        // Remaining budget shorter than wall_timeout (e.g. after IPC delay): budget wins.
        assert_eq!(
            effective_worker_deadline(Some(2000), Some(now_mono + 300_000_000), now_mono, started),
            Some((Some(started + Duration::from_millis(300)), true))
        );
        // Expired monotonic cutoff (e.g. worker descheduled past cutoff) returns None.
        assert_eq!(
            effective_worker_deadline(Some(2000), Some(now_mono), now_mono, started),
            None
        );
        assert_eq!(
            effective_worker_deadline(None, Some(now_mono - 10_000_000), now_mono, started),
            None
        );
    }

    #[test]
    fn budget_timeout_preserves_independent_observed_failures_and_matches_reruns() {
        let mut pure_timeout = BranchOutcome {
            seed: 1,
            schedule: 1,
            passed: false,
            stop: ClusterStop::TimedOut,
            cluster_ns: 10_000,
            cluster_step: 5,
            wall_ms: 100,
            rewind_us: 10,
            pages_rewritten: 0,
            failure_reasons: vec![crate::cluster::CLUSTER_WALL_TIMEOUT_REASON.into()],
            depth: 0,
            lineage: Vec::new(),
            features: 0,
            new_features: 0,
            corpus_entry: None,
            at_ms: 0,
            budget_cutoff: true,
            error: None,
        };
        assert!(
            discard_budget_only_timeout(&mut pure_timeout),
            "budget-only timeout without guest failures must be discarded"
        );

        let mut with_assertion = BranchOutcome {
            failure_reasons: vec![
                "node n0: failed assertion invariant_x".into(),
                crate::cluster::CLUSTER_WALL_TIMEOUT_REASON.into(),
            ],
            ..pure_timeout
        };
        assert!(
            !discard_budget_only_timeout(&mut with_assertion),
            "budget timeout must preserve already observed guest failures"
        );
        assert!(!with_assertion.passed);
        assert!(with_assertion.budget_cutoff);
        assert_eq!(
            with_assertion.failure_reasons,
            vec!["node n0: failed assertion invariant_x".to_string()]
        );

        // Unconstrained rerun that finishes cleanly with the same assertion must match.
        let completed_rerun = BranchOutcome {
            stop: ClusterStop::Completed,
            budget_cutoff: false,
            failure_reasons: vec!["node n0: failed assertion invariant_x".into()],
            ..with_assertion.clone()
        };
        assert!(outcome_matches_failure(&completed_rerun, &with_assertion));
        assert!(recorded_matches_failure_with_stop(
            &ClusterVerdict::Failed {
                reasons: completed_rerun.failure_reasons.clone(),
            },
            ClusterStop::Completed,
            &with_assertion,
        ));

        // Unconstrained rerun that hits wall_timeout after emitting the same assertion must also match.
        let timed_out_rerun = BranchOutcome {
            stop: ClusterStop::TimedOut,
            budget_cutoff: false,
            failure_reasons: vec![
                "node n0: failed assertion invariant_x".into(),
                crate::cluster::CLUSTER_WALL_TIMEOUT_REASON.into(),
            ],
            ..with_assertion.clone()
        };
        assert!(outcome_matches_failure(&timed_out_rerun, &with_assertion));
        assert!(recorded_matches_failure_with_stop(
            &ClusterVerdict::Failed {
                reasons: timed_out_rerun.failure_reasons.clone(),
            },
            ClusterStop::TimedOut,
            &with_assertion,
        ));

        // Timeout-only rerun without the guest assertion must NOT match.
        let timeout_only_rerun = BranchOutcome {
            stop: ClusterStop::TimedOut,
            budget_cutoff: false,
            failure_reasons: vec![crate::cluster::CLUSTER_WALL_TIMEOUT_REASON.into()],
            ..with_assertion.clone()
        };
        assert!(!outcome_matches_failure(&timeout_only_rerun, &with_assertion));
        assert!(!recorded_matches_failure_with_stop(
            &ClusterVerdict::Failed {
                reasons: timeout_only_rerun.failure_reasons.clone(),
            },
            ClusterStop::TimedOut,
            &with_assertion,
        ));
    }

    #[test]
    fn sancov_filter_resolves_roles_and_rejects_invalid_inputs() {
        let nodes = [
            ("host-a", NodeRole::Service),
            ("host-b", NodeRole::Service),
            ("driver", NodeRole::Driver),
        ];

        assert_eq!(
            SancovFilter::from_scope_and_nodes(None, None)
                .unwrap()
                .resolve_node_mask_meta(&nodes)
                .unwrap(),
            vec![true, true, true]
        );
        assert_eq!(
            SancovFilter::from_scope_and_nodes(Some("services"), None)
                .unwrap()
                .resolve_node_mask_meta(&nodes)
                .unwrap(),
            vec![true, true, false]
        );
        assert_eq!(
            SancovFilter::from_scope_and_nodes(Some("none"), None)
                .unwrap()
                .resolve_node_mask_meta(&nodes)
                .unwrap(),
            vec![false, false, false]
        );
        assert_eq!(
            SancovFilter::from_scope_and_nodes(None, Some(vec!["host-b".into()]))
                .unwrap()
                .resolve_node_mask_meta(&nodes)
                .unwrap(),
            vec![false, true, false]
        );

        assert!(SancovFilter::from_scope_and_nodes(Some("bogus"), None).is_err());
        assert!(
            SancovFilter::from_scope_and_nodes(Some("services"), Some(vec!["host-a".into()]))
                .is_err()
        );
        assert!(SancovFilter::from_scope_and_nodes(None, Some(Vec::new())).is_err());
        assert!(
            SancovFilter::Nodes(vec!["missing".into()])
                .resolve_node_mask_meta(&nodes)
                .is_err()
        );
    }

    #[test]
    fn sancov_edge_noise_does_not_preempt_probe_burst_or_starve_max_frontier() {
        // 1. When explicit probes exist, a brand-new SanCov Point::Edge joins
        //    the corpus without bumping `novel_point_epoch` (preserving active
        //    fork bursts), while a brand-new Point::Probe DOES preempt.
        let cfg = config(ExploreMode::Guided);
        let mut s = Search::new(&cfg, 1, 1, 1);
        let j0 = s.next_job().expect("j0");
        s.take(j0, result(&[(feature(10), 10)], 100));
        let epoch_after_probe = s.novel_point_epoch;

        let edge_feat = |idx: u32| Feature {
            node: 0,
            point: Point::Edge {
                module: 1,
                index: idx,
            },
            bucket: 1,
        };
        let j1 = s.next_job().expect("j1");
        s.take(j1, result(&[(feature(10), 10), (edge_feat(1), 20)], 100));
        assert_eq!(
            s.novel_point_epoch, epoch_after_probe,
            "new SanCov edge must not preempt active bursts when explicit probes exist"
        );

        let j2 = s.next_job().expect("j2");
        s.take(j2, result(&[(feature(10), 10), (feature(20), 30)], 100));
        assert_eq!(
            s.novel_point_epoch,
            epoch_after_probe + 1,
            "brand-new explicit probe must still preempt active bursts"
        );

        // 2. Pure-SanCov cluster (zero explicit probes or max_frontier) keeps
        //    full edge-driven burst preemption.
        let mut pure_edge = Search::new(&cfg, 1, 1, 1);
        let pe0 = pure_edge.next_job().expect("pe0");
        pure_edge.take(pe0, result(&[(edge_feat(1), 10)], 100));
        let pe_epoch = pure_edge.novel_point_epoch;
        let pe1 = pure_edge.next_job().expect("pe1");
        pure_edge.take(pe1, result(&[(edge_feat(1), 10), (edge_feat(2), 20)], 100));
        assert_eq!(
            pure_edge.novel_point_epoch,
            pe_epoch + 1,
            "pure-SanCov search without explicit probes must still preempt on new edges"
        );
    }

    #[test]
    fn node_scoped_coverage_keeps_identical_events_distinct_across_nodes() {
        let cfg = config(ExploreMode::Guided);
        let mut s = Search::new(&cfg, 0, 1, 2);
        let p = Point::Probe(42);
        let f0 = Feature {
            node: 0,
            point: p,
            bucket: 1,
        };
        let f1 = Feature {
            node: 1,
            point: p,
            bucket: 1,
        };

        // Run 0 hits probe 42 and max_probe 99=100 on node 0 at 10ms.
        let j0 = s.next_job().expect("j0");
        let mut r0 = result(&[(f0, 10_000_000)], 100_000_000);
        r0.coverage.point_first_ns = vec![((0, p), 10_000_000)];
        r0.coverage.max_values.push((0, 99, 100, 10_000_000));
        s.take(j0, r0);
        let epoch_after_n0 = s.novel_point_epoch;
        assert_eq!(s.organic_point_runs.get(&(0, p)), Some(&1));
        assert_eq!(s.organic_point_runs.get(&(1, p)), None);

        // Child forks at 50ms: node 0 inherits (0, p), while node 1 discovers
        // (1, p) and its own max_probe (1, 99)=50 (lower than node 0's 100).
        let child = s.fork_from(0, 50_000_000, 0);
        let mut rc = result(&[(f0, 10_000_000), (f1, 60_000_000)], 100_000_000);
        rc.coverage.point_first_ns = vec![((0, p), 10_000_000), ((1, p), 60_000_000)];
        rc.coverage.max_values.push((0, 99, 100, 10_000_000));
        rc.coverage.max_values.push((1, 99, 50, 60_000_000));
        let out = s.take(child, rc);
        assert!(out.corpus_entry.is_some());
        assert_eq!(
            s.inherited_point_runs.get(&(0, p)),
            Some(&1),
            "node 0 inherited its pre-fork probe"
        );
        assert_eq!(
            s.inherited_point_runs.get(&(1, p)),
            None,
            "node 1 must not inherit node 0's probe"
        );
        assert_eq!(
            s.organic_point_runs.get(&(1, p)),
            Some(&1),
            "node 1 reaching the same probe must count as an organic discovery"
        );
        assert_eq!(
            s.novel_point_epoch,
            epoch_after_n0 + 1,
            "brand-new (node 1, probe) must preempt active bursts"
        );
        assert_eq!(s.max_frontier[&(0, 99)].best_value(), 100);
        assert_eq!(s.max_frontier[&(1, 99)].best_value(), 50);
    }

    #[test]
    fn uninstrumented_syscall_coverage_drives_guided_search_and_respects_probe_priority() {
        use rewind_vmm::coverage::{SC_KIND_BASE, SC_KIND_ENUM0, SYSCALL_ARCH_X86_64};

        let sc_feat = |node: u16, nr: u16, outcome: u16, kind: u8, val: u32| Feature {
            node,
            point: Point::Syscall {
                nr,
                outcome,
                kind,
                val,
            },
            bucket: 1,
        };

        // 1. Uninstrumented cluster (zero probes, zero SanCov): syscall targets
        //    drive guided corpus growth, depth climbing, and burst preemption.
        let mut cfg = config(ExploreMode::Guided);
        cfg.max_branches = 40;
        let mut s = Search::new(&cfg, 0, 2, 2);
        let mut max_depth = 0usize;
        while let Some(job) = s.next_job() {
            let depth = job.lineage.len().saturating_sub(1);
            max_depth = max_depth.max(depth);
            let node = (depth % 2) as u16;
            let mut feats = vec![(sc_feat(0, 257, 0, SC_KIND_BASE, 0), 10_000_000)];
            feats.push((
                sc_feat(
                    node,
                    16,
                    if depth % 2 == 0 { 0 } else { 25 },
                    SC_KIND_ENUM0,
                    0x5400 + depth as u32,
                ),
                20_000_000 + depth as u64 * 10_000_000,
            ));
            let mut r = result(&feats, 100_000_000);
            r.coverage.syscall_arches = vec![(0, SYSCALL_ARCH_X86_64), (1, SYSCALL_ARCH_X86_64)];
            s.take(job, r);
        }
        let finished = s.finish();
        assert!(
            max_depth >= 2,
            "syscall-guided search on uninstrumented binary must climb deeper lineages (got {max_depth})"
        );
        assert!(finished.syscall_features >= 3);
        assert!(finished
            .corpus
            .iter()
            .any(|e| !e.new_syscalls.is_empty()));

        // 2. Instrumented cluster with explicit probes: new syscall features
        //    join the corpus without preempting active probe fork bursts.
        let mut probe_search = Search::new(&cfg, 1, 1, 1);
        let j0 = probe_search.next_job().expect("j0");
        probe_search.take(j0, result(&[(feature(10), 10)], 100));
        let epoch_after_probe = probe_search.novel_point_epoch;

        let j1 = probe_search.next_job().expect("j1");
        let out = probe_search.take(
            j1,
            result(
                &[
                    (feature(10), 10),
                    (sc_feat(0, 202, 110, SC_KIND_ENUM0, 0), 20),
                ],
                100,
            ),
        );
        assert!(out.corpus_entry.is_some());
        assert_eq!(
            probe_search.novel_point_epoch, epoch_after_probe,
            "new syscall target must not preempt active bursts when explicit probes exist"
        );
    }

    #[test]
    fn warm_root_cache_key_tracks_all_inputs_and_load_fails_closed() {
        let dir = std::env::temp_dir().join(format!("rewind-warm-root-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let kernel = dir.join("vmlinux");
        let image = dir.join("root.erofs");
        let disk = dir.join("disk.img");
        std::fs::write(&kernel, b"kernel-v1").unwrap();
        std::fs::write(&image, b"image-v1").unwrap();
        std::fs::write(&disk, b"disk-v1").unwrap();

        let make_cfg = |seed_byte: u8| {
            let node_cfg = rewind_vmm::Config {
                kernel: kernel.clone(),
                initrd: Vec::new(),
                image: Some(image.clone()),
                layers: Vec::new(),
                mem_bytes: 128 * 1024 * 1024,
                cmdline: String::new(),
                seed: [seed_byte; 32],
                epoch: 1_700_000_000,
                quantum: 5_000,
                schedule: rewind_trace::schedule::Schedule::default(),
                cpu: CpuModel::Host,
                clock: ClockSource::Exits,
                preemption: rewind_vmm::Preemption::AtExits,
                extras: rewind_vmm::Extras::Absent,
                net: None,
                fb: None,
                disk_mib: None,
                disk_image: Some(disk.clone()),
                disk_image_hash: None,
                disk_dir: None,
                disk_attached: false,
                nested_kvm: false,
                coverage: false,
                virtio_devices: true,
                virtio_devices_v2: true,
                fast_cluster_exits: true,
            };
            ClusterConfig {
                nodes: vec![ClusterNodeConfig {
                    name: "n0".into(),
                    role: NodeRole::Service,
                    config: node_cfg,
                    clock_skew_ns: 0,
                    clock_drift_ppm: 0,
                    base_seed: 0,
                }],
                network: NetSwitchConfig::default(),
                stop_when: StopWhen::All,
                max_virtual_ns: Some(1_000_000_000),
                stop_at_step: None,
                slice_ns: 50_000,
                parallel: false,
            }
        };

        let cfg = make_cfg(1);
        let k0 = warm_root_cache_key(&cfg, 50_000_000).unwrap();
        assert_eq!(k0, warm_root_cache_key(&cfg, 50_000_000).unwrap());
        assert_ne!(k0, warm_root_cache_key(&cfg, 100_000_000).unwrap());
        assert_ne!(k0, warm_root_cache_key(&make_cfg(2), 50_000_000).unwrap());

        // Modifying kernel, rootfs, or disk bytes in place must invalidate key.
        std::fs::write(&kernel, b"kernel-v2").unwrap();
        let k_kern = warm_root_cache_key(&cfg, 50_000_000).unwrap();
        assert_ne!(k0, k_kern);
        std::fs::write(&image, b"image-v2").unwrap();
        let k_img = warm_root_cache_key(&cfg, 50_000_000).unwrap();
        assert_ne!(k_kern, k_img);
        std::fs::write(&disk, b"disk-v2").unwrap();
        let k_disk = warm_root_cache_key(&cfg, 50_000_000).unwrap();
        assert_ne!(k_img, k_disk);

        // Fail-closed load_warm_root checks: each test case resets to a clean
        // directory with valid meta + matching root.kf bytes and asserts the
        // exact guard error so removing any single guard fails the test (#3027).
        let bad = dir.join("bad-entry");
        std::fs::create_dir_all(bad.join(WARM_ROOT_STORE_DIR)).unwrap();
        let bad_kf_bytes = b"not-a-ckf";
        let good_meta = WarmRootMeta {
            version: WARM_ROOT_CACHE_VERSION,
            cache_key: k_disk.clone(),
            kf_blake3: blake3::hash(bad_kf_bytes).to_hex().to_string(),
            root_ns: 50_000_000,
            always_sample: false,
            statuses: vec![None],
            failed_assertions: vec![Vec::new()],
            lifecycle_resets: Vec::new(),
            node_slice_ns: vec![0],
        };
        let reset_entry = |meta: &WarmRootMeta, kf: Option<&[u8]>| {
            std::fs::write(
                bad.join(WARM_ROOT_META_FILE),
                WarmRootEnvelope::seal(meta).unwrap(),
            )
            .unwrap();
            let kf_path = bad.join(WARM_ROOT_KF_FILE);
            match kf {
                Some(bytes) => std::fs::write(kf_path, bytes).unwrap(),
                None => {
                    let _ = std::fs::remove_file(kf_path);
                }
            }
        };
        let expect_corrupt = |expected_substr: &str, exp_key: Option<&str>| {
            let err = match load_warm_root(
                cfg.clone(),
                &bad,
                exp_key,
                EdgeBuckets::Presence,
                Vec::new(),
            ) {
                Ok(_) => panic!("expected Corrupt error containing {expected_substr:?}"),
                Err(WarmRootLoadError::Corrupt(e)) => format!("{e:#}"),
                Err(WarmRootLoadError::Runtime(e)) => {
                    panic!("expected Corrupt error, got Runtime: {e:#}")
                }
            };
            assert!(
                err.contains(expected_substr),
                "expected error containing {expected_substr:?}, got {err:?}"
            );
        };

        // 1. Missing root.kf
        reset_entry(&good_meta, None);
        expect_corrupt("reading warm-root keyframe", Some(&k_disk));

        // 2. Tampered meta.json envelope digest (#3001)
        reset_entry(&good_meta, Some(bad_kf_bytes));
        let mut tampered_env = WarmRootEnvelope::seal(&good_meta).unwrap();
        let last = tampered_env.len() - 10;
        tampered_env[last] ^= 0x01;
        std::fs::write(bad.join(WARM_ROOT_META_FILE), &tampered_env).unwrap();
        expect_corrupt("warm-root metadata digest mismatch", Some(&k_disk));

        // 3. Wrong version
        let mut wrong_ver = good_meta.clone();
        wrong_ver.version = 999;
        reset_entry(&wrong_ver, Some(bad_kf_bytes));
        expect_corrupt("warm-root cache version", Some(&k_disk));

        // 4. Key mismatch (#3000)
        reset_entry(&good_meta, Some(bad_kf_bytes));
        expect_corrupt("warm-root cache key mismatch", Some("other-key"));

        // 5. Node count mismatch
        let mut wrong_nodes = good_meta.clone();
        wrong_nodes.statuses = vec![None, None];
        reset_entry(&wrong_nodes, Some(bad_kf_bytes));
        expect_corrupt("warm-root metadata node count mismatch", Some(&k_disk));

        // 6. Keyframe digest mismatch (#3001)
        reset_entry(&good_meta, Some(b"other-kf-bytes"));
        expect_corrupt("warm-root keyframe digest mismatch", Some(&k_disk));

        // 7. Corrupted/truncated root.kf (passes digest, fails decoder)
        reset_entry(&good_meta, Some(bad_kf_bytes));
        expect_corrupt("decoding warm-root cluster keyframe", Some(&k_disk));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_mutations_cover_clock_and_asymmetric_only_and_respect_quiesce_window() {
        let mut cfg = config(ExploreMode::Guided);
        cfg.max_branches = 1_000;
        cfg.template.buggify_enabled = false;
        cfg.template.fault_window = 50..500;
        cfg.template.nemesis = Some(NemesisConfig {
            tick_ns: 40,
            asymmetric_partition_prob_ppm: 50_000,
            clock_step_prob_ppm: 50_000,
            max_clock_step_ns: 25_000_000,
            clock_drift_prob_ppm: 50_000,
            max_clock_drift_ppm: 1_500,
            clog_prob_ppm: 50_000,
            pause_prob_ppm: 50_000,
            eligible_nodes: vec![0, 1, 2],
            ..NemesisConfig::default()
        });
        let mut s = Search::new(&cfg, 50, 1, 4);
        let first = s.next_job().expect("root");
        // Seed a feature inside the quiesce tail (at 700 > fault_window.end=500).
        s.take(first, result(&[(feature(1), 700)], 1_000));

        let mut saw_asym = false;
        let mut saw_step = false;
        let mut saw_drift = false;
        for _ in 0..400 {
            let job = s.next_job().expect("fork");
            // Lineage step timestamps must stay strictly increasing and < fault_window.end.
            for win in job.lineage.windows(2) {
                assert!(
                    win[0].from_ns < win[1].from_ns,
                    "lineage from_ns not strictly increasing: {:?}",
                    job.lineage
                );
            }
            let step = job.lineage.last().expect("step");
            assert!(
                step.from_ns < 500,
                "fork step at {} entered quiesce tail >= 500",
                step.from_ns
            );
            for (delay_ns, _) in &step.delayed_faults {
                assert!(
                    step.from_ns.saturating_add(*delay_ns) < 500,
                    "delayed fault at {}+{} entered quiesce tail >= 500",
                    step.from_ns,
                    delay_ns
                );
            }
            for f in &step.faults {
                match f {
                    BranchFault::Partition { .. } => {
                        panic!("symmetric Partition emitted when partition_prob_ppm == 0")
                    }
                    BranchFault::AsymmetricPartition { blocked } => {
                        saw_asym = true;
                        assert!(!blocked.is_empty());
                    }
                    BranchFault::StepClock { node, delta_ns } => {
                        saw_step = true;
                        assert!([0, 1, 2].contains(node));
                        assert!((1..=25_000_000).contains(delta_ns));
                    }
                    BranchFault::SetClockDrift { node, drift_ppm } => {
                        saw_drift = true;
                        assert!([0, 1, 2].contains(node));
                        assert!((-1_500..=1_500).contains(drift_ppm));
                    }
                    BranchFault::ClogNode { until_ns, .. } => {
                        assert!(*until_ns <= 500, "clog until_ns {until_ns} exceeded 500");
                    }
                    _ => {}
                }
            }
            s.take(job, result(&[(feature(1), 700)], 1_000));
        }
        assert!(
            saw_asym && saw_step && saw_drift,
            "missing ops: asym={saw_asym} step={saw_step} drift={saw_drift}"
        );
    }

    #[test]
    fn apply_quiesce_faults_validates_window_and_restores_cluster_state() {
        let make_node = |name: &str, role: NodeRole, drift_ppm: i32| ClusterNodeConfig {
            name: name.into(),
            role,
            config: rewind_vmm::Config {
                kernel: PathBuf::from("/dev/null"),
                initrd: Vec::new(),
                image: None,
                layers: Vec::new(),
                mem_bytes: 64 * 1024 * 1024,
                cmdline: String::new(),
                seed: [0u8; 32],
                epoch: 1_700_000_000,
                quantum: 5_000,
                schedule: rewind_trace::schedule::Schedule::default(),
                cpu: CpuModel::Host,
                clock: ClockSource::Exits,
                preemption: rewind_vmm::Preemption::AtExits,
                extras: rewind_vmm::Extras::Absent,
                net: None,
                fb: None,
                disk_mib: None,
                disk_image: None,
                disk_image_hash: None,
                disk_dir: None,
                disk_attached: false,
                nested_kvm: false,
                coverage: false,
                virtio_devices: true,
                virtio_devices_v2: true,
                fast_cluster_exits: true,
            },
            clock_skew_ns: 0,
            clock_drift_ppm: drift_ppm,
            base_seed: 0,
        };
        let mut base = ClusterConfig {
            nodes: vec![
                make_node("n0", NodeRole::Service, 150),
                make_node("n1", NodeRole::Service, -200),
                make_node("driver", NodeRole::Driver, 0),
            ],
            network: NetSwitchConfig::default(),
            stop_when: StopWhen::All,
            max_virtual_ns: Some(5_000_000_000),
            stop_at_step: None,
            slice_ns: 50_000,
            parallel: false,
        };

        // Zero quiesce is a no-op.
        assert_eq!(apply_quiesce_faults(&mut base, 1_000_000_000, 0).unwrap(), None);
        assert!(base.network.faults.is_empty());

        // Missing max_virtual_ns is rejected.
        let mut unbounded = base.clone();
        unbounded.max_virtual_ns = None;
        let err = apply_quiesce_faults(&mut unbounded, 1_000_000_000, 1_000).unwrap_err();
        assert!(err.to_string().contains("max_virtual_ms"), "{err}");

        // warm_ms + quiesce_ms >= max_virtual_ms is rejected.
        let mut too_long = base.clone();
        let err = apply_quiesce_faults(&mut too_long, 1_000_000_000, 4_000).unwrap_err();
        assert!(err.to_string().contains("must be less than max_virtual_ms"), "{err}");

        // Valid quiesce schedules recovery faults at max_virtual_ns - quiesce_ns
        // for all non-driver nodes while preserving baseline clock drift.
        let mut valid = base.clone();
        let quiesce_at = apply_quiesce_faults(&mut valid, 1_000_000_000, 1_500)
            .unwrap()
            .expect("quiesce_at_ns");
        assert_eq!(quiesce_at, 3_500_000_000);
        let faults: Vec<&FaultKind> = valid
            .network
            .faults
            .iter()
            .map(|sf| {
                assert_eq!(sf.at_ns, 3_500_000_000);
                &sf.kind
            })
            .collect();
        assert_eq!(
            faults,
            vec![
                &FaultKind::SetNemesis { enabled: false },
                &FaultKind::Heal,
                &FaultKind::UnclogAll,
                &FaultKind::Resume { node: 0 },
                &FaultKind::Restart { node: 0 },
                &FaultKind::SetClockDrift {
                    node: 0,
                    drift_ppm: 150,
                },
                &FaultKind::Resume { node: 1 },
                &FaultKind::Restart { node: 1 },
                &FaultKind::SetClockDrift {
                    node: 1,
                    drift_ppm: -200,
                },
            ]
        );
    }

    #[test]
    fn nemesis_config_json_omits_zero_new_fields_for_legacy_hash_compat() {
        let cfg = NemesisConfig {
            tick_ns: 50_000_000,
            partition_prob_ppm: 100_000,
            heal_prob_ppm: 200_000,
            eligible_nodes: vec![0, 1, 2],
            ..NemesisConfig::default()
        };
        let json = serde_json::to_string(&cfg).expect("serialize NemesisConfig");
        assert!(!json.contains("asymmetric_partition_prob_ppm"), "{json}");
        assert!(!json.contains("clock_step_prob_ppm"), "{json}");
        assert!(!json.contains("max_clock_step_ns"), "{json}");
        assert!(!json.contains("clock_drift_prob_ppm"), "{json}");
        assert!(!json.contains("max_clock_drift_ppm"), "{json}");
        let roundtrip: NemesisConfig = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(roundtrip, cfg);
    }

    #[test]
    fn nemesis_materialization_and_ddmin_shrinks_large_fault_trace_to_minimal_pair() {
        let root_ns = 100_000_000u64;
        let orig_step = LineageStep {
            from_ns: root_ns,
            seed: 5,
            schedule: 7,
            buggify: false,
            nemesis: true,
            force_buggify: Vec::new(),
            faults: Vec::new(),
            delayed_faults: Vec::new(),
        };
        let fail = BranchOutcome {
            seed: 5,
            schedule: 7,
            passed: false,
            stop: ClusterStop::Completed,
            cluster_ns: 2_000_000_000,
            cluster_step: 100,
            wall_ms: 10,
            rewind_us: 500,
            pages_rewritten: 0,
            failure_reasons: vec!["node drv: exit status 1".into()],
            depth: 0,
            lineage: vec![orig_step.clone()],
            features: 0,
            new_features: 0,
            corpus_entry: None,
            at_ms: 10,
            budget_cutoff: false,
            error: None,
        };

        // 24 nemesis-fired faults; ONLY the coupled pair Crash(0) @ +600ms and
        // Restart(0) @ +900ms reproduces the failure.
        let mut nemesis_faults: Vec<(u64, BranchFault)> = Vec::new();
        for k in 1u64..=24 {
            let at_ns = root_ns + k * 50_000_000;
            let f = match k {
                12 => BranchFault::Crash { node: 0 },
                18 => BranchFault::Restart { node: 0 },
                n if n % 3 == 0 => BranchFault::Heal,
                n if n % 2 == 0 => BranchFault::StepClock {
                    node: 1,
                    delta_ns: 10_000_000,
                },
                _ => BranchFault::Partition {
                    groups: vec![vec![1], vec![0, 2]],
                },
            };
            nemesis_faults.push((at_ns, f));
        }

        let eval = |cand: &[LineageStep]| -> BranchOutcome {
            let has_nem = cand.iter().any(|s| s.nemesis);
            let has_crash = cand.iter().any(|s| {
                s.delayed_faults
                    .iter()
                    .any(|(d, f)| *d == 600_000_000 && *f == BranchFault::Crash { node: 0 })
            });
            let has_restart = cand.iter().any(|s| {
                s.delayed_faults
                    .iter()
                    .any(|(d, f)| *d == 900_000_000 && *f == BranchFault::Restart { node: 0 })
            });
            let failed = has_nem || (has_crash && has_restart);
            BranchOutcome {
                passed: !failed,
                failure_reasons: if failed {
                    fail.failure_reasons.clone()
                } else {
                    Vec::new()
                },
                lineage: cand.to_vec(),
                ..fail.clone()
            }
        };

        let first = minimize_lineage_with(root_ns, &fail, MAX_MINIMIZE_TRIALS, &mut |batch| {
            BatchEval {
                outcomes: batch.iter().map(|c| Some(eval(c))).collect(),
                transport_error: None,
            }
        });
        assert!(first.outcome.lineage[0].nemesis);

        let final_sum = try_materialize_and_minimize_nemesis(
            root_ns,
            &fail,
            first,
            &nemesis_faults,
            MAX_MINIMIZE_TRIALS,
            &mut |batch| BatchEval {
                outcomes: batch.iter().map(|c| Some(eval(c))).collect(),
                transport_error: None,
            },
        );
        assert_eq!(final_sum.nemesis_materialized_faults, 24);
        assert!(!final_sum.incomplete, "ddmin must finish within budget: {final_sum:?}");
        assert_eq!(final_sum.outcome.lineage.len(), 1);
        let step = &final_sum.outcome.lineage[0];
        assert!(!step.nemesis, "minimized step must disable nemesis");
        assert!(step.faults.is_empty());
        assert_eq!(
            step.delayed_faults,
            vec![
                (600_000_000, BranchFault::Crash { node: 0 }),
                (900_000_000, BranchFault::Restart { node: 0 }),
            ]
        );
    }

    #[test]
    fn nemesis_materialization_preserves_verified_reduction_on_mismatch() {
        let root_ns = 50_000_000u64;
        let orig = LineageStep {
            from_ns: root_ns,
            seed: 1,
            schedule: 2,
            buggify: false,
            nemesis: true,
            force_buggify: Vec::new(),
            faults: Vec::new(),
            delayed_faults: Vec::new(),
        };
        let fail = BranchOutcome {
            seed: 1,
            schedule: 2,
            passed: false,
            stop: ClusterStop::Completed,
            cluster_ns: 500_000_000,
            cluster_step: 50,
            wall_ms: 5,
            rewind_us: 100,
            pages_rewritten: 0,
            failure_reasons: vec!["node drv: exit status 2".into()],
            depth: 0,
            lineage: vec![orig.clone()],
            features: 0,
            new_features: 0,
            corpus_entry: None,
            at_ms: 5,
            budget_cutoff: false,
            error: None,
        };
        let pre = MinimizeSummary {
            outcome: fail.clone(),
            nemesis_materialized_faults: 0,
            trials: 2,
            error_trials: 0,
            incomplete: false,
            error: None,
        };
        // Materialized replay passes (does not reproduce the failure).
        let after = try_materialize_and_minimize_nemesis(
            root_ns,
            &fail,
            pre,
            &[(100_000_000, BranchFault::Heal)],
            MAX_MINIMIZE_TRIALS,
            &mut |batch| BatchEval {
                outcomes: batch
                    .iter()
                    .map(|c| {
                        Some(BranchOutcome {
                            passed: true,
                            failure_reasons: Vec::new(),
                            lineage: c.clone(),
                            ..fail.clone()
                        })
                    })
                    .collect(),
                transport_error: None,
            },
        );
        assert_eq!(after.nemesis_materialized_faults, 0);
        assert_eq!(after.outcome.lineage, vec![orig]);
        assert_eq!(after.trials, 3);
    }

    #[test]
    fn group_failures_deduplicates_by_signature_in_first_seen_order() {
        let mk = |seed: u64, passed: bool, reasons: Vec<&str>, error: Option<&str>| BranchOutcome {
            seed,
            schedule: seed,
            passed,
            stop: ClusterStop::Completed,
            cluster_ns: seed * 1_000_000,
            cluster_step: seed,
            wall_ms: 10,
            rewind_us: 100,
            pages_rewritten: 0,
            failure_reasons: reasons.into_iter().map(String::from).collect(),
            depth: 1,
            lineage: Vec::new(),
            features: 0,
            new_features: 0,
            corpus_entry: None,
            at_ms: 10,
            budget_cutoff: false,
            error: error.map(String::from),
        };
        let outcomes = vec![
            mk(1, true, vec![], None),
            mk(2, false, vec!["node drv: exit status 1"], None),
            mk(3, false, vec!["node n0: crash"], None),
            mk(4, false, vec!["node drv: exit status 1"], None),
            mk(5, false, vec![], Some("worker transport error")),
            mk(6, false, vec!["node n0: crash"], None),
            mk(7, false, vec!["node drv: exit status 1"], None),
        ];
        let groups = group_failures(&outcomes);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0.count, 3);
        assert_eq!(groups[0].0.first_seed, 2);
        assert_eq!(groups[0].0.signature, "Completed: node drv: exit status 1");
        assert_eq!(groups[1].0.count, 2);
        assert_eq!(groups[1].0.first_seed, 3);
        assert_eq!(groups[1].0.signature, "Completed: node n0: crash");
    }

    #[test]
    fn canonicalize_failure_reason_allows_ddmin_and_dedup_across_shifted_assertion_steps() {
        let root_ns = 100_000_000u64;
        let mut faults = Vec::new();
        for k in 1u64..=16 {
            let f = if k == 9 {
                BranchFault::Crash { node: 0 }
            } else {
                BranchFault::Heal
            };
            faults.push((k * 50_000_000, f));
        }
        let step = LineageStep {
            from_ns: root_ns,
            seed: 47,
            schedule: 5,
            buggify: false,
            nemesis: false,
            force_buggify: Vec::new(),
            faults: Vec::new(),
            delayed_faults: faults,
        };
        let fail = BranchOutcome {
            seed: 47,
            schedule: 5,
            passed: false,
            stop: ClusterStop::Completed,
            cluster_ns: 2_000_000_000,
            cluster_step: 100,
            wall_ms: 10,
            rewind_us: 100,
            pages_rewritten: 0,
            failure_reasons: vec![
                "node driver: step 23441: always \"post_quiesce_durable_write\" failed: canary via n1: timeout".into(),
                "node driver: exited with code 1".into(),
            ],
            depth: 0,
            lineage: vec![step],
            features: 0,
            new_features: 0,
            corpus_entry: None,
            at_ms: 10,
            budget_cutoff: false,
            error: None,
        };

        // Every time irrelevant faults are deleted, the failing step number and
        // dynamic detail text shift, yet the same assertion still fails as long
        // as Crash(0) @ 450ms remains. If Crash(0) is dropped, a DIFFERENT
        // assertion fails (which ddmin must reject).
        let summary = minimize_lineage_with(root_ns, &fail, MAX_MINIMIZE_TRIALS, &mut |batch| {
            let outcomes = batch
                .iter()
                .map(|cand| {
                    let count: usize = cand.iter().map(|s| s.delayed_faults.len()).sum();
                    let has_crash = cand.iter().any(|s| {
                        s.delayed_faults
                            .iter()
                            .any(|(_, f)| *f == BranchFault::Crash { node: 0 })
                    });
                    let shifted_step = 20_000 + count * 100;
                    let reasons = if has_crash {
                        vec![
                            format!(
                                "node driver: step {shifted_step}: always \"post_quiesce_durable_write\" failed: canary via n2: count={count}"
                            ),
                            "node driver: exited with code 1".into(),
                        ]
                    } else {
                        vec![
                            format!(
                                "node driver: step {shifted_step}: always \"different_invariant\" failed: unrelated"
                            ),
                            "node driver: exited with code 1".into(),
                        ]
                    };
                    Some(BranchOutcome {
                        passed: false,
                        failure_reasons: reasons,
                        lineage: cand.clone(),
                        ..fail.clone()
                    })
                })
                .collect();
            BatchEval {
                outcomes,
                transport_error: None,
            }
        });
        assert!(!summary.incomplete, "{summary:?}");
        assert_eq!(summary.outcome.lineage.len(), 1);
        assert_eq!(
            summary.outcome.lineage[0].delayed_faults,
            vec![(450_000_000, BranchFault::Crash { node: 0 })]
        );

        // Deduplication groups shifted steps & detail text under one signature,
        // while keeping distinct assertion IDs separate.
        let mut other_step = fail.clone();
        other_step.seed = 48;
        other_step.failure_reasons = vec![
            "node driver: step 19812: always \"post_quiesce_durable_write\" failed: canary via n3: no leader".into(),
            "node driver: exited with code 1".into(),
        ];
        let mut other_inv = fail.clone();
        other_inv.seed = 49;
        other_inv.failure_reasons = vec![
            "node driver: step 19812: unreachable \"split_brain\" reached: term=4".into(),
            "node driver: exited with code 1".into(),
        ];
        let groups = group_failures(&[fail, other_step, other_inv]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0.count, 2);
        assert_eq!(
            groups[0].0.signature,
            "Completed: node driver: always \"post_quiesce_durable_write\" failed; node driver: exited with code 1"
        );
        assert_eq!(groups[1].0.count, 1);
        assert_eq!(
            groups[1].0.signature,
            "Completed: node driver: unreachable \"split_brain\" reached; node driver: exited with code 1"
        );
    }

    #[test]
    fn systematic_failure_circuit_breaker_and_max_failure_groups() {
        let make_fail = |sig: &str, budget_cutoff: bool| {
            let mut r = result(&[], 1_000);
            r.outcome.passed = false;
            r.outcome.failure_reasons = vec![sig.to_string()];
            r.outcome.budget_cutoff = budget_cutoff;
            r
        };
        let make_pass = || result(&[], 1_000);

        // 1. Systematic failure triggers after 10 runs with >= 80% on one canonical signature.
        let mut cfg = config(ExploreMode::Flat);
        cfg.max_branches = 100;
        cfg.stop_on_failure = false;
        cfg.abort_on_systematic_failure = true;
        let mut s = Search::new(&cfg, 0, 1, 1);
        for i in 0..9 {
            let job = s.next_job().expect("job before threshold");
            if i == 0 {
                s.take(job, make_pass());
            } else {
                s.take(
                    job,
                    make_fail(
                        &format!("node driver: step {}: always \"init\" failed: err {i}", 100 + i),
                        false,
                    ),
                );
            }
            assert!(s.aborted_reason.is_none(), "must not abort before 10 runs");
        }
        // 10th run makes 9/10 (90%) failing with the same canonical signature -> abort.
        let job = s.next_job().expect("10th job");
        s.take(
            job,
            make_fail("node driver: step 999: always \"init\" failed: err 9", false),
        );
        assert!(
            s.next_job().is_none(),
            "search must stop dispatching once systematic failure aborts"
        );
        let res = s.finish();
        assert!(
            res.aborted_reason
                .as_deref()
                .is_some_and(|r| r.contains("9/10") && r.contains("always \"init\" failed")),
            "unexpected aborted_reason: {:?}",
            res.aborted_reason
        );

        // 2. Diverse failure signatures below 80% do NOT trigger systematic abort.
        let mut s_div = Search::new(&cfg, 0, 1, 1);
        for i in 0..12 {
            let job = s_div.next_job().expect("diverse job");
            let sig = if i % 2 == 0 {
                "node driver: always \"inv_a\" failed"
            } else {
                "node driver: always \"inv_b\" failed"
            };
            s_div.take(job, make_fail(sig, false));
        }
        assert!(s_div.aborted_reason.is_none());
        assert!(s_div.next_job().is_some());

        // 3. Budget-cutoff failures do NOT count toward systematic abort.
        let mut s_cut = Search::new(&cfg, 0, 1, 1);
        for _ in 0..12 {
            let job = s_cut.next_job().expect("cutoff job");
            s_cut.take(job, make_fail("node driver: always \"init\" failed", true));
        }
        assert!(s_cut.aborted_reason.is_none());

        // 4. max_failure_groups stops dispatch as soon as N distinct signatures appear.
        let mut cfg_groups = config(ExploreMode::Flat);
        cfg_groups.max_branches = 100;
        cfg_groups.stop_on_failure = false;
        cfg_groups.max_failure_groups = Some(2);
        let mut s_grp = Search::new(&cfg_groups, 0, 1, 1);
        let j1 = s_grp.next_job().unwrap();
        s_grp.take(j1, make_fail("node driver: step 1: always \"a\" failed: x", false));
        assert!(s_grp.next_job().is_some());
        let j2 = s_grp.next_job().unwrap();
        s_grp.take(j2, make_fail("node driver: step 2: always \"a\" failed: y", false));
        // Still only 1 distinct canonical signature -> keep dispatching.
        assert!(s_grp.next_job().is_some());
        let j3 = s_grp.next_job().unwrap();
        s_grp.take(j3, make_fail("node driver: step 3: always \"b\" failed: z", false));
        // Now 2 distinct canonical signatures -> stop dispatching.
        assert!(s_grp.next_job().is_none());
        assert!(s_grp.finish().aborted_reason.is_none());
    }

    #[test]
    fn default_explore_jobs_scales_with_node_count() {
        let one = default_explore_jobs(1);
        let four = default_explore_jobs(4);
        assert!(one >= 1);
        assert!(four >= 1);
        assert!(four <= one);
        assert_eq!(default_explore_jobs(0), one);
    }

    #[test]
    fn warm_root_cache_key_distinguishes_warm_until_signal() {
        let dir = std::env::temp_dir().join(format!(
            "rewind-warm-signal-key-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let kpath = dir.join("vmlinux");
        std::fs::write(&kpath, b"fake-kernel").unwrap();
        let cfg = ClusterConfig {
            nodes: vec![ClusterNodeConfig {
                name: "n0".into(),
                role: NodeRole::Driver,
                clock_skew_ns: 0,
                clock_drift_ppm: 0,
                base_seed: 0,
                config: rewind_vmm::Config {
                    kernel: kpath,
                    initrd: Vec::new(),
                    image: None,
                    layers: Vec::new(),
                    mem_bytes: 64 * 1024 * 1024,
                    cmdline: String::new(),
                    seed: [0u8; 32],
                    epoch: 1_700_000_000,
                    quantum: 5_000,
                    schedule: rewind_trace::schedule::Schedule::default(),
                    cpu: CpuModel::V3,
                    clock: ClockSource::Exits,
                    preemption: rewind_vmm::Preemption::AtExits,
                    extras: rewind_vmm::Extras::Absent,
                    net: None,
                    fb: None,
                    disk_mib: None,
                    disk_image: None,
                    disk_image_hash: None,
                    disk_dir: None,
                    disk_attached: false,
                    nested_kvm: false,
                    coverage: false,
                    virtio_devices: true,
                    virtio_devices_v2: true,
                    fast_cluster_exits: true,
                },
            }],
            network: NetSwitchConfig::default(),
            stop_when: StopWhen::All,
            max_virtual_ns: Some(1_000_000_000),
            stop_at_step: None,
            slice_ns: 1_000_000,
            parallel: false,
        };
        let k_fixed = warm_root_cache_key(&cfg, 50_000_000).unwrap();
        let k_none = warm_root_cache_key_with_signal(&cfg, 50_000_000, None).unwrap();
        let k_ready = warm_root_cache_key_with_signal(&cfg, 50_000_000, Some("ready")).unwrap();
        let k_init = warm_root_cache_key_with_signal(&cfg, 50_000_000, Some("init")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(k_fixed, k_none);
        assert_ne!(k_fixed, k_ready);
        assert_ne!(k_ready, k_init);
    }
}
