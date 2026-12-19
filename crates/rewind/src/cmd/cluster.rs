//! The `rewind cluster` subcommands: interactive gRPC control server (`serve`),
//! parallel script/nemesis exploration & bisection (`check`), standalone
//! replay, forking, listing, showing, and network inspection.

use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rewind_core::cluster::{
    ClusterPruneFilter, ClusterRun, ClusterRunOptions, ClusterVerdictFilter, VideoExportOptions,
    format_net_event, node_index_map, parse_prune_duration, parse_spec_file, prepare_cluster,
    prune_clusters,
};
use rewind_core::cluster_grpc::{GrpcBind, ServeDefaults, serve_grpc};
use rewind_core::explore::{ExploreSpecOptions, explore_cluster_spec};
use rewind_core::{Guest, Home, Keyframes};
use rewind_trace::cluster::ClusterVerdict;
use rewind_vmm::disk::DiskFaultConfig;
use rewind_vmm::net::NetEvent;
use rewind_vmm::{ClockSource, CpuModel};

use crate::cmd::view::MachineArg;
use crate::color;
use crate::exit;

/// Top-level `rewind cluster` command.
#[derive(clap::Args)]
pub(crate) struct ClusterArgs {
    #[command(subcommand)]
    pub(crate) action: ClusterAction,
}

#[derive(clap::Subcommand)]
pub(crate) enum ClusterAction {
    /// Start the interactive gRPC cluster controller (Unix socket or TCP).
    Serve(ClusterServeArgs),
    /// Explore schedules, seeds, and nemesis faults by running a test script in parallel.
    Check(ClusterCheckArgs),
    /// Explore a cluster spec from a warm root over worker processes, guided by the nodes' coverage (or a flat seed sweep).
    Explore(Box<ClusterExploreArgs>),
    /// Boot and run a cluster from a JSON spec file.
    Run(ClusterRunArgs),
    /// Replay a recorded cluster run standalone and verify every node and network event matches.
    Replay(ClusterReplayArgs),
    /// Fork a recorded cluster run from a virtual timestamp under another schedule or seed.
    Fork(ClusterForkArgs),
    /// List recorded cluster runs.
    Ls(ClusterLsArgs),
    /// Show details, node outcomes, and network summary of a cluster run.
    Show(ClusterShowArgs),
    /// Show the deterministic network packet & fault timeline of a cluster run.
    Net(ClusterNetArgs),
    /// Show captured stdout/stderr logs for a node in a recorded cluster run.
    Logs(ClusterLogsArgs),
    /// Reconstruct a full Ethernet `.pcap` capture (for Wireshark/tshark) by replaying a cluster run.
    Pcap(ClusterPcapArgs),
    /// Render a deterministic desktop screencast (`.mp4`, `.webm`, `.gif`, `.png`, `.bmp`, or `.raw`) from a node's `/dev/fb0` by replaying a cluster run.
    Video(ClusterVideoArgs),
    /// Build a low-res, deduplicated WebP scrub frame strip for instant desktop scrubbing.
    Frames(ClusterFramesArgs),
    /// Open a read-only in-memory fork of a recorded cluster at a virtual timestamp and forward host TCP ports to guest services (CDP/Playwright, SSH, PostgreSQL, HTTP, etc.).
    Inspect(ClusterInspectArgs),
    /// Remove recorded cluster runs.
    Remove(ClusterRemoveArgs),
    /// Prune recorded cluster runs by age, count, name, verdict, or validation status.
    Prune(ClusterPruneArgs),
    /// Internal per-node HVF worker process (spawned automatically on macOS).
    #[command(name = "_worker", hide = true)]
    Worker,
    /// Internal warm-cluster stdio worker process used by `ExplorePool`.
    #[command(name = "_explore-worker", hide = true)]
    ExploreWorker,
}

#[derive(clap::Args)]
pub(crate) struct ClusterServeArgs {
    /// Listen on a Unix domain socket path (defaults to an ephemeral socket in `$TMPDIR`).
    #[arg(long, value_name = "PATH", conflicts_with = "listen")]
    pub(crate) socket: Option<PathBuf>,
    /// Listen on a TCP address (e.g. `127.0.0.1:50051` or `127.0.0.1:0`) instead of a Unix socket.
    #[arg(long, value_name = "ADDR:PORT", conflicts_with = "socket")]
    pub(crate) listen: Option<std::net::SocketAddr>,
    /// Exit automatically when stdin reaches EOF (for SDK-managed lifecycles).
    #[arg(long = "exit-on-stdin-eof", hide = true)]
    pub(crate) exit_on_stdin_eof: bool,
    /// CPU model shown to every node (`v3`, `v3-compat`, or `host`).
    #[arg(long, value_enum)]
    pub(crate) cpu: Option<CpuArg>,
    /// Virtual clock source (`exits` or `branches`).
    #[arg(long, value_enum)]
    pub(crate) clock: Option<ClockArg>,
}

