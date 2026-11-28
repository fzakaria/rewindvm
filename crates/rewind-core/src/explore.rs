//! Multi-process warm cluster exploration pool.
//!
//! Each worker runs in its own OS process (`rewind cluster _explore-worker`),
//! eliminating cross-worker Linux `mmap_lock` and KVM MMU notifier contention.
//! Each worker boots the cluster once up to `root_until_ns`, takes an in-RAM
//! [`Cluster::checkpoint`], and then services a stream of [`BranchConfig`] jobs
//! via fast in-place [`Cluster::rewind_with_branch`] + zero-I/O in-memory
//! judging.

use std::collections::HashSet;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rewind_trace::cluster::ClusterSpecFile;
use rewind_trace::verdict::Verdict;
use rewind_vmm::cluster::{
    BranchConfig, Cluster, ClusterCheckpointId, ClusterConfig, ClusterNodeConfig, ClusterObserver,
    ClusterStop, NodeRole, StopWhen,
};
use rewind_vmm::disk::DiskFaultConfig;
use rewind_vmm::net::{LinkOverride, NemesisConfig, NetSwitchConfig};
use rewind_vmm::{ClockSource, CpuModel, DirtyLog};
use serde::{Deserialize, Serialize};

use crate::cluster::{
    ClusterRun, ClusterRunOptions, InMemoryJudgeObserver, PreparedClusterTemplate,
    append_cluster_stop_failure, format_reason, judge_cluster_node_with_assertions,
};
use crate::home::{Guest, Home};
use crate::run::Keyframes;

const FRAME_MAGIC: [u8; 4] = *b"RWE1";
const WORKER_ACTIVE_ENV: &str = "REWIND_EXPLORE_WORKER_ACTIVE";

/// One reproducible branch step in a multiverse exploration lineage.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LineageStep {
    pub from_ns: u64,
    pub until_ns: Option<u64>,
    pub seed: u64,
    pub schedule: u64,
}

/// Result of running one warm-rewound branch inside an exploration worker.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BranchOutcome {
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
    /// Depth in the multiverse tree (`0` = direct child of root checkpoint).
    #[serde(default)]
    pub depth: usize,
    /// Full reproducible sequence of branch steps from the root checkpoint.
    #[serde(default)]
    pub lineage: Vec<LineageStep>,
}