#[derive(clap::Args)]
pub(crate) struct ClusterCommonArgs {
    /// Cluster RNG seed (each node derives its own deterministic seed from this).
    #[arg(long, default_value_t = 0)]
    pub(crate) seed: u64,
    /// Schedule & fault perturbation seed (0 = unperturbed).
    #[arg(long, default_value_t = 0)]
    pub(crate) schedule: u64,
    /// Boot wall clock in seconds since Unix epoch.
    #[arg(long)]
    pub(crate) epoch: Option<u64>,
    /// CPU model shown to every node (`v3`, `v3-compat`, or `host`).
    #[arg(long, value_enum)]
    pub(crate) cpu: Option<CpuArg>,
    /// Virtual clock source (`exits` or `branches`).
    #[arg(long, value_enum)]
    pub(crate) clock: Option<ClockArg>,
    /// Override per-node RAM in MiB.
    #[arg(long)]
    pub(crate) mem: Option<u64>,
    /// Override virtual core count reported to each node.
    #[arg(long)]
    pub(crate) cores: Option<u32>,
    /// Override maximum cluster virtual time in milliseconds.
    #[arg(long)]
    pub(crate) max_virtual_ms: Option<u64>,
    /// Enable schedule-driven nemesis (random partitions, heals, node crashes & restarts).
    #[arg(long)]
    pub(crate) nemesis: bool,
    /// Turn BUGGIFY on: guests' BUGGIFY sites fire, drawn from the seed.
    #[arg(long)]
    pub(crate) buggify: bool,
    /// Host wall-clock timeout in seconds.
    #[arg(long)]
    pub(crate) timeout: Option<u64>,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub(crate) enum CpuArg {
    V3,
    V3Compat,
    Host,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub(crate) enum ClockArg {
    Exits,
    Branches,
}

#[derive(clap::Args)]
pub(crate) struct ClusterRunArgs {
    /// Path to a JSON cluster spec file.
    pub(crate) spec: PathBuf,
    /// Skip taking cluster keyframes (faster, disables mid-run seeking).
    #[arg(long)]
    pub(crate) no_keyframes: bool,
    /// Suppress live node stdout/stderr echo.
    #[arg(long, short)]
    pub(crate) quiet: bool,
    /// Print the cluster manifest as JSON on stdout.
    #[arg(long)]
    pub(crate) json: bool,
    #[command(flatten)]
    pub(crate) common: ClusterCommonArgs,
}

#[derive(clap::Args)]
pub(crate) struct ClusterCheckArgs {
    /// Starting RNG seed.
    #[arg(long, default_value_t = 0)]
    pub(crate) seed: u64,
    /// Number of perturbed schedules to explore besides schedule 0.
    #[arg(long, default_value_t = 16)]
    pub(crate) schedules: u64,
    /// Number of cluster RNG seeds to try.
    #[arg(long, default_value_t = 1)]
    pub(crate) seeds: u64,
    /// Enable schedule-driven nemesis on perturbed runs (schedule > 0).
    #[arg(long)]
    pub(crate) nemesis: bool,
    /// Turn BUGGIFY on in perturbed runs (schedule > 0).
    #[arg(long)]
    pub(crate) buggify: bool,
    /// Parallel script executions across host cores.
    #[arg(long, short)]
    pub(crate) jobs: Option<usize>,
    /// Run every schedule instead of stopping at the first differing verdict.
    #[arg(long)]
    pub(crate) all: bool,
    /// Skip bisecting the deciding virtual-time fault window.
    #[arg(long)]
    pub(crate) no_narrow: bool,
    /// Virtual clock source forwarded to `REWIND_CLOCK` (`exits` or `branches`).
    #[arg(long, value_enum)]
    pub(crate) clock: Option<ClockArg>,
    /// Print results as JSON.
    #[arg(long)]
    pub(crate) json: bool,
    /// Command to run for each trial (e.g. `-- python3 examples/cluster/fragile_rpc.py`).
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    pub(crate) command: Vec<String>,
}

#[derive(clap::Args)]
pub(crate) struct ClusterExploreArgs {
    /// Path to a JSON cluster spec file.
    pub(crate) spec: PathBuf,
    /// `guided`: fork the runs that reached new coverage (probes, BUGGIFY
    /// sites, sanitizer edges); `flat`: a seed sweep of the root.
    #[arg(long, default_value = "guided")]
    pub(crate) mode: rewind_core::explore::ExploreMode,
    /// The most runs to make.
    #[arg(long, default_value_t = 32)]
    pub(crate) branches: usize,
    /// Stop starting runs after this many seconds of wall time.
    #[arg(long = "time-budget", value_name = "SECONDS")]
    pub(crate) time_budget: Option<u64>,
    /// How often a guided run's coverage is read, in virtual milliseconds,
    /// to learn when it took the sanitizer edges it took. When a probe
    /// first entered each hit-count bucket comes from the coverage region's
    /// event log, to within a slice, whatever this is. 0 reads it only at
    /// the end.
    #[arg(long = "sample-ms", default_value_t = 20)]
    pub(crate) sample_ms: u64,
    /// How sanitizer-coverage (`Point::Edge`) hit counts are bucketed
    /// (`presence` = 1-bit edge discovery; `afl` = full 8-bit AFL hit-count
    /// buckets). Explicit `probe!` sites always use full 8-bit AFL buckets.
    #[arg(long = "edge-buckets", default_value = "presence")]
    pub(crate) edge_buckets: rewind_core::explore::EdgeBuckets,
    /// Which node roles contribute sanitizer-coverage edges (`all`, `services`,
    /// or `none`). Explicit `probe!`, `probe_max!`, and `BUGGIFY` sites are
    /// always collected on every node.
    #[arg(long = "sancov", value_name = "SCOPE", conflicts_with = "sancov_node")]
    pub(crate) sancov: Option<String>,
    /// Restrict sanitizer-coverage edge scoring to the named node(s)
    /// (repeatable; conflicts with `--sancov`).
    #[arg(long = "sancov-node", value_name = "NODE")]
    pub(crate) sancov_node: Vec<String>,
    /// Virtual-time root checkpoint before branching (ms).
    #[arg(long = "warm-ms", default_value_t = 50, conflicts_with = "warm_until_signal")]
    pub(crate) warm_ms: u64,
    /// Boot the warm root until a guest emits `http://rewind/signal/<NAME>`
    /// instead of stopping at a fixed `--warm-ms` timestamp.
    #[arg(long = "warm-until-signal", value_name = "NAME")]
    pub(crate) warm_until_signal: Option<String>,
    /// Optional final quiet/recovery window (ms) at the end of `max_virtual_ms`
    /// where nemesis faults stop and partitions/clogs/pauses/crashes are healed.
    #[arg(long = "quiesce-ms", default_value_t = 0)]
    pub(crate) quiesce_ms: u64,
    /// Disable reading and writing the persistent warm-root snapshot cache
    /// under `$REWIND_HOME/cache/warm-roots` (still shares a single warm boot
    /// across parallel workers within this invocation).
    #[arg(long = "no-warm-cache")]
    pub(crate) no_warm_cache: bool,
    /// A guest program (host path) built with the C or Rust SDK, whose
    /// `rewind_sites` section names its probes, so the report lists the
    /// ones no run reached (repeatable).
    #[arg(long = "sites-from", value_name = "BINARY")]
    pub(crate) sites_from: Vec<PathBuf>,
    /// Base RNG seed for deterministic branch generation.
    #[arg(long, default_value_t = 0)]
    pub(crate) seed: u64,
    /// Number of parallel warm OS worker processes (defaults to `host_cpus / node_count`).
    #[arg(long, short)]
    pub(crate) jobs: Option<usize>,
    /// Enable schedule-driven nemesis across branches.
    #[arg(long)]
    pub(crate) nemesis: bool,
    /// Turn BUGGIFY on in every branch.
    #[arg(long)]
    pub(crate) buggify: bool,
    /// Override branch network jitter in milliseconds.
    #[arg(long = "jitter-ms")]
    pub(crate) jitter_ms: Option<u64>,
    /// Override branch network jitter in microseconds.
    #[arg(long = "jitter-us")]
    pub(crate) jitter_us: Option<u64>,
    /// Deterministic disk read latency in microseconds.
    #[arg(long = "disk-read-latency-us", default_value_t = 0)]
    pub(crate) disk_read_latency_us: u64,
    /// Deterministic disk write latency in microseconds.
    #[arg(long = "disk-write-latency-us", default_value_t = 0)]
    pub(crate) disk_write_latency_us: u64,
    /// Deterministic disk flush latency in microseconds.
    #[arg(long = "disk-flush-latency-us", default_value_t = 0)]
    pub(crate) disk_flush_latency_us: u64,
    /// Deterministic disk I/O jitter in microseconds.
    #[arg(long = "disk-jitter-us", default_value_t = 0)]
    pub(crate) disk_jitter_us: u64,
    /// Probability (ppm) that an unflushed dirty disk sector survives crash (out-of-order partial flush).
    #[arg(long = "disk-partial-flush-ppm", default_value_t = 0)]
    pub(crate) disk_partial_flush_ppm: u32,
    /// Probability (ppm) that a crash-flushed disk sector is torn mid-sector.
    #[arg(long = "disk-torn-write-ppm", default_value_t = 0)]
    pub(crate) disk_torn_write_ppm: u32,
    /// Probability (ppm) that a disk read/write/flush returns `EIO`.
    #[arg(long = "disk-io-error-ppm", default_value_t = 0)]
    pub(crate) disk_io_error_ppm: u32,
    /// Evaluate all branches instead of stopping at the first failure.
    #[arg(long)]
    pub(crate) all: bool,
    /// Stop dispatching new branches once this many distinct canonical failure
    /// signatures have been observed.
    #[arg(long = "max-failure-groups", value_name = "N")]
    pub(crate) max_failure_groups: Option<usize>,
    /// Disable the systematic-failure circuit breaker (by default exploration
    /// aborts early if >= 80% of the first 10+ branches fail with the same
    /// signature).
    #[arg(long = "no-abort-systematic")]
    pub(crate) no_abort_systematic: bool,
    /// Re-record the first failing branch with full keyframes for replay/inspection.
    #[arg(long = "record-failure")]
    pub(crate) record_failure: bool,
    /// Delta-debug the first failing lineage on the warm worker pool and report
    /// the earliest probe, network, and console divergence against its passing sibling.
    #[arg(long)]
    pub(crate) minimize: bool,
    /// Write the minimized reproducer JSON artifact to this path (implies `--minimize`).
    #[arg(long = "minimize-out", value_name = "PATH")]
    pub(crate) minimize_out: Option<PathBuf>,
    /// Per-branch host wall-clock timeout in seconds.
    #[arg(long)]
    pub(crate) timeout: Option<u64>,
    /// Boot wall clock in seconds since Unix epoch.
    #[arg(long)]
    pub(crate) epoch: Option<u64>,
    /// CPU model shown to every node (`v3`, `v3-compat`, or `host`).
    #[arg(long, value_enum)]
    pub(crate) cpu: Option<CpuArg>,
    /// Virtual clock source (`exits` or `branches`).
    #[arg(long, value_enum)]
    pub(crate) clock: Option<ClockArg>,
    /// Override per-node RAM in MiB.
    #[arg(long)]
    pub(crate) mem: Option<u64>,
    /// Override virtual core count reported to each node.
    #[arg(long)]
    pub(crate) cores: Option<u32>,
    /// Override maximum cluster virtual time in milliseconds.
    #[arg(long = "max-virtual-ms")]
    pub(crate) max_virtual_ms: Option<u64>,
    /// Print the exploration report as JSON on stdout.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(clap::Args)]
pub(crate) struct ClusterReplayArgs {
    /// Cluster run id, prefix, name, or `@N`.
    pub(crate) cluster: String,
    /// Where to compare machine & switch state (`every`, `last`, or `none`).
    #[arg(long, value_enum, default_value_t = MachineArg::Every)]
    pub(crate) machine: MachineArg,
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(clap::Args)]
pub(crate) struct ClusterForkArgs {
    /// Parent cluster run id, prefix, name, or `@N`.
    pub(crate) cluster: String,
    /// Cluster virtual timestamp (ms) from which the new schedule takes effect.
    #[arg(long = "at-ms", value_name = "MS")]
    pub(crate) at_ms: u64,
    /// New schedule seed from `at-ms` onward.
    #[arg(long, default_value_t = 1)]
    pub(crate) schedule: u64,
    /// Optional new cluster RNG seed.
    #[arg(long)]
    pub(crate) seed: Option<u64>,
    #[arg(long)]
    pub(crate) no_keyframes: bool,
    #[arg(long, short)]
    pub(crate) quiet: bool,
}

#[derive(clap::Args)]
pub(crate) struct ClusterLsArgs {
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(clap::Args)]
pub(crate) struct ClusterShowArgs {
    /// Cluster run id, prefix, name, or `@N`.
    pub(crate) cluster: String,
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(clap::Args)]
pub(crate) struct ClusterNetArgs {
    /// Cluster run id, prefix, name, or `@N`.
    pub(crate) cluster: String,
    /// Filter events involving this node name.
    #[arg(long)]
    pub(crate) node: Option<String>,
    /// Show only fault events (partitions, heals, link updates, crashes, restarts, drops).
    #[arg(long)]
    pub(crate) faults: bool,
    /// Show only dropped packets.
    #[arg(long)]
    pub(crate) drops: bool,
    /// Start of virtual-time window in ms.
    #[arg(long = "from-ms")]
    pub(crate) from_ms: Option<u64>,
    /// End of virtual-time window in ms.
    #[arg(long = "to-ms")]
    pub(crate) to_ms: Option<u64>,
    /// Output raw JSONL events.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(clap::Args)]
pub(crate) struct ClusterPcapArgs {
    /// Cluster run id, prefix, name, or `@N`.
    pub(crate) cluster: String,
    /// Output `.pcap` file path (or `-` to write raw pcap bytes to stdout).
    #[arg(short, long, value_name = "PATH")]
    pub(crate) output: PathBuf,
    /// Only include frames sent by, addressed to, or broadcast to this node.
    #[arg(long)]
    pub(crate) node: Option<String>,
    /// Start of virtual-time window in ms (fast-forwards via nearest keyframe).
    #[arg(long = "from-ms")]
    pub(crate) from_ms: Option<u64>,
    /// End of virtual-time window in ms.
    #[arg(long = "to-ms")]
    pub(crate) to_ms: Option<u64>,
}

#[derive(clap::Args)]
pub(crate) struct ClusterVideoArgs {
    /// Cluster run id, prefix, name, or `@N`.
    pub(crate) cluster: String,
    /// Node whose `/dev/fb0` framebuffer to record.
    #[arg(long, value_name = "NAME")]
    pub(crate) node: String,
    /// Output video or image path (`.mp4`, `.webm`, `.gif`, `.png`, or `.raw`).
    #[arg(short, long, value_name = "PATH")]
    pub(crate) output: PathBuf,
    /// Virtual frames per second to sample (default 30).
    #[arg(long, default_value_t = 30)]
    pub(crate) fps: u32,
    /// Start of virtual-time window in ms (fast-forwards via nearest keyframe).
    #[arg(long = "from-ms")]
    pub(crate) from_ms: Option<u64>,
    /// End of virtual-time window in ms.
    #[arg(long = "to-ms")]
    pub(crate) to_ms: Option<u64>,
    /// Burn the virtual timestamp (`VT mm:ss.mmm`) into the top-right corner.
    #[arg(long)]
    pub(crate) timestamp: bool,
    /// Render recorded paravirtual cursor, click ripples, and keypresses onto the video.
    #[arg(long = "show-input", alias = "input-overlay")]
    pub(crate) show_input: bool,
}

#[derive(clap::Args)]
pub(crate) struct ClusterLogsArgs {
    /// Cluster run id, prefix, name, or `@N`.
    pub(crate) cluster: String,
    /// Node name inside the cluster run (omit to print all nodes with prefixes).
    #[arg(long, value_name = "NAME")]
    pub(crate) node: Option<String>,
    /// Show only the last N lines per node.
    #[arg(long, value_name = "N")]
    pub(crate) tail: Option<usize>,
    /// Skip the first N lines per node (0-based line offset).
    #[arg(long, default_value_t = 0, value_name = "N")]
    pub(crate) since: usize,
    /// Stop reading output at this node step.
    #[arg(long, value_name = "STEP")]
    pub(crate) step: Option<u64>,
    /// Print JSON output on stdout.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(clap::Args)]
pub(crate) struct ClusterFramesArgs {
    /// Cluster run id, prefix, name, or `@N`.
    pub(crate) cluster: String,
    /// Node whose `/dev/fb0` framebuffer to sample.
    #[arg(long, value_name = "NAME")]
    pub(crate) node: String,
    /// Virtual frames per second to sample (default 10).
    #[arg(long, default_value_t = rewind_core::frame_strip::DEFAULT_STRIP_FPS)]
    pub(crate) fps: u32,
    /// Maximum width in pixels for the low-res WebP strip (default 480).
    #[arg(long = "max-width", default_value_t = rewind_core::frame_strip::DEFAULT_STRIP_MAX_WIDTH)]
    pub(crate) max_width: u32,
    /// Omit paravirtual mouse cursor, click ripples, and keypress HUD overlay.
    #[arg(long = "no-input")]
    pub(crate) no_input: bool,
    /// Print frame strip stats as JSON on stdout.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(clap::Args)]
pub(crate) struct ClusterInspectArgs {
    /// Recorded cluster run id, prefix, name, or `@N`.
    pub(crate) cluster: String,
    /// Virtual timestamp (ms) at which to open the read-only in-memory fork.
    #[arg(long = "at-ms", default_value_t = 0, value_name = "MS")]
    pub(crate) at_ms: u64,
    /// Host TCP port forward(s): `node:guest_port[=host_port]` or `host_port:node:guest_port` (repeatable).
    #[arg(long = "forward", short = 'L', value_name = "SPEC", required = true)]
    pub(crate) forwards: Vec<String>,
    /// Host IP address to bind listeners on (default `127.0.0.1`).
    #[arg(long, default_value = "127.0.0.1", value_name = "IP")]
    pub(crate) bind: std::net::IpAddr,
    /// Print bound endpoints as one JSON line on stdout once ready.
    #[arg(long)]
    pub(crate) json: bool,
    /// Exit automatically when stdin reaches EOF (for parent-managed lifecycles).
    #[arg(long = "exit-on-stdin-eof", hide = true)]
    pub(crate) exit_on_stdin_eof: bool,
}

#[derive(clap::Args)]
pub(crate) struct ClusterRemoveArgs {
    /// Cluster run ids, prefixes, names, or `@N`.
    #[arg(required = true)]
    pub(crate) clusters: Vec<String>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub(crate) enum VerdictArg {
    Passed,
    Failed,
    Unfinished,
}

impl From<VerdictArg> for ClusterVerdictFilter {
    fn from(v: VerdictArg) -> Self {
        match v {
            VerdictArg::Passed => Self::Passed,
            VerdictArg::Failed => Self::Failed,
            VerdictArg::Unfinished => Self::Unfinished,
        }
    }
}

#[derive(clap::Args)]
pub(crate) struct ClusterPruneArgs {
    /// Remove clusters older than this duration (e.g. `30m`, `24h`, `7d`, `2w`).
    #[arg(long = "older-than", value_name = "DURATION")]
    pub(crate) older_than: Option<String>,
    /// Keep the N newest matching valid clusters and remove older ones.
    #[arg(long, value_name = "N")]
    pub(crate) keep: Option<usize>,
    /// Match only clusters with this exact name.
    #[arg(long, value_name = "NAME")]
    pub(crate) name: Option<String>,
    /// Match only clusters with this verdict.
    #[arg(long, value_enum)]
    pub(crate) verdict: Option<VerdictArg>,
    /// Remove clusters that fail manifest or keyframe validation (excluding
    /// clusters written by a newer build of rewind).
    #[arg(long)]
    pub(crate) invalid: bool,
    /// Show what would be removed without deleting anything.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Print the prune report as JSON on stdout.
    #[arg(long)]
    pub(crate) json: bool,
}

impl ClusterArgs {
    pub(crate) fn holds_home(&self) -> bool {
        matches!(
            self.action,
            ClusterAction::Serve(_)
                | ClusterAction::Run(_)
                | ClusterAction::Check(_)
                | ClusterAction::Explore(_)
                | ClusterAction::Replay(_)
                | ClusterAction::Fork(_)
                | ClusterAction::Pcap(_)
                | ClusterAction::Video(_)
                | ClusterAction::Frames(_)
                | ClusterAction::Inspect(_)
        )
    }
}

pub(crate) fn dispatch(home: &Home, args: ClusterArgs) -> Result<ExitCode> {
    match args.action {
        ClusterAction::Serve(a) => cmd_serve(home, a),
        ClusterAction::Check(a) => cmd_check(home, a),
        ClusterAction::Explore(a) => cmd_explore(home, *a),
        ClusterAction::Run(a) => cmd_run(home, a),
        ClusterAction::Replay(a) => cmd_replay(home, a),
        ClusterAction::Fork(a) => cmd_fork(home, a),
        ClusterAction::Ls(a) => cmd_ls(home, a),
        ClusterAction::Show(a) => cmd_show(home, a),
        ClusterAction::Net(a) => cmd_net(home, a),
        ClusterAction::Logs(a) => cmd_logs(home, a),
        ClusterAction::Pcap(a) => cmd_pcap(home, a),
        ClusterAction::Video(a) => cmd_video(home, a),
        ClusterAction::Frames(a) => cmd_frames(home, a),
        ClusterAction::Inspect(a) => cmd_inspect(home, a),
        ClusterAction::Remove(a) => cmd_remove(home, a),
        ClusterAction::Prune(a) => cmd_prune(home, a),
        ClusterAction::Worker => {
            rewind_vmm::cluster::run_process_worker_stdio()?;
            Ok(ExitCode::SUCCESS)
        }
        ClusterAction::ExploreWorker => {
            rewind_core::explore::run_explore_worker_stdio()?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn resolve_cpu(arg: Option<CpuArg>) -> Result<CpuModel> {
    match arg {
        Some(CpuArg::V3) => Ok(CpuModel::V3),
        Some(CpuArg::V3Compat) => Ok(CpuModel::V3Compat),
        Some(CpuArg::Host) => Ok(CpuModel::Host),
        None => {
            let kvm = rewind_vmm::kvm::open()?;
            rewind_vmm::cpu::default_model(&kvm)
        }
    }
}

fn resolve_clock(home: &Home, guest: &Guest, arg: Option<ClockArg>) -> Result<ClockSource> {
    use rewind_core::pmu::{self, Vendor};
    let effective = arg.or_else(|| {
        std::env::var("REWIND_CLOCK").ok().and_then(|v| match v.as_str() {
            "exits" => Some(ClockArg::Exits),
            "branches" => Some(ClockArg::Branches),
            _ => None,
        })
    });
    let vendor = Vendor::detect()?;
    let branches = || {
        vendor
            .event()
            .map(ClockSource::Branches)
            .context("this CPU has no branch counter rewind knows")
    };
    match effective {
        Some(ClockArg::Exits) => Ok(ClockSource::Exits),
        Some(ClockArg::Branches) => {
            let clock = branches()?;
            if !pmu::counter_usable_this_boot(home, guest, &vendor)? {
                bail!(pmu::branch_clock_refusal(&vendor));
            }
            Ok(clock)
        }
        None => {
            if vendor.event().is_some() && pmu::counter_usable_this_boot(home, guest, &vendor)? {
                return branches();
            }
            Ok(ClockSource::Exits)
        }
    }
}

fn cmd_serve(home: &Home, args: ClusterServeArgs) -> Result<ExitCode> {
    rewind_vmm::kvm::open()?;
    let guest = Guest::from_env()?;
    let defaults = ServeDefaults {
        home: home.clone(),
        guest: guest.clone(),
        cpu: resolve_cpu(args.cpu)?,
        clock: resolve_clock(home, &guest, args.clock)?,
        workdir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let bind = if let Some(addr) = args.listen {
        GrpcBind::Tcp(addr)
    } else if let Some(sock) = args.socket {
        GrpcBind::Unix(sock)
    } else {
        GrpcBind::UnixEphemeralIn(std::env::temp_dir())
    };
    serve_grpc(bind, defaults, args.exit_on_stdin_eof)?;
    Ok(ExitCode::SUCCESS)
}

#[derive(Clone, Debug)]
struct ScriptTrial {
    seed: u64,
    schedule: u64,
    passed: bool,
    run: Option<ClusterRun>,
    cluster_ns: u64,
    tx_frames: u64,
    dropped_frames: u64,
    differs: bool,
}

#[derive(serde::Deserialize)]
struct TrialResultFile {
    id: String,
    passed: bool,
    cluster_ns: u64,
    #[serde(default = "default_recorded")]
    recorded: bool,
    #[serde(default)]
    tx_frames: u64,
    #[serde(default)]
    dropped_frames: u64,
}

fn default_recorded() -> bool {
    true
}

static TRIAL_SEQ: AtomicU64 = AtomicU64::new(1);

#[allow(clippy::too_many_arguments, reason = "script trial invocation parameters")]
fn run_script_trial(
    home: &Home,
    rewind_bin: &PathBuf,
    command: &[String],
    clock: Option<ClockArg>,
    seed: u64,
    schedule: u64,
    nemesis: bool,
    buggify: bool,
    from_ms: Option<u64>,
    until_ms: Option<u64>,
    keyframes: bool,
    force_sequential: bool,
    skip_record_if_passed: Option<&str>,
) -> Result<ScriptTrial> {
    let seq = TRIAL_SEQ.fetch_add(1, Ordering::Relaxed);
    let result_path = std::env::temp_dir().join(format!(
        "rewind-cluster-trial-{}-{seq}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&result_path);

    let (prog, rest) = command
        .split_first()
        .context("cluster check requires a command after `--`")?;
    let mut cmd = Command::new(prog);
    cmd.args(rest)
        .env("REWIND_BIN", rewind_bin)
        .env("REWIND_HOME", home.root())
        .env("REWIND_SEED", seed.to_string())
        .env("REWIND_SCHEDULE", schedule.to_string())
        .env("REWIND_NEMESIS", if nemesis { "1" } else { "0" })
        .env("REWIND_BUGGIFY", if buggify { "1" } else { "0" })
        .env("REWIND_KEYFRAMES", if keyframes { "1" } else { "0" })
        .env("REWIND_RESULT_FILE", &result_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if force_sequential && std::env::var_os("REWIND_CLUSTER_PARALLEL").is_none() {
        cmd.env("REWIND_CLUSTER_PARALLEL", "0");
    }
    if let Some(mode) = skip_record_if_passed {
        cmd.env("REWIND_SKIP_RECORD_IF_PASSED", mode);
    } else {
        cmd.env_remove("REWIND_SKIP_RECORD_IF_PASSED");
    }
    if let Some(c) = clock {
        cmd.env(
            "REWIND_CLOCK",
            match c {
                ClockArg::Exits => "exits",
                ClockArg::Branches => "branches",
            },
        );
    }
    if let Some(f) = from_ms {
        cmd.env("REWIND_FAULT_FROM_MS", f.to_string());
    } else {
        cmd.env_remove("REWIND_FAULT_FROM_MS");
    }
    if let Some(u) = until_ms {
        cmd.env("REWIND_FAULT_UNTIL_MS", u.to_string());
    } else {
        cmd.env_remove("REWIND_FAULT_UNTIL_MS");
    }

    let output = cmd
        .output()
        .with_context(|| format!("spawning cluster test script `{prog}`"))?;

    let parsed: Option<TrialResultFile> = std::fs::read(&result_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let _ = std::fs::remove_file(&result_path);

    let run = match &parsed {
        Some(r) if r.recorded => ClusterRun::find(home, &r.id).ok(),
        _ => None,
    };
    let passed = match &parsed {
        Some(r) => output.status.success() && r.passed,
        None => {
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if run.is_none() && stderr.contains("No such file") {
                    bail!("cluster test script failed to run: {}", stderr.trim());
                }
            }
            output.status.success()
        }
    };
    let cluster_ns = parsed.as_ref().map_or(0, |r| r.cluster_ns);
    let (tx_frames, dropped_frames) = match &parsed {
        Some(r) => (r.tx_frames, r.dropped_frames),
        None => run
            .as_ref()
            .and_then(|r| r.manifest.outcome.as_ref())
            .map_or((0, 0), |o| (o.tx_frames, o.dropped_frames)),
    };
    Ok(ScriptTrial {
        seed,
        schedule,
        passed,
        run,
        cluster_ns,
        tx_frames,
        dropped_frames,
        differs: false,
    })
}

fn cmd_check(home: &Home, args: ClusterCheckArgs) -> Result<ExitCode> {
    rewind_vmm::kvm::open()?;
    let rewind_bin = std::env::current_exe().context("locating current rewind executable")?;
    let jobs = args.jobs.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
    });

    // 1. Run unperturbed baseline (schedule 0, nemesis off, keyframes on).
    let baseline = run_script_trial(
        home,
        &rewind_bin,
        &args.command,
        args.clock,
        args.seed,
        0,
        false,
        false,
        None,
        None,
        true,
        false,
        None,
    )?;
    let base_passed = baseline.passed;

    let mut work: Vec<(u64, u64)> = Vec::new();
    for s_off in 0..args.seeds {
        let seed = args.seed + s_off;
        if s_off > 0 {
            work.push((seed, 0));
        }
        for sched in 1..=args.schedules {
            work.push((seed, sched));
        }
    }

    let workers = jobs.max(1).min(work.len().max(1));
    let force_sequential = workers > 1;
    let skip_mode = if base_passed { "1" } else { "0" };
    let pin_cpus = if workers > 1 && rewind_vmm::affinity::pin_enabled() {
        rewind_vmm::affinity::allowed_cpus()
    } else {
        Vec::new()
    };

    let mut entries: Vec<ScriptTrial> = Vec::with_capacity(work.len());
    let mut first_diff: Option<ScriptTrial> = None;

    let bin_ref = &rewind_bin;
    let cmd_ref: &[String] = &args.command;
    let clock = args.clock;
    let nemesis = args.nemesis;
    let buggify = args.buggify;
    let run_all = args.all;

    if !work.is_empty() {
        let next_idx = AtomicUsize::new(0);
        let stop_flag = AtomicBool::new(false);
        let (tx, rx) = mpsc::channel::<Result<ScriptTrial>>();
        let work_ref = &work;
        let next_ref = &next_idx;
        let stop_ref = &stop_flag;
        let cpus_ref = &pin_cpus;
        let mut first_err: Option<anyhow::Error> = None;

        std::thread::scope(|s| {
            for worker_id in 0..workers {
                let tx = tx.clone();
                s.spawn(move || {
                    if !cpus_ref.is_empty() {
                        rewind_vmm::affinity::pin_current_thread(
                            cpus_ref[worker_id % cpus_ref.len()],
                        );
                    }
                    loop {
                        if !run_all && stop_ref.load(Ordering::Acquire) {
                            break;
                        }
                        let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                        if idx >= work_ref.len() {
                            break;
                        }
                        let (seed, sched) = work_ref[idx];
                        let res = run_script_trial(
                            home,
                            bin_ref,
                            cmd_ref,
                            clock,
                            seed,
                            sched,
                            nemesis && sched != 0,
                            buggify && sched != 0,
                            None,
                            None,
                            false,
                            force_sequential,
                            Some(skip_mode),
                        )
                        .map(|mut t| {
                            t.differs = t.passed != base_passed;
                            if t.differs && !run_all {
                                stop_ref.store(true, Ordering::Release);
                            }
                            t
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
                    Ok(entry) => {
                        if !args.json && (entry.differs || args.all) {
                            print_trial_line(&entry);
                        }
                        if entry.differs {
                            if !args.all {
                                stop_flag.store(true, Ordering::Release);
                            }
                            if first_diff.is_none() {
                                first_diff = Some(entry.clone());
                            }
                        }
                        entries.push(entry);
                    }
                    Err(e) => {
                        first_err.get_or_insert(e);
                        stop_flag.store(true, Ordering::Release);
                    }
                }
            }
        });

        if let Some(err) = first_err {
            return Err(err);
        }
    }

    // 2. Bisect the virtual-time fault window of the first differing schedule.
    let mut narrowed_info: Option<(u64, u64, u64, u64, Option<ClusterRun>)> = None;
    if !args.no_narrow
        && let Some(diff) = &first_diff
        && diff.schedule != 0
    {
        let end_ms = (diff.cluster_ns / 1_000_000).max(1);
        let seed = diff.seed;
        let sched = diff.schedule;
        let narrowed = rewind_core::check::narrow(
            (0, end_ms + 1),
            jobs.max(1),
            diff.clone(),
            |windows| {
                let probe_seq = windows.len() > 1;
                let cpus_ref = &pin_cpus;
                let res: Vec<Result<ScriptTrial>> = std::thread::scope(|s| {
                    let handles: Vec<_> = windows
                        .iter()
                        .enumerate()
                        .map(|(i, &(from_ms, until_ms))| {
                            s.spawn(move || {
                                if !cpus_ref.is_empty() {
                                    rewind_vmm::affinity::pin_current_thread(
                                        cpus_ref[i % cpus_ref.len()],
                                    );
                                }
                                run_script_trial(
                                    home,
                                    bin_ref,
                                    cmd_ref,
                                    clock,
                                    seed,
                                    sched,
                                    nemesis,
                                    buggify,
                                    Some(from_ms),
                                    Some(until_ms),
                                    false,
                                    probe_seq,
                                    Some("all"),
                                )
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("cluster narrow worker panicked"))
                        .collect()
                });
                res.into_iter().collect()
            },
            |t| Ok(t.passed != base_passed),
        )?;

        // Re-record the narrowed failing run with full keyframes so it can be inspected!
        let final_trial = run_script_trial(
            home,
            bin_ref,
            cmd_ref,
            clock,
            seed,
            sched,
            nemesis,
            buggify,
            Some(narrowed.from),
            Some(narrowed.until),
            true,
            false,
            None,
        )?;
        narrowed_info = Some((seed, sched, narrowed.from, narrowed.until, final_trial.run));
    }

    if args.json {
        let out = serde_json::json!({
            "baseline": {
                "passed": baseline.passed,
                "id": baseline.run.as_ref().map(|r| r.manifest.id.as_str()),
            },
            "checked": entries.len(),
            "differing": entries.iter().filter(|e| e.differs).count(),
            "narrowed": narrowed_info.as_ref().map(|(seed, sched, from_ms, until_ms, run)| {
                serde_json::json!({
                    "seed": seed,
                    "schedule": sched,
                    "from_ms": from_ms,
                    "until_ms": until_ms,
                    "failing_id": run.as_ref().map(|r| r.manifest.id.as_str()),
                })
            }),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        let diff_count = entries.iter().filter(|e| e.differs).count();
        let base_id = baseline
            .run
            .as_ref()
            .map_or("(no cluster)", |r| r.manifest.id.as_str());
        println!(
            "\nbaseline (schedule 0): {}  cluster {base_id}",
            if baseline.passed { "passed" } else { "FAILED" }
        );
        println!("checked {} perturbed runs: {diff_count} ended differently", entries.len());
        if let Some((seed, sched, from_ms, until_ms, run)) = &narrowed_info {
            println!("narrowed schedule {sched} (seed {seed}) to fault window {from_ms}ms..{until_ms}ms:");
            if let Some(r) = run {
                println!("  failing: cluster {}", r.manifest.id);
                println!(
                    "  inspect: rewind cluster net {} --from-ms {} --to-ms {}",
                    r.manifest.id,
                    from_ms.saturating_sub(50),
                    until_ms + 50
                );
            }
        }
    }

    if first_diff.is_some() || !baseline.passed {
        return Ok(ExitCode::from(exit::DIFFERS));
    }
    Ok(ExitCode::SUCCESS)
}

fn print_trial_line(t: &ScriptTrial) {
    let status = if t.passed { "passed" } else { "FAILED" };
    let ms = t.cluster_ns as f64 / 1_000_000.0;
    let id = t.run.as_ref().map_or("-", |r| r.manifest.id.as_str());
    println!(
        "seed {:>2} schedule {:>3}: {:<10} {:>8.1}ms  {:>5} tx ({} drop)  cluster {id}",
        t.seed, t.schedule, status, ms, t.tx_frames, t.dropped_frames
    );
}

fn build_options(
    home: &Home,
    guest: &Guest,
    common: &ClusterCommonArgs,
    keyframes: Keyframes,
    echo: bool,
) -> Result<ClusterRunOptions> {
    Ok(ClusterRunOptions {
        seed: common.seed,
        schedule: common.schedule,
        fault_window_from_ns: 0,
        fault_window_until_ns: u64::MAX,
        epoch: common.epoch,
        cpu: resolve_cpu(common.cpu)?,
        clock: resolve_clock(home, guest, common.clock)?,
        mem_mib_override: common.mem,
        cores_override: common.cores,
        max_virtual_ms_override: common.max_virtual_ms,
        nemesis_enabled: common.nemesis,
        buggify_enabled: common.buggify,
        jitter_ns: None,
        link_overrides: Vec::new(),
        keyframes,
        echo,
        wall_timeout: common.timeout.map(Duration::from_secs),
        parent: None,
    })
}

fn cmd_explore(home: &Home, args: ClusterExploreArgs) -> Result<ExitCode> {
    rewind_vmm::kvm::open()?;
    let guest = Guest::from_env()?;
    let spec_file = parse_spec_file(&args.spec)?;
    let spec_dir = args
        .spec
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let spec_source = std::fs::read_to_string(&args.spec)
        .with_context(|| format!("reading {}", args.spec.display()))?;

    let host_cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    let default_jobs = rewind_core::explore::default_explore_jobs(spec_file.nodes.len());
    let jobs = args.jobs.unwrap_or(default_jobs).max(1);
    if !args.json
        && args.jobs.is_some()
        && jobs.saturating_mul(spec_file.nodes.len().max(1)) > host_cpus.saturating_mul(2)
    {
        eprintln!(
            "warning: -j {jobs} with {} nodes/cluster ({} active vCPUs on {} host CPUs) \
             oversubscribes the host and may cause wall-clock timeouts; consider -j {default_jobs}",
            spec_file.nodes.len(),
            jobs.saturating_mul(spec_file.nodes.len()),
            host_cpus,
        );
    }
    let jitter_ns = args
        .jitter_us
        .map(|u| u.saturating_mul(1_000))
        .or_else(|| args.jitter_ms.map(|m| m.saturating_mul(1_000_000)));

    let disk_cfg = DiskFaultConfig {
        seed: args.seed,
        read_latency_us: args.disk_read_latency_us,
        write_latency_us: args.disk_write_latency_us,
        flush_latency_us: args.disk_flush_latency_us,
        jitter_us: args.disk_jitter_us,
        partial_flush_on_crash_ppm: args.disk_partial_flush_ppm,
        torn_write_on_crash_ppm: args.disk_torn_write_ppm,
        io_error_ppm: args.disk_io_error_ppm,
    };
    let disk_faults = disk_cfg.is_active().then_some(disk_cfg);

    let sancov_nodes = (!args.sancov_node.is_empty()).then(|| args.sancov_node.clone());
    let sancov_filter = rewind_core::explore::SancovFilter::from_scope_and_nodes(
        args.sancov.as_deref(),
        sancov_nodes,
    )?;

    let opts = ExploreSpecOptions {
        mode: args.mode,
        warm_ms: args.warm_ms,
        warm_until_signal: args.warm_until_signal.clone(),
        quiesce_ms: args.quiesce_ms,
        warm_cache: !args.no_warm_cache,
        branches: args.branches.max(1),
        time_budget: args.time_budget.map(Duration::from_secs),
        sample_ms: args.sample_ms,
        edge_buckets: args.edge_buckets,
        sancov_filter,
        seed: args.seed,
        jobs,
        epoch: args.epoch,
        cpu: resolve_cpu(args.cpu)?,
        clock: resolve_clock(home, &guest, args.clock)?,
        mem_mib_override: args.mem,
        cores_override: args.cores,
        max_virtual_ms_override: args.max_virtual_ms,
        nemesis_enabled: args.nemesis,
        buggify_enabled: args.buggify,
        jitter_ns,
        link_overrides: Vec::new(),
        disk_faults,
        run_all: args.all,
        max_failure_groups: args.max_failure_groups,
        abort_on_systematic_failure: !args.no_abort_systematic,
        record_failure: args.record_failure,
        minimize: args.minimize,
        minimize_out: args.minimize_out.clone(),
        wall_timeout: args.timeout.map(Duration::from_secs),
        sites_from: args.sites_from.clone(),
    };

    let print_progress = !args.json;
    let report = explore_cluster_spec(
        home,
        &guest,
        &spec_file,
        &spec_dir,
        &spec_source,
        &opts,
        |o| {
            if print_progress && !o.passed {
                let reason = o
                    .failure_reasons
                    .first()
                    .map_or("failed", String::as_str);
                eprintln!(
                    "  FAIL seed={} schedule={} depth={} at {:.1}ms: {}",
                    o.seed,
                    o.schedule,
                    o.depth,
                    o.cluster_ns as f64 / 1_000_000.0,
                    reason
                );
            }
        },
    )?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let warm_str = match &report.warm_until_signal {
            Some(sig) => format!("warm signal {sig:?} ({}ms)", report.warm_ms),
            None => format!("warm {}ms", report.warm_ms),
        };
        let quiesce_str = if report.quiesce_ms > 0 {
            format!(", quiesce {}ms", report.quiesce_ms)
        } else {
            String::new()
        };
        println!(
            "cluster explore {} ({} mode, {} workers, {warm_str}{quiesce_str}, avg boot {:.0}ms):",
            report.name, report.mode, report.workers, report.boot_ms
        );
        if let Some(reason) = &report.aborted_reason {
            println!("  aborted: {reason}");
        }
        println!(
            "  {} branches in {}ms ({:.1} br/s, avg branch {:.1}ms, avg rewind {:.2}ms): {} passed, {} failed",
            report.total_branches,
            report.elapsed_ms,
            report.branches_per_sec,
            report.avg_branch_ms,
            report.avg_rewind_ms,
            report.passed,
            report.failed
        );
        println!(
            "  coverage: {} features at {} points (probes, edges, syscalls), {} corpus entries, {} probes reached, {} syscall targets",
            report.features,
            report.points,
            report.corpus_size,
            report.probes.len(),
            report.syscall_features
        );
        if report.syscalls_dropped > 0 {
            println!(
                "  warning: {} guest syscall coverage insertion(s) dropped because the syscall table reached capacity",
                report.syscalls_dropped
            );
        }
        if let Some(last) = report.growth.last() {
            let half = report
                .growth
                .iter()
                .find(|g| g.features * 2 >= last.features)
                .map_or(0, |g| g.at_ms);
            println!(
                "  growth: half the features by {half}ms, the last new one at {}ms (run {})",
                last.at_ms, last.branches
            );
        }
        if report.sancov.sancov_partial > 0 {
            println!(
                "  warning: {} instrumented module(s) had counters that were not page aligned; \
                 {} edge counters were not counted (link with -Wl,-T,sdk/c/rewind-cov.ld)",
                report.sancov.sancov_partial, report.sancov.sancov_lost
            );
        }
        if report.sancov.modules_full > 0 {
            println!(
                "  warning: {} instrumented module(s) found no room in the coverage region; \
                 their edges were not counted",
                report.sancov.modules_full
            );
        }
        if !report.probes.is_empty() {
            println!("  probes: {}", report.probes.join(", "));
        }
        if !report.max_probes.is_empty() {
            let pairs: Vec<String> = report
                .max_probes
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            println!("  max probes: {}", pairs.join(", "));
        }
        if report.cross_node_pairs > 0 || report.switch_features > 0 {
            println!(
                "  cluster signals: {} cross-node probe pairs, {} switch topology features",
                report.cross_node_pairs, report.switch_features
            );
        }
        if !report.unreached_probes.is_empty() {
            println!("  never reached: {}", report.unreached_probes.join(", "));
        }
        if let Some(ref fail) = report.first_failure {
            let reason = fail
                .failure_reasons
                .first()
                .map_or("failed", String::as_str);
            println!(
                "  first failure after {}ms: seed={} schedule={} depth={} ({:.1}ms): {}",
                fail.at_ms,
                fail.seed,
                fail.schedule,
                fail.depth,
                fail.cluster_ns as f64 / 1_000_000.0,
                reason
            );
            if !fail.lineage.is_empty() {
                let path: Vec<String> = fail
                    .lineage
                    .iter()
                    .map(|s| {
                        let base = format!(
                            "{:.1}ms:{}:{}",
                            s.from_ns as f64 / 1_000_000.0,
                            s.seed,
                            s.schedule
                        );
                        let fault_count = s.faults.len() + s.delayed_faults.len();
                        if fault_count == 0 {
                            base
                        } else {
                            format!("{base}[{fault_count}f]")
                        }
                    })
                    .collect();
                println!("  lineage: {}", path.join(" -> "));
            }
        }
        if let Some(ref min) = report.minimized_failure {
            let status_note = match (min.incomplete, min.error_trials > 0) {
                (true, true) => format!(", incomplete, {} error trial(s)", min.error_trials),
                (true, false) => ", incomplete (trial cap reached)".to_string(),
                (false, true) => format!(", {} error trial(s)", min.error_trials),
                (false, false) => String::new(),
            };
            let nem_note = if min.nemesis_materialized_faults > 0 {
                format!(", materialized {} nemesis fault(s)", min.nemesis_materialized_faults)
            } else {
                String::new()
            };
            println!(
                "  minimized: steps {} -> {}, mutations {} -> {} ({} trials, {}ms{nem_note}{status_note})",
                min.original_steps,
                min.minimized_steps,
                min.original_mutations,
                min.minimized_mutations,
                min.trials,
                min.elapsed_ms
            );
            if let Some(ref err) = min.error {
                println!("  minimization error (partial reduction preserved): {err}");
            }
            if let Some(ref path) = min.reproducer_path {
                println!("  reproducer: {path}");
            }
            if let Some(ref diff) = min.divergence {
                let earliest = match (&diff.earliest_kind, diff.earliest_ns) {
                    (Some(k), Some(ns)) => format!("{k} @ {:.1}ms", ns as f64 / 1e6),
                    (Some(k), None) => k.clone(),
                    _ => "none".into(),
                };
                let mut notes = Vec::new();
                if !diff.boundary_reached {
                    notes.push("fork boundary not reached".to_string());
                }
                if diff.trace_truncated {
                    notes.push(format!("truncated: {}", diff.truncated_streams.join(",")));
                }
                let suffix = if notes.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", notes.join("; "))
                };
                println!(
                    "  divergence from {:.1}ms (earliest: {earliest}){suffix}:",
                    diff.fork_at_ns as f64 / 1e6
                );
                if let Some(ref p) = diff.first_probe {
                    println!(
                        "    probe @ {:.1}ms ({}): pass={} | fail={}",
                        p.at_ns as f64 / 1e6,
                        p.node,
                        p.passing.as_deref().unwrap_or("<none>"),
                        p.failing.as_deref().unwrap_or("<none>")
                    );
                }
                if let Some(ref n) = diff.first_net_event {
                    println!(
                        "    network @ {:.1}ms: pass={} | fail={}",
                        n.at_ns as f64 / 1e6,
                        n.passing.as_deref().unwrap_or("<none>"),
                        n.failing.as_deref().unwrap_or("<none>")
                    );
                }
                if let Some(ref l) = diff.first_log {
                    println!(
                        "    log @ {:.1}ms ({} #{}): pass={} | fail={}",
                        l.at_ns as f64 / 1e6,
                        l.node,
                        l.line_index,
                        l.passing.as_deref().unwrap_or("<none>"),
                        l.failing.as_deref().unwrap_or("<none>")
                    );
                }
            }
        }
        if report.failure_groups.len() > 1 {
            println!("  distinct failure signatures ({}):", report.failure_groups.len());
            for g in &report.failure_groups {
                let rec = g
                    .recorded_run_id
                    .as_deref()
                    .map(|id| format!(" [recorded {id}]"))
                    .unwrap_or_default();
                println!("    {}x {}{rec}", g.count, g.signature);
            }
        }
        if let Some(ref err) = report.first_error {
            let path: Vec<String> = err
                .lineage
                .iter()
                .map(|s| format!("{:.1}ms:{}:{}", s.from_ns as f64 / 1_000_000.0, s.seed, s.schedule))
                .collect();
            println!(
                "  {} run(s) Rewind failed to make; the first: {} (lineage {})",
                report.errors,
                err.error.as_deref().unwrap_or(""),
                path.join(" -> ")
            );
        }
        if let Some(ref id) = report.recorded_run_id {
            println!("  recorded failing run: cluster {id}");
        }
    }

    Ok(explore_exit_code(report.failed, report.errors))
}

fn explore_exit_code(failed: usize, errors: usize) -> ExitCode {
    if failed > 0 {
        ExitCode::from(exit::DIFFERS)
    } else if errors > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn cmd_run(home: &Home, args: ClusterRunArgs) -> Result<ExitCode> {
    rewind_vmm::kvm::open()?;
    let guest = Guest::from_env()?;
    let spec_file = parse_spec_file(&args.spec)?;
    let spec_dir = args
        .spec
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let spec_source = std::fs::read_to_string(&args.spec)?;
    let keyframes = if args.no_keyframes {
        Keyframes::Skip
    } else {
        Keyframes::Take
    };
    let echo = !args.quiet && !args.json;
    let opts = build_options(home, &guest, &args.common, keyframes, echo)?;
    let prepared = prepare_cluster(home, &guest, &spec_file, &spec_dir, &spec_source, &opts)?;
    let run = ClusterRun::record(home, &prepared, keyframes, echo, opts.wall_timeout)?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&run.manifest)?);
    } else {
        print_cluster_summary(&run);
    }
    if run.manifest.verdict.failed() {
        return Ok(ExitCode::from(exit::DIFFERS));
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_replay(home: &Home, args: ClusterReplayArgs) -> Result<ExitCode> {
    rewind_vmm::kvm::open()?;
    let run = ClusterRun::find(home, &args.cluster)?;
    let replayed = run.replay(home, args.machine.into())?;

    if args.json {
        let out = serde_json::json!({
            "cluster": run.manifest.id.as_str(),
            "identical": replayed.identical,
            "total_events": replayed.total_events,
            "net_events": replayed.net_events,
            "keyframes_compared": replayed.keyframes_compared,
            "node_diffs": replayed.node_diffs,
            "net_diff": replayed.net_diff,
            "machine_diff": replayed.machine_diff,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else if replayed.identical {
        println!(
            "identical to the recording: {} nodes, {} trace records, {} network events, {} cluster keyframe(s) matched",
            run.manifest.nodes.len(),
            replayed.total_events,
            replayed.net_events,
            replayed.keyframes_compared,
        );
    } else {
        let paint = color::stderr();
        eprintln!(
            "{} replay of cluster {} diverged:",
            paint.prefix(),
            run.manifest.id
        );
        for d in &replayed.node_diffs {
            eprintln!("  - {d}");
        }
        if let Some(d) = &replayed.net_diff {
            eprintln!("  - {d}");
        }
        if let Some(d) = &replayed.machine_diff {
            eprintln!("  - {d}");
        }
        return Ok(ExitCode::from(exit::DIFFERS));
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_fork(home: &Home, args: ClusterForkArgs) -> Result<ExitCode> {
    rewind_vmm::kvm::open()?;
    let parent = ClusterRun::find(home, &args.cluster)?;
    let keyframes = if args.no_keyframes {
        Keyframes::Skip
    } else {
        Keyframes::Take
    };
    let forked = parent.fork(
        home,
        args.at_ms,
        args.schedule,
        args.seed,
        keyframes,
        !args.quiet,
    )?;
    print_cluster_summary(&forked);
    if forked.manifest.verdict.failed() {
        return Ok(ExitCode::from(exit::DIFFERS));
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_ls(home: &Home, args: ClusterLsArgs) -> Result<ExitCode> {
    let runs = ClusterRun::list(home)?;
    for run in &runs {
        if args.json {
            println!("{}", serde_json::to_string(&run.manifest)?);
        } else {
            let status = verdict_tag(&run.manifest.verdict);
            let nodes = run.manifest.nodes.len();
            let ms = run
                .manifest
                .outcome
                .as_ref()
                .map_or(0.0, |o| o.cluster_ns as f64 / 1_000_000.0);
            println!(
                "{}  {:<20}  {:<10}  {} nodes  {:>8.1}ms  sched={}",
                run.manifest.id, run.manifest.name, status, nodes, ms, run.manifest.schedule
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_show(home: &Home, args: ClusterShowArgs) -> Result<ExitCode> {
    let run = ClusterRun::find(home, &args.cluster)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&run.manifest)?);
        return Ok(ExitCode::SUCCESS);
    }
    print_cluster_summary(&run);
    Ok(ExitCode::SUCCESS)
}

fn cmd_net(home: &Home, args: ClusterNetArgs) -> Result<ExitCode> {
    let run = ClusterRun::find(home, &args.cluster)?;
    let events = run.net_events()?;
    let names: Vec<String> = run.manifest.nodes.iter().map(|n| n.name.clone()).collect();
    let idx_map = node_index_map(&run.manifest);
    let filter_node = match &args.node {
        Some(name) => {
            let &i = idx_map.get(name).with_context(|| {
                format!(
                    "cluster {} has no node {name:?} (nodes: {})",
                    run.manifest.id,
                    names.join(", ")
                )
            })?;
            Some(i)
        }
        None => None,
    };
    let from_ns = args.from_ms.map_or(0, |ms| ms.saturating_mul(1_000_000));
    let to_ns = args
        .to_ms
        .map_or(u64::MAX, |ms| ms.saturating_mul(1_000_000));

    for ev in &events {
        let ns = net_event_ns(ev);
        if ns < from_ns || ns > to_ns {
            continue;
        }
        if args.drops && !matches!(ev, NetEvent::Drop { .. }) {
            continue;
        }
        if args.faults && matches!(ev, NetEvent::Tx { .. } | NetEvent::Deliver { .. }) {
            continue;
        }
        if let Some(target) = filter_node
            && !net_event_involves(ev, target)
        {
            continue;
        }
        if args.json {
            println!("{}", serde_json::to_string(ev)?);
        } else {
            println!("{}", format_net_event(ev, &names));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_logs(home: &Home, args: ClusterLogsArgs) -> Result<ExitCode> {
    let run = ClusterRun::find(home, &args.cluster)?;
    let target_nodes: Vec<String> = match &args.node {
        Some(name) => vec![name.clone()],
        None => run.manifest.nodes.iter().map(|n| n.name.clone()).collect(),
    };
    let multi = target_nodes.len() > 1;
    if args.json {
        let mut out = serde_json::Map::new();
        for name in &target_nodes {
            let node_run = run.node_run(name)?;
            let mut lines = Vec::new();
            node_run.output_lines(args.step, &mut |line| {
                lines.push(line.text.to_string());
            })?;
            let next_offset = lines.len();
            let start = args.since.min(next_offset);
            let mut slice = lines[start..].to_vec();
            if let Some(t) = args.tail
                && slice.len() > t
            {
                slice = slice[slice.len() - t..].to_vec();
            }
            if !multi {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "node": name,
                        "lines": slice,
                        "next_offset": next_offset,
                    }))?
                );
                return Ok(ExitCode::SUCCESS);
            }
            out.insert(
                name.clone(),
                serde_json::json!({
                    "lines": slice,
                    "next_offset": next_offset,
                }),
            );
        }
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(ExitCode::SUCCESS);
    }
    for name in &target_nodes {
        let node_run = run.node_run(name)?;
        let mut lines = Vec::new();
        node_run.output_lines(args.step, &mut |line| {
            lines.push(line.text.to_string());
        })?;
        let start = args.since.min(lines.len());
        let mut slice = &lines[start..];
        if let Some(t) = args.tail
            && slice.len() > t
        {
            slice = &slice[slice.len() - t..];
        }
        for line in slice {
            if multi {
                println!("[{name}] {line}");
            } else {
                println!("{line}");
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_pcap(home: &Home, args: ClusterPcapArgs) -> Result<ExitCode> {
    rewind_vmm::kvm::open()?;
    let run = ClusterRun::find(home, &args.cluster)?;
    let to_stdout = args.output.as_os_str() == "-";
    let stats = if to_stdout {
        let stdout = std::io::stdout();
        let mut out = std::io::BufWriter::new(stdout.lock());
        run.export_pcap(
            home,
            &mut out,
            args.from_ms,
            args.to_ms,
            args.node.as_deref(),
        )?
    } else {
        let file = std::fs::File::create(&args.output)
            .with_context(|| format!("creating {}", args.output.display()))?;
        let mut out = std::io::BufWriter::new(file);
        run.export_pcap(
            home,
            &mut out,
            args.from_ms,
            args.to_ms,
            args.node.as_deref(),
        )?
    };
    if !to_stdout {
        eprintln!(
            "wrote {} ({} packets, {} bytes, {:.3}ms..{:.3}ms)",
            args.output.display(),
            stats.packets,
            stats.bytes,
            stats.from_ns as f64 / 1_000_000.0,
            stats.to_ns as f64 / 1_000_000.0,
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_video(home: &Home, args: ClusterVideoArgs) -> Result<ExitCode> {
    rewind_vmm::kvm::open()?;
    let run = ClusterRun::find(home, &args.cluster)?;
    let opts = VideoExportOptions {
        fps: args.fps,
        from_ms: args.from_ms,
        to_ms: args.to_ms,
        timestamp_overlay: args.timestamp,
        input_overlay: args.show_input,
    };
    let stats = run.export_video(home, &args.node, &args.output, &opts)?;
    eprintln!(
        "wrote {} ({}x{}, {} frames @ {} fps, {} non-blank, {:.3}ms..{:.3}ms)",
        args.output.display(),
        stats.width,
        stats.height,
        stats.frames,
        stats.fps,
        stats.non_blank_frames,
        stats.from_ns as f64 / 1_000_000.0,
        stats.to_ns as f64 / 1_000_000.0,
    );
    Ok(ExitCode::SUCCESS)
}

fn cmd_frames(home: &Home, args: ClusterFramesArgs) -> Result<ExitCode> {
    rewind_vmm::kvm::open()?;
    let run = ClusterRun::find(home, &args.cluster)?;
    let stats = run.export_frame_strip(home, &args.node, args.fps, args.max_width, !args.no_input)?;
    if args.json {
        println!("{}", serde_json::to_string(&stats)?);
    } else {
        eprintln!(
            "wrote {} ({}x{} WebP, {} samples, {} unique frames, {:.1} KiB @ {} fps)",
            stats.dir.display(),
            stats.width,
            stats.height,
            stats.samples,
            stats.unique_frames,
            stats.total_bytes as f64 / 1024.0,
            stats.fps,
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_inspect(home: &Home, args: ClusterInspectArgs) -> Result<ExitCode> {
    use std::io::Write as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    rewind_vmm::kvm::open()?;
    let specs: Vec<rewind_core::forward::ForwardSpec> = args
        .forwards
        .iter()
        .map(|s| rewind_core::forward::ForwardSpec::parse(s))
        .collect::<Result<Vec<_>>>()?;

    let run = ClusterRun::find(home, &args.cluster)?;
    let (mut cluster, mut bridge, ready) =
        run.prepare_forward(home, args.at_ms, None, args.bind, &specs)?;

    if args.json {
        println!("{}", serde_json::to_string(&ready)?);
        std::io::stdout().flush()?;
    } else {
        eprintln!(
            "read-only fork of cluster {} ({}) at {}ms VT (Ctrl-C to stop):",
            run.manifest.id, run.manifest.name, ready.at_ms
        );
        for f in &ready.forwards {
            eprintln!(
                "  {}:{}  ->  {} ({}:{})",
                f.host, f.host_port, f.node, f.guest_ip, f.guest_port
            );
        }
    }

    let stop = Arc::new(AtomicBool::new(false));
    if args.exit_on_stdin_eof {
        let stop_stdin = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            let mut stdin = std::io::stdin().lock();
            loop {
                match std::io::Read::read(&mut stdin, &mut buf) {
                    Ok(0) | Err(_) => {
                        stop_stdin.store(true, AtomicOrdering::Relaxed);
                        break;
                    }
                    Ok(_) => {}
                }
            }
        });
    }

    rewind_core::forward::run_forward_loop(&mut cluster, &mut bridge, stop)?;
    Ok(ExitCode::SUCCESS)
}

fn cmd_remove(home: &Home, args: ClusterRemoveArgs) -> Result<ExitCode> {
    let removed = ClusterRun::remove_many(home, &args.clusters)?;
    for id in &removed {
        println!("removed cluster {id}");
    }
    if !removed.is_empty() {
        eprintln!(
            "{} `rewind gc` removes the pages and images no run uses any more",
            color::stderr().prefix()
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_prune(home: &Home, args: ClusterPruneArgs) -> Result<ExitCode> {
    let older_than = args
        .older_than
        .as_deref()
        .map(parse_prune_duration)
        .transpose()?;
    let filter = ClusterPruneFilter {
        older_than,
        keep: args.keep,
        name: args.name,
        verdict: args.verdict.map(Into::into),
        invalid: args.invalid,
    };
    let report = prune_clusters(home, &filter, args.dry_run)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(ExitCode::SUCCESS);
    }
    let verb = if args.dry_run {
        "would remove"
    } else {
        "removed"
    };
    for item in &report.removed {
        let label = item
            .name
            .as_deref()
            .map(|n| format!(" ({n})"))
            .unwrap_or_default();
        println!(
            "{verb} {}{} ({}): {}",
            item.id,
            label,
            crate::show::size(item.bytes),
            item.reason
        );
    }
    for skipped in &report.skipped_newer {
        eprintln!(
            "{} skipped {} (newer format; upgrade rewind): {}",
            color::stderr().prefix(),
            skipped.id,
            skipped.reason
        );
    }
    if report.removed.is_empty() {
        eprintln!(
            "{} no recorded clusters matched prune criteria",
            color::stderr().prefix()
        );
        return Ok(ExitCode::SUCCESS);
    }
    let summary_verb = if args.dry_run { "would free" } else { "freed" };
    println!(
        "{summary_verb} {} across {} cluster(s)",
        crate::show::size(report.bytes),
        report.removed.len()
    );
    if !args.dry_run {
        eprintln!(
            "{} `rewind gc` removes the pages and images no run uses any more",
            color::stderr().prefix()
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn net_event_ns(ev: &NetEvent) -> u64 {
    match ev {
        NetEvent::Tx { ns, .. }
        | NetEvent::Deliver { ns, .. }
        | NetEvent::Drop { ns, .. }
        | NetEvent::Duplicate { ns, .. }
        | NetEvent::Partition { ns, .. }
        | NetEvent::Heal { ns }
        | NetEvent::NodeCrash { ns, .. }
        | NetEvent::NodeRestart { ns, .. }
        | NetEvent::LinkUpdated { ns, .. }
        | NetEvent::Clog { ns, .. }
        | NetEvent::Unclog { ns, .. }
        | NetEvent::NodePause { ns, .. }
        | NetEvent::NodeResume { ns, .. }
        | NetEvent::ClockStep { ns, .. }
        | NetEvent::ClockDrift { ns, .. }
        | NetEvent::NemesisToggled { ns, .. }
        | NetEvent::BuggifyToggled { ns, .. }
        | NetEvent::DiskPowerLoss { ns, .. } => *ns,
    }
}

fn net_event_involves(ev: &NetEvent, node: usize) -> bool {
    match ev {
        NetEvent::Tx { src, .. } => *src == node,
        NetEvent::Deliver { src, dst, .. }
        | NetEvent::Drop { src, dst, .. }
        | NetEvent::Duplicate { src, dst, .. } => *src == node || *dst == node,
        NetEvent::LinkUpdated { from, to, .. } => *from == node || *to == node,
        NetEvent::Clog { from, to, .. } | NetEvent::Unclog { from, to, .. } => {
            from.is_none_or(|f| f == node) || to.is_some_and(|t| t == node)
        }
        NetEvent::NodeCrash { node: n, .. }
        | NetEvent::NodeRestart { node: n, .. }
        | NetEvent::NodePause { node: n, .. }
        | NetEvent::NodeResume { node: n, .. }
        | NetEvent::ClockStep { node: n, .. }
        | NetEvent::ClockDrift { node: n, .. }
        | NetEvent::DiskPowerLoss { node: n, .. } => *n == node,
        NetEvent::Partition { .. }
        | NetEvent::Heal { .. }
        | NetEvent::NemesisToggled { .. }
        | NetEvent::BuggifyToggled { .. } => true,
    }
}

fn verdict_tag(v: &ClusterVerdict) -> String {
    match v {
        ClusterVerdict::Unfinished => "unfinished".into(),
        ClusterVerdict::Passed => "passed".into(),
        ClusterVerdict::Failed { .. } => "FAILED".into(),
    }
}

fn print_cluster_summary(run: &ClusterRun) {
    let m = &run.manifest;
    println!("cluster {} ({})", m.id, m.name);
    println!(
        "  verdict: {}  seed={}  schedule={}  stop_when={}",
        verdict_tag(&m.verdict),
        m.seed,
        m.schedule,
        m.stop_when
    );
    if let Some(o) = &m.outcome {
        println!(
            "  virtual: {:.3}ms  wall: {}ms  stop: {}  frames: {} tx / {} delivered / {} dropped / {} dup",
            o.cluster_ns as f64 / 1_000_000.0,
            o.wall_ms,
            o.stop,
            o.tx_frames,
            o.delivered_frames,
            o.dropped_frames,
            o.duplicated_frames
        );
        if o.partitions > 0 || o.crashes > 0 || o.restarts > 0 {
            println!(
                "  faults:  {} partitions, {} crashes, {} restarts",
                o.partitions, o.crashes, o.restarts
            );
        }
        println!("  nodes:");
        for (nm, nr) in m.nodes.iter().zip(&o.nodes) {
            let state = if let Some(raw) = nr.status {
                match rewind_trace::ending::ExitStatus::from_wait(raw) {
                    rewind_trace::ending::ExitStatus::Code(c) => format!("exited:{c}"),
                    rewind_trace::ending::ExitStatus::Signal { signo, .. } => {
                        format!("signal:{signo}")
                    }
                }
            } else {
                "running".to_string()
            };
            println!(
                "    {:<12} {:<15} {:<8} {:>7} steps {:>9.2}ms  boots={}  {state}",
                nm.name,
                nm.ip,
                nm.role,
                nr.steps,
                nr.local_ns as f64 / 1_000_000.0,
                nr.boot_count,
            );
        }
    }
    if let ClusterVerdict::Failed { reasons } = &m.verdict {
        println!("  failures:");
        for r in reasons {
            println!("    - {r}");
        }
    }
    if !m.probes.is_empty() {
        let items: Vec<String> = m
            .probes
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        println!("  probes:  {}", items.join(", "));
    }
    if let Some(hash) = &m.trace_hash {
        println!("  trace:   {}", &hash[..12.min(hash.len())]);
    }
}

/// Resolves either a single-node `Run` (when `node` is `None`) or one node's
/// `Run` view inside a multi-node `ClusterRun` (when `node` is `Some(name)`).
pub(crate) fn resolve_run_or_node(
    home: &Home,
    query: &str,
    node: Option<&str>,
) -> Result<rewind_core::Run> {
    if let Some(name) = node {
        let cluster = ClusterRun::find(home, query)?;
        cluster.node_run(name)
    } else {
        rewind_core::Run::find(home, query)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explore_exit_code_fails_on_engine_errors() {
        assert_eq!(format!("{:?}", explore_exit_code(0, 0)), format!("{:?}", ExitCode::SUCCESS));
        assert_eq!(
            format!("{:?}", explore_exit_code(0, 1)),
            format!("{:?}", ExitCode::FAILURE)
        );
        assert_eq!(
            format!("{:?}", explore_exit_code(1, 0)),
            format!("{:?}", ExitCode::from(exit::DIFFERS))
        );
        assert_eq!(
            format!("{:?}", explore_exit_code(1, 2)),
            format!("{:?}", ExitCode::from(exit::DIFFERS))
        );
    }
}