/// Result of advancing a worker along a lineage to an intermediate virtual
/// timestamp and taking an in-RAM checkpoint for multiverse tree branching.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct FrontierStepResult {
    cp_index: Option<usize>,
    cluster_ns: u64,
    cluster_step: u64,
    state_hash: [u8; 32],
    rewind_us: u64,
    pages_rewritten: usize,
    /// Present when the cluster finished/stopped before reaching `until_ns`.
    completed: Option<BranchOutcome>,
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
    },
    RunBranch {
        checkpoint_idx: usize,
        branch_json: String,
        wall_timeout_ms: Option<u64>,
    },
    /// Rewinds to `checkpoints[0]` (root), replays `prefix_branches` through
    /// `prefix_until_ns`, and takes a new in-RAM checkpoint (or finishes if the
    /// cluster stops early).
    MaterializeFrontier {
        prefix_branches_json: Vec<String>,
        prefix_until_ns: Vec<u64>,
        wall_timeout_ms: Option<u64>,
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
    Branch(std::result::Result<BranchOutcome, String>),
    Frontier(std::result::Result<FrontierStepResult, String>),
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

struct NoopObserver;
impl ClusterObserver for NoopObserver {}

/// Entrypoint for `rewind cluster _explore-worker`: boots one warm sequential
/// cluster, takes an in-RAM root checkpoint at `root_until_ns`, and serves
/// branch evaluation requests over stdin/stdout until `Shutdown` or EOF.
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
    }) = read_frame::<_, ExploreReq>(&mut stdin)?
    else {
        return Ok(());
    };

    let network: NetSwitchConfig =
        serde_json::from_str(&network_json).context("decoding explore worker network config")?;
    let base_config = ClusterConfig {
        nodes,
        network,
        stop_when,
        max_virtual_ns,
        stop_at_step,
        slice_ns,
        // Always run sequential inside each dedicated worker process so workers
        // never oversubscribe cores.
        parallel: false,
    };
    let node_meta: Vec<(String, NodeRole)> = base_config
        .nodes
        .iter()
        .map(|n| (n.name.clone(), n.role))
        .collect();

    let boot_started = Instant::now();
    let mut cluster = match Cluster::boot(base_config, DirtyLog::On) {
        Ok(c) => c,
        Err(e) => {
            let _ = write_frame(&mut stdout, &ExploreResp::Error(format!("{e:#}")));
            return Ok(());
        }
    };
    if root_until_ns > 0 {
        let mut noop = NoopObserver;
        if let Err(e) = cluster.run(&mut noop, Some(root_until_ns), None) {
            let _ = write_frame(&mut stdout, &ExploreResp::Error(format!("{e:#}")));
            return Ok(());
        }
    }
    let root_cp = match cluster.checkpoint() {
        Ok(cp) => cp,
        Err(e) => {
            let _ = write_frame(&mut stdout, &ExploreResp::Error(format!("{e:#}")));
            return Ok(());
        }
    };
    let mut checkpoints: Vec<ClusterCheckpointId> = vec![root_cp];
    let boot_ms = boot_started.elapsed().as_millis() as u64;
    write_frame(
        &mut stdout,
        &ExploreResp::Ready {
            root_ns: cluster.cluster_ns(),
            root_step: cluster.cluster_step(),
            boot_ms,
        },
    )?;

    while let Some(req) = read_frame::<_, ExploreReq>(&mut stdin)? {
        match req {
            ExploreReq::RunBranch {
                checkpoint_idx,
                branch_json,
                wall_timeout_ms,
            } => {
                let res = (|| -> Result<BranchOutcome> {
                    let cp_id = *checkpoints
                        .get(checkpoint_idx)
                        .with_context(|| format!("unknown worker checkpoint index {checkpoint_idx}"))?;
                    let branch: BranchConfig = serde_json::from_str(&branch_json)
                        .context("decoding explore branch config")?;
                    let t_rewind = Instant::now();
                    let rstats = cluster.rewind_with_branch(cp_id, &branch)?;
                    let rewind_us = t_rewind.elapsed().as_micros() as u64;
                    let from_ns = cluster.cluster_ns();

                    let started = Instant::now();
                    let deadline = wall_timeout_ms.map(|ms| started + Duration::from_millis(ms));
                    let mut observer = InMemoryJudgeObserver::new(node_meta.len());
                    let outcome = cluster.run(&mut observer, None, deadline)?;
                    let wall_ms = started.elapsed().as_millis() as u64;

                    let mut failure_reasons = Vec::new();
                    for (idx, (name, role)) in node_meta.iter().enumerate() {
                        let no = &outcome.nodes[idx];
                        let assertions = std::mem::take(&mut observer.failed_assertions[idx]);
                        let node_verdict = judge_cluster_node_with_assertions(
                            *role,
                            stop_when,
                            outcome.stop,
                            observer.statuses[idx],
                            no.crashed,
                            assertions,
                        );
                        if let Verdict::Failed { reasons } = &node_verdict {
                            for r in reasons {
                                failure_reasons.push(format!("node {name}: {}", format_reason(r)));
                            }
                        }
                    }
                    append_cluster_stop_failure(outcome.stop, stop_when, &mut failure_reasons);

                    Ok(BranchOutcome {
                        seed: branch.seed,
                        schedule: branch.schedule,
                        passed: failure_reasons.is_empty(),
                        stop: outcome.stop,
                        cluster_ns: outcome.cluster_ns,
                        cluster_step: outcome.cluster_step,
                        wall_ms,
                        rewind_us,
                        pages_rewritten: rstats.pages_rewritten,
                        failure_reasons,
                        depth: 0,
                        lineage: vec![LineageStep {
                            from_ns,
                            until_ns: None,
                            seed: branch.seed,
                            schedule: branch.schedule,
                        }],
                    })
                })()
                .map_err(|e| format!("{e:#}"));
                write_frame(&mut stdout, &ExploreResp::Branch(res))?;
            }
            ExploreReq::MaterializeFrontier {
                prefix_branches_json,
                prefix_until_ns,
                wall_timeout_ms,
            } => {
                let res = (|| -> Result<FrontierStepResult> {
                    if prefix_branches_json.len() != prefix_until_ns.len() {
                        bail!("prefix_branches_json and prefix_until_ns length mismatch");
                    }
                    let started = Instant::now();
                    let deadline = wall_timeout_ms.map(|ms| started + Duration::from_millis(ms));
                    let mut total_rewind_us = 0u64;
                    let mut total_pages = 0usize;
                    let mut lineage = Vec::with_capacity(prefix_branches_json.len());

                    let t_rw = Instant::now();
                    let first_branch: Option<BranchConfig> = prefix_branches_json
                        .first()
                        .map(|s| serde_json::from_str(s))
                        .transpose()
                        .context("decoding first prefix branch")?;
                    let rstats = match &first_branch {
                        Some(b) => cluster.rewind_with_branch(checkpoints[0], b)?,
                        None => cluster.rewind(checkpoints[0])?,
                    };
                    total_rewind_us += t_rw.elapsed().as_micros() as u64;
                    total_pages += rstats.pages_rewritten;

                    let mut observer = InMemoryJudgeObserver::new(node_meta.len());
                    for (i, (b_json, &until_ns)) in prefix_branches_json
                        .iter()
                        .zip(prefix_until_ns.iter())
                        .enumerate()
                    {
                        let branch: BranchConfig = serde_json::from_str(b_json)
                            .context("decoding prefix branch config")?;
                        let last_seed = branch.seed;
                        let last_sched = branch.schedule;
                        let from_ns = cluster.cluster_ns();
                        if i > 0 {
                            let step_cp = cluster.checkpoint()?;
                            let t_s = Instant::now();
                            let rs = cluster.rewind_with_branch(step_cp, &branch)?;
                            total_rewind_us += t_s.elapsed().as_micros() as u64;
                            total_pages += rs.pages_rewritten;
                        }
                        lineage.push(LineageStep {
                            from_ns,
                            until_ns: Some(until_ns),
                            seed: branch.seed,
                            schedule: branch.schedule,
                        });
                        let outcome = cluster.run(&mut observer, Some(until_ns), deadline)?;
                        if outcome.stop != ClusterStop::Paused {
                            let mut failure_reasons = Vec::new();
                            for (idx, (name, role)) in node_meta.iter().enumerate() {
                                let no = &outcome.nodes[idx];
                                let assertions =
                                    std::mem::take(&mut observer.failed_assertions[idx]);
                                let node_verdict = judge_cluster_node_with_assertions(
                                    *role,
                                    stop_when,
                                    outcome.stop,
                                    observer.statuses[idx],
                                    no.crashed,
                                    assertions,
                                );
                                if let Verdict::Failed { reasons } = &node_verdict {
                                    for r in reasons {
                                        failure_reasons
                                            .push(format!("node {name}: {}", format_reason(r)));
                                    }
                                }
                            }
                            append_cluster_stop_failure(
                                outcome.stop,
                                stop_when,
                                &mut failure_reasons,
                            );
                            let state_hash = hash_cluster_state(&cluster)?;
                            return Ok(FrontierStepResult {
                                cp_index: None,
                                cluster_ns: outcome.cluster_ns,
                                cluster_step: outcome.cluster_step,
                                state_hash,
                                rewind_us: total_rewind_us,
                                pages_rewritten: total_pages,
                                completed: Some(BranchOutcome {
                                    seed: last_seed,
                                    schedule: last_sched,
                                    passed: failure_reasons.is_empty(),
                                    stop: outcome.stop,
                                    cluster_ns: outcome.cluster_ns,
                                    cluster_step: outcome.cluster_step,
                                    wall_ms: started.elapsed().as_millis() as u64,
                                    rewind_us: total_rewind_us,
                                    pages_rewritten: total_pages,
                                    failure_reasons,
                                    depth: i,
                                    lineage,
                                }),
                            });
                        }
                    }

                    let cp_id = cluster.checkpoint()?;
                    let cp_index = checkpoints.len();
                    checkpoints.push(cp_id);
                    let state_hash = hash_cluster_state(&cluster)?;
                    Ok(FrontierStepResult {
                        cp_index: Some(cp_index),
                        cluster_ns: cluster.cluster_ns(),
                        cluster_step: cluster.cluster_step(),
                        state_hash,
                        rewind_us: total_rewind_us,
                        pages_rewritten: total_pages,
                        completed: None,
                    })
                })()
                .map_err(|e| format!("{e:#}"));
                write_frame(&mut stdout, &ExploreResp::Frontier(res))?;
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

fn hash_cluster_state(cluster: &Cluster) -> Result<[u8; 32]> {
    let mut h = blake3::Hasher::new();
    h.update(&cluster.cluster_ns().to_le_bytes());
    h.update(&cluster.cluster_step().to_le_bytes());
    for opt in cluster.ram_hashes()? {
        match opt {
            Some(bytes) => {
                h.update(&[1]);
                h.update(&bytes);
            }
            None => {
                h.update(&[0]);
            }
        }
    }
    Ok(*h.finalize().as_bytes())
}

struct WorkerHandle {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    boot_ms: u64,
}

impl WorkerHandle {
    fn spawn_and_init(
        exe: &PathBuf,
        base_config: &ClusterConfig,
        root_until_ns: u64,
        pin_cpu: Option<usize>,
    ) -> Result<Self> {
        if std::env::var_os(WORKER_ACTIVE_ENV).is_some() {
            bail!(
                "refusing to recursively spawn explore worker process: binary ignored \
                 `cluster _explore-worker` (dispatch `rewind_core::explore::run_explore_worker_stdio()` \
                 or set `REWIND_EXPLORE_WORKER_BIN`)"
            );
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
            .with_context(|| format!("spawning explore worker {}", exe.display()))?;
        let mut stdin = BufWriter::new(
            child
                .stdin
                .take()
                .context("capturing explore worker stdin")?,
        );
        let mut stdout = BufReader::new(
            child
                .stdout
                .take()
                .context("capturing explore worker stdout")?,
        );
        let network_json =
            serde_json::to_string(&base_config.network).context("encoding explore network config")?;
        write_frame(
            &mut stdin,
            &ExploreReq::Init {
                nodes: base_config.nodes.clone(),
                network_json,
                stop_when: base_config.stop_when,
                max_virtual_ns: base_config.max_virtual_ns,
                stop_at_step: base_config.stop_at_step,
                slice_ns: base_config.slice_ns,
                root_until_ns,
            },
        )?;
        match read_frame::<_, ExploreResp>(&mut stdout)? {
            Some(ExploreResp::Ready { boot_ms, .. }) => Ok(Self {
                child,
                stdin,
                stdout,
                boot_ms,
            }),
            Some(ExploreResp::Error(e)) => bail!("explore worker init failed: {e}"),
            Some(_) => bail!("unexpected response from explore worker during init"),
            None => bail!("explore worker exited unexpectedly during init"),
        }
    }

    fn run_branch_from(
        &mut self,
        checkpoint_idx: usize,
        branch: BranchConfig,
        wall_timeout_ms: Option<u64>,
    ) -> Result<BranchOutcome> {
        let branch_json =
            serde_json::to_string(&branch).context("encoding explore branch config")?;
        write_frame(
            &mut self.stdin,
            &ExploreReq::RunBranch {
                checkpoint_idx,
                branch_json,
                wall_timeout_ms,
            },
        )?;
        match read_frame::<_, ExploreResp>(&mut self.stdout)? {
            Some(ExploreResp::Branch(Ok(out))) => Ok(out),
            Some(ExploreResp::Branch(Err(e))) => bail!("explore branch failed: {e}"),
            Some(ExploreResp::Error(e)) => bail!("explore worker error: {e}"),
            Some(_) => bail!("unexpected response from explore worker"),
            None => bail!("explore worker exited unexpectedly"),
        }
    }

    fn materialize_frontier(
        &mut self,
        prefix_branches: &[BranchConfig],
        prefix_until_ns: &[u64],
        wall_timeout_ms: Option<u64>,
    ) -> Result<FrontierStepResult> {
        let prefix_branches_json: Result<Vec<String>> = prefix_branches
            .iter()
            .map(|b| serde_json::to_string(b).context("encoding prefix branch config"))
            .collect();
        write_frame(
            &mut self.stdin,
            &ExploreReq::MaterializeFrontier {
                prefix_branches_json: prefix_branches_json?,
                prefix_until_ns: prefix_until_ns.to_vec(),
                wall_timeout_ms,
            },
        )?;
        match read_frame::<_, ExploreResp>(&mut self.stdout)? {
            Some(ExploreResp::Frontier(Ok(out))) => Ok(out),
            Some(ExploreResp::Frontier(Err(e))) => bail!("explore frontier failed: {e}"),
            Some(ExploreResp::Error(e)) => bail!("explore worker error: {e}"),
            Some(_) => bail!("unexpected response from explore worker"),
            None => bail!("explore worker exited unexpectedly"),
        }
    }
}

/// Configuration for multiverse tree-guided exploration across intermediate
/// virtual-time checkpoint depths.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MultiverseConfig {
    /// Sorted virtual-time checkpoint depths (ns) after `root_until_ns` at which
    /// frontier checkpoints are captured and branched.
    pub depth_ns: Vec<u64>,
    /// Number of child branches spawned from each frontier checkpoint.
    pub branch_factor: usize,
    /// Maximum number of state-hash-distinct frontier nodes retained per depth.
    pub frontier_width: usize,
    /// Maximum total completed leaf branches to execute.
    pub max_branches: usize,
    /// Starting deterministic seed for branch generation.
    pub base_seed: u64,
    /// Template perturbation settings applied to every generated branch.
    pub template: BranchConfig,
}

/// Summary of a multiverse tree-guided exploration run.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MultiverseResult {
    pub outcomes: Vec<BranchOutcome>,
    pub unique_states: usize,
    pub tree_depth: usize,
    pub frontier_checkpoints: usize,
}

/// High-level options for [`explore_cluster_spec`] (shared by CLI
/// `rewind cluster explore` and gRPC `ClusterService.Explore`).
#[derive(Clone, Debug)]
pub struct ExploreSpecOptions {
    pub warm_ms: u64,
    pub branches: usize,
    pub depth_ms: Vec<u64>,
    pub branch_factor: usize,
    pub frontier: usize,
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
    pub record_failure: bool,
    pub wall_timeout: Option<Duration>,
}

/// Structured result returned by [`explore_cluster_spec`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExploreReport {
    pub name: String,
    pub mode: String,
    pub workers: usize,
    pub warm_ms: u64,
    pub boot_ms: f64,
    pub elapsed_ms: u64,
    pub branches_per_sec: f64,
    pub total_branches: usize,
    pub passed: usize,
    pub failed: usize,
    pub unique_states: usize,
    pub tree_depth: usize,
    pub frontier_checkpoints: usize,
    pub avg_rewind_ms: f64,
    pub first_failure: Option<BranchOutcome>,
    pub recorded_run_id: Option<String>,
    pub outcomes: Vec<BranchOutcome>,
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        let _ = write_frame(&mut self.stdin, &ExploreReq::Shutdown);
        let _ = self.child.wait();
    }
}

/// Pool of warm, isolated OS worker processes that each boot a cluster root
/// once and execute branches via fast in-RAM checkpoint rewind.
pub struct ExplorePool {
    workers: Vec<WorkerHandle>,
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
    /// parallel.
    pub fn spawn(
        base_config: &ClusterConfig,
        root_until_ns: u64,
        worker_count: usize,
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

        let results: Vec<Result<WorkerHandle>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..count)
                .map(|wid| {
                    let exe_ref = &exe;
                    let cpus_ref = &pin_cpus;
                    s.spawn(move || {
                        let pin = (!cpus_ref.is_empty()).then(|| cpus_ref[wid % cpus_ref.len()]);
                        WorkerHandle::spawn_and_init(exe_ref, base_config, root_until_ns, pin)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("explore pool init thread panicked"))
                .collect()
        });
        let workers: Result<Vec<WorkerHandle>> = results.into_iter().collect();
        Ok(Self { workers: workers? })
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

    /// Runs `branches` across all warm worker processes via a lock-free work
    /// queue (zero batch barriers). If `stop_on_passed` is `Some(target)`,
    /// stops dispatching new branches as soon as a branch returns
    /// `passed == target`.
    pub fn run_branches(
        &mut self,
        branches: &[BranchConfig],
        wall_timeout: Option<Duration>,
        stop_on_passed: Option<bool>,
        mut on_outcome: impl FnMut(&BranchOutcome),
    ) -> Result<Vec<BranchOutcome>> {
        if branches.is_empty() {
            return Ok(Vec::new());
        }
        let next_idx = AtomicUsize::new(0);
        let stop_flag = AtomicBool::new(false);
        let (tx, rx) = mpsc::channel::<Result<BranchOutcome>>();
        let timeout_ms = wall_timeout.map(|d| d.as_millis() as u64);

        let mut outcomes = Vec::with_capacity(branches.len());
        let mut first_err: Option<anyhow::Error> = None;

        std::thread::scope(|s| {
            let next_ref = &next_idx;
            let stop_ref = &stop_flag;
            for worker in &mut self.workers {
                let tx = tx.clone();
                s.spawn(move || {
                    loop {
                        if stop_ref.load(Ordering::Acquire) {
                            break;
                        }
                        let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                        if idx >= branches.len() {
                            break;
                        }
                        let res = worker.run_branch_from(0, branches[idx].clone(), timeout_ms);
                        match &res {
                            Ok(o) if stop_on_passed == Some(o.passed) => {
                                stop_ref.store(true, Ordering::Release);
                            }
                            Err(_) => {
                                stop_ref.store(true, Ordering::Release);
                            }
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
                        first_err.get_or_insert(anyhow!(e));
                        stop_flag.store(true, Ordering::Release);
                    }
                }
            }
        });

        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(outcomes)
    }

    /// Runs multiverse tree-guided exploration across intermediate virtual-time
    /// depths `cfg.depth_ns`.
    ///
    /// At each depth level:
    /// 1. Workers materialize candidate frontier checkpoints in parallel from
    ///    the previous frontier, deduplicating by cluster RAM+step state hash
    ///    so redundant states are pruned and up to `cfg.frontier_width` novel
    ///    states advance to the next depth.
    /// 2. At the deepest frontier, workers materialize each frontier node once
    ///    in-RAM and fan out `cfg.branch_factor` child branches via sub-ms
    ///    in-place rewind, preserving full reproducible [`LineageStep`] paths.
    pub fn run_multiverse(
        &mut self,
        cfg: &MultiverseConfig,
        wall_timeout: Option<Duration>,
        stop_on_failure: bool,
        mut on_outcome: impl FnMut(&BranchOutcome),
    ) -> Result<MultiverseResult> {
        let timeout_ms = wall_timeout.map(|d| d.as_millis() as u64);
        let branch_factor = cfg.branch_factor.max(1);
        let frontier_width = cfg.frontier_width.max(1);
        let mut depths = cfg.depth_ns.clone();
        depths.sort_unstable();
        depths.dedup();

        let make_branch = |base: &BranchConfig, salt: u64| -> BranchConfig {
            let mut b = base.clone();
            b.seed = cfg.base_seed.wrapping_add(salt);
            b.schedule = salt.max(1);
            b
        };

        #[derive(Clone)]
        struct FrontierNode {
            prefix_branches: Vec<BranchConfig>,
            prefix_until_ns: Vec<u64>,
            lineage: Vec<LineageStep>,
        }

        let mut frontier: Vec<FrontierNode> = vec![FrontierNode {
            prefix_branches: Vec::new(),
            prefix_until_ns: Vec::new(),
            lineage: Vec::new(),
        }];
        let mut seen_states: HashSet<[u8; 32]> = HashSet::new();
        let mut outcomes: Vec<BranchOutcome> = Vec::new();
        let mut salt_counter: u64 = 1;
        let mut total_frontier_cps: usize = 0;
        let mut hit_failure = false;

        // Expand intermediate depths level-by-level across workers in parallel.
        for (level_idx, &depth_ns) in depths.iter().enumerate() {
            if hit_failure && stop_on_failure {
                break;
            }
            if outcomes.len() >= cfg.max_branches {
                break;
            }
            let mut candidates: Vec<(FrontierNode, BranchConfig)> = Vec::new();
            for node in &frontier {
                for _ in 0..branch_factor {
                    let b = make_branch(&cfg.template, salt_counter);
                    salt_counter += 1;
                    let mut next_node = node.clone();
                    next_node.prefix_branches.push(b.clone());
                    next_node.prefix_until_ns.push(depth_ns);
                    candidates.push((next_node, b));
                }
            }

            let next_idx = AtomicUsize::new(0);
            let stop_flag = AtomicBool::new(false);
            let (tx, rx) = mpsc::channel::<Result<(usize, FrontierStepResult)>>();
            let cand_ref = &candidates;
            let next_ref = &next_idx;
            let stop_ref = &stop_flag;
            let mut first_err: Option<anyhow::Error> = None;
            let mut next_frontier: Vec<FrontierNode> = Vec::new();

            std::thread::scope(|s| {
                for worker in &mut self.workers {
                    let tx = tx.clone();
                    s.spawn(move || {
                        loop {
                            if stop_ref.load(Ordering::Acquire) {
                                break;
                            }
                            let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                            if idx >= cand_ref.len() {
                                break;
                            }
                            let (ref node, _) = cand_ref[idx];
                            let res = worker
                                .materialize_frontier(
                                    &node.prefix_branches,
                                    &node.prefix_until_ns,
                                    timeout_ms,
                                )
                                .map(|r| (idx, r));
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
                        Ok((idx, step_res)) => {
                            if let Some(out) = step_res.completed {
                                if !out.passed {
                                    hit_failure = true;
                                    if stop_on_failure {
                                        stop_flag.store(true, Ordering::Release);
                                    }
                                }
                                on_outcome(&out);
                                outcomes.push(out);
                            } else if seen_states.insert(step_res.state_hash)
                                && next_frontier.len() < frontier_width
                            {
                                let (mut node, branch) = candidates[idx].clone();
                                let from_ns = node
                                    .lineage
                                    .last()
                                    .and_then(|l| l.until_ns)
                                    .unwrap_or(0);
                                node.lineage.push(LineageStep {
                                    from_ns,
                                    until_ns: Some(depth_ns),
                                    seed: branch.seed,
                                    schedule: branch.schedule,
                                });
                                next_frontier.push(node);
                                total_frontier_cps += 1;
                            }
                        }
                        Err(e) => {
                            first_err.get_or_insert(anyhow!(e));
                            stop_flag.store(true, Ordering::Release);
                        }
                    }
                }
            });

            if let Some(err) = first_err {
                return Err(err);
            }
            if next_frontier.is_empty() {
                frontier.clear();
                break;
            }
            frontier = next_frontier;
            let _ = level_idx;
        }

        // Leaf fan-out: assign frontier nodes across workers so each worker
        // materializes its frontier checkpoint ONCE in-RAM and runs all child
        // branches from that checkpoint at full sub-ms rewind speed.
        let remaining = cfg.max_branches.saturating_sub(outcomes.len());
        if !(hit_failure && stop_on_failure) && !frontier.is_empty() && remaining > 0 {
            let per_node = remaining.div_ceil(frontier.len()).max(1);
            let mut leaf_groups: Vec<(FrontierNode, Vec<BranchConfig>)> = Vec::new();
            let mut budgeted = 0usize;
            for node in frontier {
                let take = per_node.min(remaining.saturating_sub(budgeted));
                if take == 0 {
                    break;
                }
                let mut children = Vec::with_capacity(take);
                for _ in 0..take {
                    children.push(make_branch(&cfg.template, salt_counter));
                    salt_counter += 1;
                }
                budgeted += take;
                leaf_groups.push((node, children));
            }

            let next_group = AtomicUsize::new(0);
            let stop_flag = AtomicBool::new(false);
            let (tx, rx) = mpsc::channel::<Result<BranchOutcome>>();
            let groups_ref = &leaf_groups;
            let next_ref = &next_group;
            let stop_ref = &stop_flag;
            let depth_level = depths.len();
            let mut first_err: Option<anyhow::Error> = None;

            std::thread::scope(|s| {
                for worker in &mut self.workers {
                    let tx = tx.clone();
                    s.spawn(move || {
                        loop {
                            if stop_ref.load(Ordering::Acquire) {
                                break;
                            }
                            let gidx = next_ref.fetch_add(1, Ordering::Relaxed);
                            if gidx >= groups_ref.len() {
                                break;
                            }
                            let (ref node, ref children) = groups_ref[gidx];
                            let cp_idx = if node.prefix_branches.is_empty() {
                                0usize
                            } else {
                                match worker.materialize_frontier(
                                    &node.prefix_branches,
                                    &node.prefix_until_ns,
                                    timeout_ms,
                                ) {
                                    Ok(FrontierStepResult {
                                        cp_index: Some(ci),
                                        ..
                                    }) => ci,
                                    Ok(FrontierStepResult {
                                        completed: Some(out),
                                        ..
                                    }) => {
                                        if !out.passed && stop_on_failure {
                                            stop_ref.store(true, Ordering::Release);
                                        }
                                        let _ = tx.send(Ok(out));
                                        continue;
                                    }
                                    Ok(_) => continue,
                                    Err(e) => {
                                        stop_ref.store(true, Ordering::Release);
                                        let _ = tx.send(Err(e));
                                        break;
                                    }
                                }
                            };
                            for child in children {
                                if stop_ref.load(Ordering::Acquire) {
                                    break;
                                }
                                let res = worker
                                    .run_branch_from(cp_idx, child.clone(), timeout_ms)
                                    .map(|mut o| {
                                        o.depth = depth_level;
                                        let mut full = node.lineage.clone();
                                        full.extend(o.lineage);
                                        o.lineage = full;
                                        o
                                    });
                                match &res {
                                    Ok(o) if !o.passed && stop_on_failure => {
                                        stop_ref.store(true, Ordering::Release);
                                    }
                                    Err(_) => {
                                        stop_ref.store(true, Ordering::Release);
                                    }
                                    _ => {}
                                }
                                if tx.send(res).is_err() {
                                    break;
                                }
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
                            first_err.get_or_insert(anyhow!(e));
                            stop_flag.store(true, Ordering::Release);
                        }
                    }
                }
            });

            if let Some(err) = first_err {
                return Err(err);
            }
        }

        Ok(MultiverseResult {
            outcomes,
            unique_states: seen_states.len().max(1),
            tree_depth: depths.len(),
            frontier_checkpoints: total_frontier_cps,
        })
    }
}

/// High-level warm multi-process cluster exploration over a [`ClusterSpecFile`],
/// supporting both flat root branching and multiverse tree-guided exploration.
pub fn explore_cluster_spec(
    home: &Home,
    guest: &Guest,
    spec: &ClusterSpecFile,
    spec_dir: &Path,
    spec_source: &str,
    opts: &ExploreSpecOptions,
    mut on_outcome: impl FnMut(&BranchOutcome),
) -> Result<ExploreReport> {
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
    let template = PreparedClusterTemplate::prepare(
        home,
        guest,
        spec,
        spec_dir,
        spec_source,
        &run_opts,
    )?;
    let root_until_ns = opts.warm_ms.saturating_mul(1_000_000);
    let base_cfg = template.materialize_config(
        opts.seed,
        0,
        0..u64::MAX,
        false,
        false,
        false,
    );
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
                clog_prob_ppm: 0,
                pause_prob_ppm: 0,
            })
        })
    } else {
        None
    };

    let branch_template = BranchConfig {
        seed: opts.seed,
        schedule: 1,
        fault_window: root_until_ns..u64::MAX,
        jitter_ns: opts.jitter_ns,
        nemesis: branch_nemesis,
        buggify_enabled: opts.buggify_enabled,
        link_overrides: opts.link_overrides.clone(),
        disk_faults: opts.disk_faults,
    };

    let workers = opts.jobs.max(1).min(opts.branches.max(1));
    let mut pool = ExplorePool::spawn(&base_cfg, root_until_ns, workers)?;
    let boot_ms = pool.avg_boot_ms();

    let started = Instant::now();
    let (mode, outcomes, unique_states, tree_depth, frontier_checkpoints) =
        if opts.depth_ms.is_empty() {
            let branches: Vec<BranchConfig> = (0..opts.branches as u64)
                .map(|i| {
                    let mut b = branch_template.clone();
                    b.seed = opts.seed.wrapping_add(i + 1);
                    b.schedule = i + 1;
                    b
                })
                .collect();
            let stop_on = if opts.run_all { None } else { Some(false) };
            let out = pool.run_branches(&branches, opts.wall_timeout, stop_on, &mut on_outcome)?;
            let count = out.len();
            ("warm".to_string(), out, count, 0usize, 0usize)
        } else {
            let depth_ns: Vec<u64> = opts
                .depth_ms
                .iter()
                .map(|&ms| ms.saturating_mul(1_000_000))
                .filter(|&ns| ns > root_until_ns)
                .collect();
            let mv_cfg = MultiverseConfig {
                depth_ns,
                branch_factor: opts.branch_factor.max(1),
                frontier_width: opts.frontier.max(1),
                max_branches: opts.branches.max(1),
                base_seed: opts.seed,
                template: branch_template,
            };
            let mv = pool.run_multiverse(
                &mv_cfg,
                opts.wall_timeout,
                !opts.run_all,
                &mut on_outcome,
            )?;
            (
                "multiverse".to_string(),
                mv.outcomes,
                mv.unique_states,
                mv.tree_depth,
                mv.frontier_checkpoints,
            )
        };
    let elapsed = started.elapsed();

    let total_branches = outcomes.len();
    let passed = outcomes.iter().filter(|o| o.passed).count();
    let failed = total_branches - passed;
    let avg_rewind_ms = if total_branches > 0 {
        outcomes.iter().map(|o| o.rewind_us).sum::<u64>() as f64
            / total_branches as f64
            / 1000.0
    } else {
        0.0
    };
    let branches_per_sec = if elapsed.as_secs_f64() > 0.0 {
        total_branches as f64 / elapsed.as_secs_f64()
    } else {
        0.0
    };
    let first_failure = outcomes.iter().find(|o| !o.passed).cloned();

    let recorded_run_id = if opts.record_failure
        && let Some(ref fail) = first_failure
    {
        let mut rec_opts = run_opts.clone();
        rec_opts.seed = fail.seed;
        rec_opts.schedule = fail.schedule;
        rec_opts.nemesis_enabled = opts.nemesis_enabled;
        rec_opts.buggify_enabled = opts.buggify_enabled;
        rec_opts.fault_window_from_ns = root_until_ns;
        rec_opts.keyframes = Keyframes::Take;
        let prep = crate::cluster::prepare_cluster(
            home,
            guest,
            spec,
            spec_dir,
            spec_source,
            &rec_opts,
        )?;
        let run = ClusterRun::record(home, &prep, Keyframes::Take, false, opts.wall_timeout)?;
        Some(run.manifest.id.as_str().to_string())
    } else {
        None
    };

    Ok(ExploreReport {
        name: spec.name.clone(),
        mode,
        workers,
        warm_ms: opts.warm_ms,
        boot_ms,
        elapsed_ms: elapsed.as_millis() as u64,
        branches_per_sec,
        total_branches,
        passed,
        failed,
        unique_states,
        tree_depth,
        frontier_checkpoints,
        avg_rewind_ms,
        first_failure,
        recorded_run_id,
        outcomes,
    })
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
            "unexpected error: {err}"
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
        .unwrap();
        let mut slice = buf.as_slice();
        match read_frame::<_, ExploreResp>(&mut slice).unwrap() {
            Some(ExploreResp::Ready {
                root_ns: 50_000_000,
                root_step: 42,
                boot_ms: 120,
            }) => {}
            _ => panic!("unexpected explore frame"),
        }
    }
}
