//! Multi-VM conservative parallel discrete-event cluster coordinator.
//!
//! Runs `N` KVM [`Machine`] instances connected through a deterministic
//! [`NetSwitch`] in virtual-time order. Causality is preserved by computing
//! each node's Chandy–Misra–Bryant safe lookahead horizon from link propagation
//! delays, idle timers (null messages), in-flight packets, and scheduled
//! faults, then executing all eligible runnable nodes concurrently across
//! dedicated per-node host threads.
//!
//! Because every round's runnable set, horizons, PRNG draws, and commit order
//! are pure functions of deterministic cluster state (independent of host
//! thread timing), parallel multi-threaded execution (`parallel = true`) and
//! single-threaded sequential execution (`parallel = false`) produce bit-for-bit
//! identical per-node traces, network logs, and keyframes.
//!
//! Supports:
//! - Independent per-node clocks with path-independent per-boot anchor skew and
//!   drift (ppm),
//! - Partitioned-node decoupling (blocked links do not constrain lookahead
//!   until healed),
//! - Hard node crashes (dropping the VM) and cold restarts (booting a fresh VM
//!   with a deterministic seed derived from `(base_seed, boot_count)`),
//! - Cluster keyframes capturing all nodes + the virtual switch state for
//!   causally-exact seeking, node inspection, and cluster forking.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
#[cfg(not(target_os = "macos"))]
use std::sync::mpsc::SyncSender;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::checkpoint::CheckpointId;
use crate::coverage::{BuggifyConfig, Coverage};
use crate::disk::{DiskCheckpoint, DiskFaultConfig};
pub use crate::net::BranchConfig;
use crate::net::{
    DropReason, FaultAction, FaultHooks, FaultKind, HidEvent, InFlightFrame, NetEvent, NetStats,
    NetSwitch, NetSwitchConfig, NetSwitchState,
};
use crate::snapshot::{Keyframe, Pages, PreparedKeyframe, finish_keyframe};
use crate::{Config, DirtyLog, Interrupter, Machine, Observer, Outcome, Stop};

/// Default virtual-time execution slice hint (50 µs). Connected nodes run up
/// to their full link-latency lookahead horizon rather than breaking every
/// `slice_ns`; `slice_ns` acts as a lower bound on the unconstrained window.
pub const DEFAULT_SLICE_NS: u64 = 50_000;

/// Minimum virtual-time lookahead window (5 ms) above global virtual time for
/// nodes whose peers are partitioned, idle, or exited. Keeps partitioned nodes
/// decoupled and parallel while bounding skew at interactive faults and
/// keeping `wait_signal` / `advance` responsive.
const UNCONSTRAINED_WINDOW_NS: u64 = 5_000_000;

/// Maximum VM exits a node executes in a single round slice. Large enough that
/// multi-millisecond lookahead windows complete in one round under both
/// `--clock exits` and `--clock branches` without cutting slices artificially
/// short, while still bounding pathological zero-quantum loops.
const MAX_STEPS_PER_SLICE: u64 = 8_192;

/// Role of a node in a cluster.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeRole {
    /// Long-running daemon / replica (e.g., server, database, consensus node).
    #[default]
    Service,
    /// Workload driver / test client whose exit terminates the cluster when
    /// `stop_when == StopWhen::Driver`.
    Driver,
}

/// Condition under which the cluster stops cleanly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopWhen {
    /// Stop once all nodes have exited.
    #[default]
    All,
    /// Stop as soon as any node exits.
    Any,
    /// Stop once all `NodeRole::Driver` nodes have exited (falls back to `All`
    /// if no node has `NodeRole::Driver`).
    Driver,
}

/// Configuration of one node in a cluster.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClusterNodeConfig {
    pub name: String,
    pub config: Config,
    pub role: NodeRole,
    /// Initial virtual clock offset relative to cluster time, in nanoseconds.
    pub clock_skew_ns: i64,
    /// Clock rate drift relative to cluster time, in parts per million
    /// (e.g., `+500` = 0.05% faster, `-500` = 0.05% slower).
    pub clock_drift_ppm: i32,
    /// Base seed used to derive deterministic RNG seeds on reboot.
    pub base_seed: u64,
}

/// Full configuration of a multi-VM cluster.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClusterConfig {
    pub nodes: Vec<ClusterNodeConfig>,
    pub network: NetSwitchConfig,
    pub stop_when: StopWhen,
    /// Optional cap on cluster virtual time (ns).
    pub max_virtual_ns: Option<u64>,
    /// Optional exact coordinator step at which replay stops (recorded by
    /// interactive sessions on `cluster.finish`).
    pub stop_at_step: Option<u64>,
    /// Minimum unconstrained window hint (ns).
    pub slice_ns: u64,
    /// Execute eligible nodes concurrently across dedicated per-node host
    /// threads (`true`), or sequentially on the calling thread (`false`).
    /// Both modes run the exact same deterministic lookahead schedule and
    /// produce bit-for-bit identical traces and events.
    pub parallel: bool,
}

/// Why a cluster execution stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClusterStop {
    /// Stop condition (`StopWhen`) was satisfied.
    Completed,
    /// Every live node is idle with no armed timer, no in-flight packets, and
    /// no scheduled faults remaining.
    Stalled,
    /// Cluster reached `max_virtual_ns`.
    MaxVirtualTime,
    /// Host wall-clock deadline expired.
    TimedOut,
    /// Observer asked to pause (e.g., seeking to a specific node step).
    Paused,
}

/// Summary of one node when a cluster run ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterNodeOutcome {
    pub name: String,
    pub role: NodeRole,
    pub steps: u64,
    pub local_ns: u64,
    pub boot_count: u32,
    pub crashed: bool,
    pub stop: Option<String>,
}

/// Summary of a finished (or paused) cluster execution.
#[derive(Clone, Debug)]
pub struct ClusterOutcome {
    pub stop: ClusterStop,
    pub cluster_ns: u64,
    pub cluster_step: u64,
    pub nodes: Vec<ClusterNodeOutcome>,
    pub net_stats: NetStats,
}

/// Snapshot of cluster quiescence passed to [`ClusterObserver::on_quiescent`]
/// whenever every live node is idle and zero network frames are in flight.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuiescentState {
    /// Deterministically sorted `(node_idx, barrier_name)` pairs currently
    /// parked on `http://rewind/barrier/<name>`.
    pub waiting_barriers: Vec<(usize, String)>,
    /// Indices of nodes that are alive (neither exited, crashed, nor paused).
    pub live_nodes: Vec<usize>,
    /// Indices of nodes that are currently paused (`FaultKind::Pause`).
    pub paused_nodes: Vec<usize>,
    /// Indices of nodes that have exited.
    pub exited_nodes: Vec<usize>,
    /// Indices of nodes that are currently crashed.
    pub crashed_nodes: Vec<usize>,
    /// Whether any timed fault, nemesis tick, or ready pinned fault is pending.
    pub has_pending_faults: bool,
    /// Earliest upcoming guest timer across all live nodes (if any).
    pub next_timer_ns: Option<u64>,
}

/// Per-probe watched node hit counts (`per_node[probe_i] = [(node_idx, hits)]`)
/// paired with cluster-wide legacy HTTP `/probe/` counts (`legacy[probe_i]`).
pub type ProbeHitsByNode = (Vec<Vec<(usize, u64)>>, Vec<u64>);

/// Receives per-node trace records and cluster-wide network/fault events.
pub trait ClusterObserver {
    /// Called right before delivering a node's slice trace records and serial
    /// bytes at canonical cluster virtual timestamp `cluster_ns`.
    fn node_slice_time(&mut self, _node: usize, _cluster_ns: u64) {}
    fn node_record(&mut self, _node: usize, _step: u64, _record: &[u8]) {}
    fn node_serial(&mut self, _node: usize, _step: u64, _byte: u8) {}
    fn net_event(&mut self, _event: &NetEvent) {}
    /// Raw Ethernet frame transmitted by `src` at cluster virtual time `ns`
    /// (used for on-demand `.pcap` export during replay).
    fn net_tx_frame(&mut self, _ns: u64, _src: usize, _frame: &[u8]) {}
    /// Guest signal or barrier arrival sent to the virtual `http://rewind` endpoint.
    fn control_signal(&mut self, _signal: &crate::control::ControlSignal) {}
    /// Called whenever every live node is idle and the virtual network is
    /// quiescent (no in-flight frames or pending RX), right before jumping
    /// virtual time to the next timer. Return `true` to pause immediately
    /// (used for deterministic deadlock detection).
    fn on_quiescent(&mut self, _cluster_ns: u64, _state: &QuiescentState) -> bool {
        false
    }
    /// Return true to pause the cluster loop at the end of the current round.
    fn stop(&self) -> bool {
        false
    }
    /// Return true to interrupt an individual node's slice mid-way (used when
    /// running sequentially with an ad-hoc stop condition).
    fn stop_mid_slice(&self) -> bool {
        false
    }
    /// Optional exact guest step at which `node` must pause mid-slice (used by
    /// `rewind cluster seek` / `cat` / `files` / `gdb` in parallel mode).
    fn node_step_limit(&self, _node: usize) -> Option<u64> {
        None
    }
    /// Optional cluster step at which `Cluster::run` must pause cleanly at a
    /// round boundary (used by `ClusterRun::replay` to align with recorded
    /// cluster keyframes).
    fn cluster_step_limit(&self) -> Option<u64> {
        None
    }
    /// Whether this observer consumes full trace batches (`REWIND_EV_IO`,
    /// `REWIND_EV_SWITCH` batches, and non-mark/non-console events). Returning
    /// `false` lets the monitor clear `rewind_shared.io_head`/`io_lost` without
    /// host-side varint encoding while keeping guest RAM bit-for-bit identical.
    fn wants_trace_records(&self) -> bool {
        true
    }
    /// Optional probe names to watch after each committed cluster round.
    /// Returns `(probe_names, optional_node_indices)`. When `Some`,
    /// `Cluster::run` reads only those probe hit counts from guest coverage
    /// regions and legacy HTTP `/probe/` and notifies [`Self::on_probe_hits`]
    /// on every round without adding guest exits or perturbing scheduling.
    fn watched_probes(&self) -> Option<(&[String], Option<&[usize]>)> {
        None
    }
    /// Called after each committed cluster round when [`Self::watched_probes`]
    /// returns `Some`, with per-watched-node total hit counts (live region +
    /// carried pre-crash coverage) and cluster-wide legacy HTTP `/probe/`
    /// counts in probe-name order. Return `true` to pause at this exact slice
    /// boundary.
    fn on_probe_hits(
        &mut self,
        _cluster_ns: u64,
        _cluster_step: u64,
        _per_node: &[Vec<(usize, u64)>],
        _legacy: &[u64],
    ) -> bool {
        false
    }
}

/// Serializable state of one node inside a [`ClusterKeyframe`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClusterNodeKeyframe {
    pub keyframe: Option<Keyframe>,
    pub idle: bool,
    pub net_rx_pending: bool,
    pub cluster_ns: u64,
    pub boot_cluster_ns: u64,
    pub local_base_ns: u64,
    pub boot_count: u32,
    pub step_base: u64,
    pub exited: bool,
    pub paused: bool,
    pub clock_drift_ppm: Option<i32>,
    pub reset_switches_next: bool,
    pub reset_io_next: bool,
    pub disk: Option<crate::disk::DiskSnapshot>,
    pub pending_rx: Vec<InFlightFrame>,
    /// Deferred `virtio-vsock` control responses queued while this node was
    /// paused. Stored out-of-band in `ClusterVirtioExtension` (`.ckf` v9 /
    /// saved snapshot v9) to keep v3..v8 bincode layout untouched.
    #[serde(skip)]
    pub pending_vsock_responses: Vec<(u64, Vec<u8>)>,
    /// Coverage of the node's earlier boots, which a crash wiped from its
    /// region; see [`Cluster::coverage`]. Not in the keyframe's bincode,
    /// which keeps the layout keyframes had before coverage regions: the
    /// `.ckf` file carries it after the keyframe (`rewind-core`'s
    /// `encode_keyframe`).
    #[serde(skip)]
    pub coverage_carry: Option<Box<Coverage>>,
}

/// Whole-cluster snapshot at a deterministic cluster point, sharing the same
/// content-addressed page store as single-node keyframes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClusterKeyframe {
    pub cluster_step: u64,
    pub cluster_ns: u64,
    pub parent: Option<u64>,
    pub switch: NetSwitchState,
    pub nodes: Vec<ClusterNodeKeyframe>,
    /// Effective virtual switch configuration at the time this keyframe was
    /// captured (including active branch seed, jitter, fault window, nemesis,
    /// and BUGGIFY settings). Omitted from the v4 bincode body and carried as
    /// JSON in v8 `.ckf` / `rwcsnap` files because [`NetSwitchConfig`] holds
    /// tagged-serde faults and legacy v3/v4/v7 files omit it.
    #[serde(skip)]
    pub switch_config: Option<NetSwitchConfig>,
    /// Per-node active [`rewind_trace::schedule::Schedule`] at keyframe time
    /// (persisted out-of-band in `.ckf` / `rwcsnap` v11 so `branch_in_place`
    /// schedules survive keyframe/snapshot restore). Empty on legacy v3..v10.
    #[serde(skip)]
    pub node_schedules: Vec<rewind_trace::schedule::Schedule>,
    /// Per-node effective `base_seed` at keyframe time (used for deterministic
    /// reboot seeds after `branch_in_place`). Empty on legacy v3..v10.
    #[serde(skip)]
    pub node_base_seeds: Vec<u64>,
    /// Pending delayed dynamic faults scheduled by `branch_in_place` at
    /// keyframe time (persisted out-of-band as JSON in v11). Empty on legacy v3..v10.
    #[serde(skip)]
    pub dynamic_faults: Vec<(u64, FaultKind)>,
}

/// In-memory trace encoders for one cluster node (`None` when crashed).
pub type NodeEncoders = Option<(
    Option<rewind_trace::io_records::Encoder>,
    Option<rewind_trace::switches::Encoder>,
)>;

/// Cached metadata mirrored from a node's [`Machine`] so coordinator queries
/// (`is_runnable`, `local_now`, `next_timer_cluster_ns`, `node_steps`, etc.)
/// require zero cross-thread or cross-process round-trips.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct NodeMeta {
    step: u64,
    now: u64,
    is_idle: bool,
    net_rx_pending: bool,
    timer_deadline: Option<u64>,
    stopped: Option<Stop>,
    can_restore_in_place: bool,
}

impl NodeMeta {
    fn from_machine(m: &Machine) -> NodeMeta {
        NodeMeta {
            step: m.step(),
            now: m.now(),
            is_idle: m.is_idle(),
            net_rx_pending: m.net_rx_pending(),
            timer_deadline: m.timer_deadline(),
            stopped: m.stopped(),
            can_restore_in_place: m.can_restore_in_place(),
        }
    }
}

/// Serializable subset of [`Outcome`] returned by a cluster slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum SliceOutcome {
    Paused,
    Idle,
    Interrupted,
    Stopped(Stop),
}

impl SliceOutcome {
    fn from_outcome(outcome: Outcome) -> Result<SliceOutcome> {
        match outcome {
            Outcome::Paused | Outcome::TxReady => Ok(SliceOutcome::Paused),
            Outcome::Idle => Ok(SliceOutcome::Idle),
            Outcome::Interrupted => Ok(SliceOutcome::Interrupted),
            Outcome::Stopped(stop) => Ok(SliceOutcome::Stopped(stop)),
            Outcome::Debug(d) => bail!("unexpected debug stop during cluster slice: {d:?}"),
        }
    }
}

/// Buffered trace records and serial bytes produced by one node during a slice.
#[derive(Default, Serialize, Deserialize)]
struct SliceEvents {
    records: Vec<(u64, Vec<u8>)>,
    serial: Vec<(u64, u8)>,
}

struct BufferingObserver {
    step_base: u64,
    wants_trace_records: bool,
    events: SliceEvents,
}

impl Observer for BufferingObserver {
    fn record(&mut self, step: u64, record: &[u8]) {
        self.events
            .records
            .push((self.step_base + step, record.to_vec()));
    }

    fn serial(&mut self, step: u64, byte: u8) {
        self.events.serial.push((self.step_base + step, byte));
    }

    fn wants_trace_records(&self) -> bool {
        self.wants_trace_records
    }
}

#[derive(Serialize, Deserialize)]
struct SliceReply {
    outcome: SliceOutcome,
    meta: NodeMeta,
    events: SliceEvents,
    tx_frames: Vec<(u64, Vec<u8>)>,
    vsock_requests: Vec<(u64, u64, Vec<u8>)>,
    vsock_closed: Vec<u64>,
    probe_hits: Vec<u64>,
}

type EncodersPair = (
    Option<rewind_trace::io_records::Encoder>,
    Option<rewind_trace::switches::Encoder>,
);

/// Summary of how [`Cluster::restore_in_place`] restored each node.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreStats {
    /// Nodes rolled back in place by rewriting only pages dirtied since the
    /// snapshot (zero VM teardown / child respawn).
    pub in_place_nodes: usize,
    /// Nodes restored by rebuilding a fresh [`Machine`] inside the existing
    /// worker (e.g. nodes that were crashed or on a different `boot_count`).
    pub full_restore_nodes: usize,
    /// Nodes that are crashed in the target snapshot.
    pub crashed_nodes: usize,
    /// Total 4 KiB guest pages rewritten across in-place restored nodes.
    pub pages_rewritten: usize,
}

/// How a cluster worker obtains snapshot pages during `Restore` /
/// `RestoreInPlace`: directly from a `rewind-store` directory on disk (zero
/// page-byte IPC) or inline via [`MemPages`] for in-memory test stores.
#[derive(Debug, Serialize, Deserialize)]
enum PageSource {
    StorePath(PathBuf),
    Inline(MemPages),
}

struct StoreRefPages<'a>(&'a rewind_store::Store);

impl Pages for StoreRefPages<'_> {
    fn put_all(&mut self, _pages: &[&[u8]]) -> Result<Vec<[u8; 32]>> {
        bail!("read-only worker store does not store pages")
    }
    fn get(&self, hash: &[u8; 32], out: &mut [u8]) -> Result<()> {
        self.0.get(hash, out)
    }
    fn store_path(&self) -> Option<&Path> {
        Some(self.0.path())
    }
}

struct StoreMutPages<'a>(&'a mut rewind_store::Store);

impl Pages for StoreMutPages<'_> {
    fn put_all(&mut self, pages: &[&[u8]]) -> Result<Vec<[u8; 32]>> {
        self.0.put_all(pages)
    }
    fn get(&self, hash: &[u8; 32], out: &mut [u8]) -> Result<()> {
        self.0.get(hash, out)
    }
    fn store_path(&self) -> Option<&Path> {
        Some(self.0.path())
    }
}

#[derive(Default)]
struct WorkerStoreCache(Option<(PathBuf, rewind_store::Store)>);

impl WorkerStoreCache {
    fn open(&mut self, path: &Path) -> Result<&mut rewind_store::Store> {
        let needs_open = self
            .0
            .as_ref()
            .is_none_or(|(cached, _)| cached.as_path() != path);
        if needs_open {
            self.0 = None;
            let store = rewind_store::Store::open(path)?;
            self.0 = Some((path.to_path_buf(), store));
        }
        Ok(&mut self.0.as_mut().expect("opened above").1)
    }
}

fn extract_node_chain(chain: &[ClusterKeyframe], idx: usize, boot_count: u32) -> Vec<Keyframe> {
    let mut node_chain = Vec::new();
    for ck in chain {
        let nk = &ck.nodes[idx];
        if nk.boot_count == boot_count
            && let Some(kf) = &nk.keyframe
        {
            if kf.parent.is_none() {
                node_chain.clear();
            }
            node_chain.push(kf.clone());
        }
    }
    node_chain
}

/// Extracts only the current boot's records from a multi-boot per-node trace,
/// rebasing outer record steps back to boot-local steps (`0..`) for
/// [`Machine::restore`] and `Encoder::resume`.
fn boot_local_trace(trace: &[(u64, Vec<u8>)], step_base: u64) -> Vec<(u64, Vec<u8>)> {
    if step_base == 0 {
        return trace.to_vec();
    }
    let start = trace.partition_point(|(s, _)| *s < step_base);
    trace[start..]
        .iter()
        .map(|(s, rec)| (s - step_base, rec.clone()))
        .collect()
}

fn build_page_source(chain: &[Keyframe], pages: &(dyn Pages + Sync)) -> Result<PageSource> {
    if let Some(path) = pages.store_path() {
        return Ok(PageSource::StorePath(path.to_path_buf()));
    }
    let mut page_hashes: BTreeMap<u32, [u8; 32]> = BTreeMap::new();
    for kf in chain {
        for &(page, hash) in &kf.pages {
            if hash == crate::snapshot::ZERO_PAGE {
                page_hashes.remove(&page);
            } else {
                page_hashes.insert(page, hash);
            }
        }
    }
    let mut mem_pages = MemPages::default();
    let mut buf = vec![0u8; crate::layout::PAGE_SIZE];
    for hash in page_hashes.into_values() {
        if let std::collections::hash_map::Entry::Vacant(e) = mem_pages.pages.entry(hash) {
            pages.get(&hash, &mut buf)?;
            e.insert(buf.clone());
        }
    }
    Ok(PageSource::Inline(mem_pages))
}

fn build_disk_page_source(
    snap: &crate::disk::DiskSnapshot,
    pages: &dyn Pages,
) -> Result<PageSource> {
    if let Some(path) = pages.store_path() {
        return Ok(PageSource::StorePath(path.to_path_buf()));
    }
    let mut mem_pages = MemPages::default();
    let mut buf = vec![0u8; crate::disk::BLOCK_SIZE];
    for hash in snap.referenced_hashes() {
        if let std::collections::hash_map::Entry::Vacant(e) = mem_pages.pages.entry(hash) {
            pages.get(&hash, &mut buf)?;
            e.insert(buf.clone());
        }
    }
    Ok(PageSource::Inline(mem_pages))
}

type DiskSnapshotPayload = (crate::disk::DiskSnapshot, Option<MemPages>);

fn worker_snapshot_disk(
    disk: &Option<Arc<Mutex<crate::disk::VirtualDisk>>>,
    store_path: Option<&Path>,
    store_cache: &mut WorkerStoreCache,
) -> Result<Option<DiskSnapshotPayload>> {
    let Some(d) = disk else {
        return Ok(None);
    };
    let g = d
        .lock()
        .map_err(|_| anyhow!("virtual disk lock poisoned during snapshot"))?;
    if let Some(path) = store_path {
        let store = store_cache.open(path)?;
        let mut sp = StoreMutPages(store);
        let snap = g.snapshot_to_pages(&mut sp)?;
        sp.0.sync()?;
        Ok(Some((snap, None)))
    } else {
        let mut mem = MemPages::default();
        let snap = g.snapshot_to_pages(&mut mem)?;
        Ok(Some((snap, Some(mem))))
    }
}

fn strip_disk_config(cfg: &Config) -> Config {
    let mut out = cfg.clone();
    out.disk_attached = cfg.disk_mib.is_some() || cfg.disk_image.is_some() || cfg.disk_attached;
    out.disk_mib = None;
    out.disk_image = None;
    out.disk_image_hash = None;
    out
}

/// Owns an exclusively created private `0o700` transfer directory
/// (`rewind-xfer-<pid>-<seq>.d`) containing `disk.bin` (and any CoW base
/// sidecar). Because the directory itself is reserved atomically before
/// export, collisions never occur and dropping the guard can never delete a
/// pre-existing file (#1132, #1133).
struct TempDiskTransferFile(PathBuf, PathBuf);

impl TempDiskTransferFile {
    fn new(disk_dir: Option<&Path>) -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt;

        static NEXT_XFER_ID: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(1);
        let parent = match disk_dir {
            Some(d) => d.to_path_buf(),
            None => std::env::temp_dir().join("rewind-disks"),
        };
        std::fs::create_dir_all(&parent)
            .with_context(|| format!("creating disk transfer dir {}", parent.display()))?;
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = NEXT_XFER_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let xfer_dir = parent.join(format!("rewind-xfer-{pid}-{seq}.d"));
            match std::fs::DirBuilder::new().mode(0o700).create(&xfer_dir) {
                Ok(()) => return Ok(Self(xfer_dir.join("disk.bin"), xfer_dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("creating private disk transfer dir {}", xfer_dir.display())
                    });
                }
            }
        }
        bail!(
            "exhausted retries creating unique disk transfer dir in {}",
            parent.display()
        )
    }
}

impl Drop for TempDiskTransferFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

fn worker_export_disk(
    disk: &Option<Arc<Mutex<crate::disk::VirtualDisk>>>,
    path: &Path,
) -> Result<bool> {
    let Some(d) = disk else {
        return Ok(false);
    };
    let g = d
        .lock()
        .map_err(|_| anyhow!("virtual disk lock poisoned during export"))?;
    g.export_transfer_file(path)?;
    Ok(true)
}

enum StagedWorkerDisk {
    Apply(Box<crate::disk::StagedDiskRestore>),
    Replace(Arc<Mutex<crate::disk::VirtualDisk>>),
    Clear,
}

fn worker_stage_disk(
    disk: &Option<Arc<Mutex<crate::disk::VirtualDisk>>>,
    store_cache: &mut WorkerStoreCache,
    snap: Option<crate::disk::DiskSnapshot>,
    pages: PageSource,
    spill_dir: Option<&Path>,
) -> Result<StagedWorkerDisk> {
    match snap {
        Some(s) => match disk {
            Some(d) => {
                let g = d
                    .lock()
                    .map_err(|_| anyhow!("virtual disk lock poisoned during restore staging"))?;
                let staged = match &pages {
                    PageSource::StorePath(path) => {
                        let store = store_cache.open(path)?;
                        let sp = StoreRefPages(store);
                        g.stage_restore_from_pages(&s, &sp)?
                    }
                    PageSource::Inline(mem) => g.stage_restore_from_pages(&s, mem)?,
                };
                Ok(StagedWorkerDisk::Apply(Box::new(staged)))
            }
            None => {
                let fresh = match &pages {
                    PageSource::StorePath(path) => {
                        let store = store_cache.open(path)?;
                        let sp = StoreRefPages(store);
                        crate::disk::VirtualDisk::from_snapshot(&s, &sp, spill_dir)?
                    }
                    PageSource::Inline(mem) => {
                        crate::disk::VirtualDisk::from_snapshot(&s, mem, spill_dir)?
                    }
                };
                Ok(StagedWorkerDisk::Replace(Arc::new(Mutex::new(fresh))))
            }
        },
        None => Ok(StagedWorkerDisk::Clear),
    }
}

fn worker_commit_staged_disk(
    disk: &mut Option<Arc<Mutex<crate::disk::VirtualDisk>>>,
    machine: &mut Option<Machine>,
    staged: StagedWorkerDisk,
) {
    match staged {
        StagedWorkerDisk::Apply(s) => {
            if let Some(d) = disk.as_ref() {
                if let Ok(mut g) = d.lock() {
                    g.apply_staged_restore(*s);
                }
                if let Some(m) = machine.as_mut() {
                    m.set_disk(d.clone());
                }
            }
        }
        StagedWorkerDisk::Replace(d) => {
            if let Some(m) = machine.as_mut() {
                m.set_disk(d.clone());
            }
            *disk = Some(d);
        }
        StagedWorkerDisk::Clear => {
            if let Some(m) = machine.as_mut() {
                m.clear_disk();
            }
            *disk = None;
        }
    }
}

/// Per-worker interrupt coordinator scoping deadline kicks to their exact
/// `RunSlice` sequence number so a late interrupt for a finished slice cannot
/// latch `asked = true` on the worker's [`Interrupter`] and pause the next run.
#[derive(Default)]
struct SliceInterruptState {
    interrupter: Option<Interrupter>,
    active_slice: Option<u64>,
    completed_up_to: u64,
    cancelled_up_to: u64,
}

impl SliceInterruptState {
    fn set_interrupter(&mut self, intr: Option<Interrupter>) {
        self.interrupter = intr;
    }

    fn request_interrupt(&mut self, slice_id: u64) {
        if slice_id <= self.completed_up_to {
            return;
        }
        self.cancelled_up_to = self.cancelled_up_to.max(slice_id);
        if let Some(active) = self.active_slice
            && active <= slice_id
            && let Some(intr) = self.interrupter.as_ref()
        {
            intr.interrupt();
        }
    }

    /// Marks `slice_id` active unless an interrupt for it already arrived;
    /// returns `false` when the slice was already cancelled before entry.
    fn enter_slice(&mut self, slice_id: u64) -> bool {
        if let Some(intr) = self.interrupter.as_ref() {
            intr.clear();
        }
        if self.cancelled_up_to >= slice_id {
            self.completed_up_to = self.completed_up_to.max(slice_id);
            return false;
        }
        self.active_slice = Some(slice_id);
        true
    }

    fn leave_slice(&mut self, slice_id: u64) {
        self.active_slice = None;
        self.completed_up_to = self.completed_up_to.max(slice_id);
        if let Some(intr) = self.interrupter.as_ref() {
            intr.clear();
        }
    }
}

#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments, reason = "worker restore helper")]
fn worker_restore_full(
    machine: &mut Option<Machine>,
    vm_live: &mut bool,
    shared_intr: &Arc<Mutex<SliceInterruptState>>,
    store_cache: &mut WorkerStoreCache,
    config: &Config,
    chain: &[Keyframe],
    pages: PageSource,
    trace: &[(u64, Vec<u8>)],
    dirty_log: DirtyLog,
    idle: bool,
    net_rx_pending: bool,
) -> Result<NodeMeta> {
    if let Ok(mut g) = shared_intr.lock() {
        g.set_interrupter(None);
    }
    drop(machine.take());
    *vm_live = false;
    let mut m = match pages {
        PageSource::StorePath(path) => {
            let store = store_cache.open(&path)?;
            let rp = StoreRefPages(store);
            Machine::restore(config, chain, &rp, trace, dirty_log)?
        }
        PageSource::Inline(mem_pages) => {
            Machine::restore(config, chain, &mem_pages, trace, dirty_log)?
        }
    };
    m.set_cluster_mode(true);
    m.set_idle(idle, net_rx_pending);
    let meta = NodeMeta::from_machine(&m);
    if let Ok(mut g) = shared_intr.lock() {
        g.set_interrupter(Some(m.interrupter()));
    }
    *machine = Some(m);
    *vm_live = true;
    Ok(meta)
}

type StagedWorkerInPlace = (crate::checkpoint::StagedInPlaceRestore, bool, bool);

#[allow(clippy::too_many_arguments, reason = "in-place restore parameters")]
fn worker_stage_restore_in_place(
    machine: &mut Option<Machine>,
    store_cache: &mut WorkerStoreCache,
    chain: &[Keyframe],
    pages: PageSource,
    trace: &[(u64, Vec<u8>)],
    schedule: Option<rewind_trace::schedule::Schedule>,
    idle: bool,
    net_rx_pending: bool,
) -> Result<StagedWorkerInPlace> {
    let m = machine
        .as_mut()
        .context("worker has no live machine for in-place restore")?;
    let chain_refs: Vec<&Keyframe> = chain.iter().collect();
    let mut staged = match pages {
        PageSource::StorePath(path) => {
            let store = store_cache.open(&path)?;
            let rp = StoreRefPages(store);
            m.stage_restore_in_place(&chain_refs, &rp, trace)?
        }
        PageSource::Inline(mem_pages) => m.stage_restore_in_place(&chain_refs, &mem_pages, trace)?,
    };
    staged.schedule = schedule;
    Ok((staged, idle, net_rx_pending))
}

fn worker_commit_staged_restore_in_place(
    machine: &mut Option<Machine>,
    staged: Option<StagedWorkerInPlace>,
    rollback_out: &mut Option<crate::checkpoint::InPlaceRollback>,
) -> Result<(NodeMeta, usize)> {
    let m = machine
        .as_mut()
        .context("worker has no live machine to commit in-place restore")?;
    let (staged_restore, idle, net_rx_pending) =
        staged.context("worker has no staged in-place restore to commit")?;
    let (rewritten, rb) = m.apply_staged_restore_in_place(staged_restore)?;
    m.set_cluster_mode(true);
    m.set_idle(idle, net_rx_pending);
    *rollback_out = Some(rb);
    Ok((NodeMeta::from_machine(m), rewritten))
}

enum WorkerReq {
    Boot {
        config: Box<Config>,
        dirty_log: DirtyLog,
        initial_local: u64,
        vm_gen: u64,
    },
    #[cfg(not(target_os = "macos"))]
    Attach {
        machine: Box<Machine>,
        vm_gen: u64,
    },
    #[cfg(target_os = "macos")]
    Restore {
        config: Box<Config>,
        chain: Vec<Keyframe>,
        pages: PageSource,
        trace: Vec<(u64, Vec<u8>)>,
        dirty_log: DirtyLog,
        idle: bool,
        net_rx_pending: bool,
        vm_gen: u64,
    },
    #[cfg(not(target_os = "macos"))]
    StageRestoreFull {
        config: Box<Config>,
        chain: Vec<Keyframe>,
        pages: PageSource,
        trace: Vec<(u64, Vec<u8>)>,
        dirty_log: DirtyLog,
        idle: bool,
        net_rx_pending: bool,
        vm_gen: u64,
    },
    #[cfg(not(target_os = "macos"))]
    CommitStagedRestoreFull,
    #[cfg(not(target_os = "macos"))]
    DiscardStagedRestoreFull,
    NeededInPlaceHashes {
        chain: Vec<Keyframe>,
    },
    StageRestoreInPlace {
        chain: Vec<Keyframe>,
        pages: PageSource,
        trace: Vec<(u64, Vec<u8>)>,
        schedule: Option<rewind_trace::schedule::Schedule>,
        idle: bool,
        net_rx_pending: bool,
    },
    CommitStagedRestoreInPlace,
    DiscardStagedRestoreInPlace,
    RollbackInPlace,
    ClearInPlaceRollback,
    RunSlice {
        slice_id: u64,
        horizon_local: u64,
        horizon_cluster_ns: u64,
        max_steps: u64,
        step_base: u64,
        allow_idle_skip: bool,
        wants_trace_records: bool,
        watch_probe_hashes: Vec<u64>,
    },
    DeliverRx {
        frame: Vec<u8>,
    },
    DeliverVsock {
        conn_id: u64,
        resp: Vec<u8>,
    },
    AdvanceIdleTo {
        target_local: u64,
    },
    SendInput {
        data: Vec<u8>,
    },
    SendHid {
        events: Vec<HidEvent>,
    },
    ReadFramebuffer,
    ReadCoverage,
    ReadSyscallCoverage,
    ClearSyscallCoverage,
    WriteCoverage {
        offset: usize,
        bytes: Vec<u8>,
    },
    KeyframeDirect {
        parent: Option<u64>,
        store_path: PathBuf,
    },
    PrepareKeyframe {
        parent: Option<u64>,
    },
    CommitPreparedKeyframe(Option<Vec<(u32, [u8; 32])>>),
    SnapshotNonDestructive,
    Encoders,
    SetEncoders(Box<EncodersPair>),
    DiskStats,
    DiskSnapshot {
        store_path: Option<PathBuf>,
    },
    ExportDisk {
        path: PathBuf,
    },
    #[cfg(target_os = "macos")]
    ImportDisk {
        path: PathBuf,
        spill_dir: Option<PathBuf>,
    },
    StageRestoreDisk {
        snap: Option<Box<crate::disk::DiskSnapshot>>,
        pages: PageSource,
        spill_dir: Option<PathBuf>,
    },
    CommitStagedDisk,
    DiscardStagedDisk,
    SetDiskFaults(DiskFaultConfig),
    Checkpoint,
    RollbackCheckpoint {
        id: Option<CheckpointId>,
        vm_gen: u64,
        disk_cp: Option<u64>,
    },
    #[cfg(target_os = "macos")]
    HasCheckpoints,
    CanReleaseCheckpoint {
        id: CheckpointId,
        vm_gen: u64,
        #[cfg(target_os = "macos")]
        parked: bool,
    },
    ReleaseCheckpoint {
        id: Option<CheckpointId>,
        vm_gen: u64,
        disk_cp: Option<u64>,
        #[cfg(target_os = "macos")]
        parked: bool,
    },
    CanRewind {
        id: Option<CheckpointId>,
        vm_gen: u64,
        disk_cp: Option<u64>,
    },
    Rewind {
        id: Option<CheckpointId>,
        vm_gen: u64,
        disk_cp: Option<u64>,
        schedule: Option<rewind_trace::schedule::Schedule>,
        disk_faults: Option<DiskFaultConfig>,
    },
    SetBranch {
        schedule: rewind_trace::schedule::Schedule,
        disk_faults: Option<DiskFaultConfig>,
    },
    RamHash,
    #[cfg(not(target_os = "macos"))]
    TakeMachine,
    Crash,
    /// Drops the live/parked VM without triggering `disk.on_power_loss()` (used
    /// during Phase 3 of snapshot restore when transitioning to a crashed target).
    DropMachine,
    #[cfg(not(target_os = "macos"))]
    Shutdown,
}

type FramebufferFrame = (crate::FramebufferInfo, Vec<u8>);

enum WorkerResp {
    Meta(Result<NodeMeta>),
    RestoredInPlace(Result<(NodeMeta, usize)>),
    Slice(Box<Result<SliceReply>>),
    DeliverRx(Result<(bool, NodeMeta)>),
    DeliverVsock(Result<NodeMeta>),
    Keyframe(Box<Result<Option<(Keyframe, bool)>>>),
    NeededHashes(Result<Vec<[u8; 32]>>),
    PreparedKeyframe(Box<Result<Option<PreparedKeyframe>>>),
    NonDestructive(Box<Result<(Keyframe, MemPages, NodeEncoders)>>),
    Encoders(Box<NodeEncoders>),
    DiskStats(Option<crate::disk::DiskStats>),
    DiskSnapshot(Box<Result<Option<DiskSnapshotPayload>>>),
    Framebuffer(Box<Result<Option<FramebufferFrame>>>),
    Coverage(Box<Result<Option<Vec<u8>>>>),
    CoverageWritten(Result<()>),
    Checkpointed(Result<(Option<CheckpointId>, Option<u64>)>),
    /// Returns whether the target worker still owns any live checkpoints
    /// (used on macOS to immediately retire parked child workers once empty).
    Released(Result<bool>),
    Rewound(Result<(Option<NodeMeta>, usize)>),
    RamHash(Option<[u8; 32]>),
    Unit,
    ResultUnit(Result<()>),
    ResultBool(Result<bool>),
    #[cfg(not(target_os = "macos"))]
    Machine(Option<Box<(Machine, BTreeMap<u64, DiskCheckpoint>)>>),
    Crashed(Result<(u64, Option<crate::disk::PowerLossOutcome>)>),
}

/// Dedicated OS thread owning one cluster node's [`Machine`] for its entire
/// lifetime so KVM vCPU execution and thread-bound PMU branch counters stay
/// permanently pinned to the same thread.
#[cfg(not(target_os = "macos"))]
struct NodeWorker {
    name: String,
    req_tx: SyncSender<WorkerReq>,
    resp_rx: Receiver<WorkerResp>,
    interrupter: Arc<Mutex<SliceInterruptState>>,
    next_slice_id: std::sync::atomic::AtomicU64,
    handle: Option<JoinHandle<()>>,
}

#[cfg(not(target_os = "macos"))]
impl NodeWorker {
    fn spawn(idx: usize, name: String) -> Result<NodeWorker> {
        let (req_tx, req_rx) = mpsc::sync_channel::<WorkerReq>(1);
        let (resp_tx, resp_rx) = mpsc::sync_channel::<WorkerResp>(1);
        let interrupter = Arc::new(Mutex::new(SliceInterruptState::default()));
        let intr_worker = interrupter.clone();
        let thread_name = format!("rewind-node-{idx}");
        let handle = std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || worker_loop(req_rx, resp_tx, intr_worker))
            .with_context(|| format!("spawning worker thread for cluster node {name}"))?;
        Ok(NodeWorker {
            name,
            req_tx,
            resp_rx,
            interrupter,
            next_slice_id: std::sync::atomic::AtomicU64::new(1),
            handle: Some(handle),
        })
    }

    fn next_slice_id(&self) -> u64 {
        self.next_slice_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    fn send(&self, req: WorkerReq) -> Result<()> {
        self.req_tx
            .send(req)
            .map_err(|_| anyhow!("cluster worker for node {} terminated unexpectedly", self.name))
    }

    fn recv(&self) -> Result<WorkerResp> {
        self.resp_rx
            .recv()
            .map_err(|_| anyhow!("cluster worker for node {} panicked or disconnected", self.name))
    }

    fn try_recv(&self) -> std::result::Result<WorkerResp, TryRecvError> {
        self.resp_rx.try_recv()
    }

    fn recv_timeout(&self, timeout: Duration) -> std::result::Result<WorkerResp, RecvTimeoutError> {
        self.resp_rx.recv_timeout(timeout)
    }

    fn interrupt(&self, slice_id: u64) {
        if let Ok(mut guard) = self.interrupter.lock() {
            guard.request_interrupt(slice_id);
        }
    }
}

#[cfg(not(target_os = "macos"))]
impl Drop for NodeWorker {
    fn drop(&mut self) {
        let _ = self.req_tx.send(WorkerReq::Shutdown);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(all(test, not(target_os = "macos")))]
impl NodeWorker {
    fn mock_for_test(
        name: &str,
        mut handler: impl FnMut(WorkerReq) -> Option<WorkerResp> + Send + 'static,
    ) -> NodeWorker {
        let (req_tx, req_rx) = mpsc::sync_channel::<WorkerReq>(1);
        let (resp_tx, resp_rx) = mpsc::sync_channel::<WorkerResp>(1);
        let handle = std::thread::spawn(move || {
            while let Ok(req) = req_rx.recv() {
                if matches!(req, WorkerReq::Shutdown) {
                    break;
                }
                if let Some(resp) = handler(req) {
                    if resp_tx.send(resp).is_err() {
                        break;
                    }
                } else {
                    break;
                }
            }
        });
        NodeWorker {
            name: name.to_string(),
            req_tx,
            resp_rx,
            interrupter: Arc::new(Mutex::new(SliceInterruptState::default())),
            next_slice_id: std::sync::atomic::AtomicU64::new(1),
            handle: Some(handle),
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn worker_loop(
    req_rx: Receiver<WorkerReq>,
    resp_tx: SyncSender<WorkerResp>,
    shared_intr: Arc<Mutex<SliceInterruptState>>,
) {
    let mut machine: Option<Machine> = None;
    let mut current_vm_gen: u64 = 0;
    let mut parked_machines: BTreeMap<u64, Machine> = BTreeMap::new();
    let mut disk: Option<Arc<Mutex<crate::disk::VirtualDisk>>> = None;
    let mut disk_checkpoints: BTreeMap<u64, DiskCheckpoint> = BTreeMap::new();
    let mut next_disk_cp_id: u64 = 0;
    let mut staged_disk: Option<StagedWorkerDisk> = None;
    let mut staged_in_place: Option<StagedWorkerInPlace> = None;
    let mut in_place_rollback: Option<crate::checkpoint::InPlaceRollback> = None;
    let mut staged_full: Option<(Machine, bool, bool, u64)> = None;
    let mut store_cache = WorkerStoreCache::default();

    while let Ok(req) = req_rx.recv() {
        let resp = match req {
            WorkerReq::Boot {
                config,
                dirty_log,
                initial_local,
                vm_gen,
            } => {
                let res = (|| -> Result<NodeMeta> {
                    if disk.is_none()
                        && (config.disk_mib.is_some() || config.disk_image.is_some())
                        && let Some(d) = crate::disk::VirtualDisk::from_config(
                            config.disk_mib,
                            config.disk_image.as_deref(),
                            config.disk_image_hash,
                            config.disk_dir.as_deref(),
                        )?
                    {
                        disk = Some(Arc::new(Mutex::new(d)));
                    }
                    // Strip disk fields before Machine::boot so restart reuses
                    // the already-open `disk` handle without reopening a
                    // possibly-renamed base pathname or creating a spare overlay.
                    let boot_cfg = strip_disk_config(&config);
                    let mut m = Machine::boot(&boot_cfg, dirty_log)?;
                    if let Some(d) = &disk {
                        m.set_disk(d.clone());
                    }
                    m.set_cluster_mode(true);
                    if initial_local > 0 {
                        m.set_initial_now(initial_local)?;
                    }
                    let meta = NodeMeta::from_machine(&m);
                    if let Ok(mut g) = shared_intr.lock() {
                        g.set_interrupter(Some(m.interrupter()));
                    }
                    if let Some(prev) = machine.take()
                        && prev.has_checkpoints()
                    {
                        parked_machines.insert(current_vm_gen, prev);
                    }
                    machine = Some(m);
                    current_vm_gen = vm_gen;
                    Ok(meta)
                })();
                WorkerResp::Meta(res)
            }
            WorkerReq::Attach {
                machine: m,
                vm_gen,
            } => {
                let meta = NodeMeta::from_machine(&m);
                if let Ok(mut g) = shared_intr.lock() {
                    g.set_interrupter(Some(m.interrupter()));
                }
                machine = Some(*m);
                current_vm_gen = vm_gen;
                WorkerResp::Meta(Ok(meta))
            }
            WorkerReq::StageRestoreFull {
                config,
                chain,
                pages,
                trace,
                dirty_log,
                idle,
                net_rx_pending,
                vm_gen,
            } => {
                let res = (|| -> Result<Machine> {
                    match pages {
                        PageSource::StorePath(path) => {
                            let store = store_cache.open(&path)?;
                            let rp = StoreRefPages(store);
                            Machine::restore(&config, &chain, &rp, &trace, dirty_log)
                        }
                        PageSource::Inline(mem_pages) => {
                            Machine::restore(&config, &chain, &mem_pages, &trace, dirty_log)
                        }
                    }
                })();
                match res {
                    Ok(mut m) => {
                        m.set_cluster_mode(true);
                        m.set_idle(idle, net_rx_pending);
                        let meta = NodeMeta::from_machine(&m);
                        staged_full = Some((m, idle, net_rx_pending, vm_gen));
                        WorkerResp::Meta(Ok(meta))
                    }
                    Err(e) => {
                        staged_full = None;
                        WorkerResp::Meta(Err(e))
                    }
                }
            }
            WorkerReq::CommitStagedRestoreFull => {
                let res = match staged_full.take() {
                    Some((m, _, _, vm_gen)) => {
                        if let Ok(mut g) = shared_intr.lock() {
                            g.set_interrupter(Some(m.interrupter()));
                        }
                        let meta = NodeMeta::from_machine(&m);
                        parked_machines.clear();
                        machine = Some(m);
                        current_vm_gen = vm_gen;
                        Ok(meta)
                    }
                    None => Err(anyhow!("worker has no staged full restore to commit")),
                };
                WorkerResp::Meta(res)
            }
            WorkerReq::DiscardStagedRestoreFull => {
                staged_full = None;
                WorkerResp::Unit
            }
            WorkerReq::NeededInPlaceHashes { chain } => {
                let res = match machine.as_mut() {
                    Some(m) => {
                        let chain_refs: Vec<&Keyframe> = chain.iter().collect();
                        m.needed_in_place_hashes(&chain_refs)
                    }
                    None => Err(anyhow!("worker has no live machine for in-place restore")),
                };
                WorkerResp::NeededHashes(res)
            }
            WorkerReq::StageRestoreInPlace {
                chain,
                pages,
                trace,
                schedule,
                idle,
                net_rx_pending,
            } => {
                in_place_rollback = None;
                let res = worker_stage_restore_in_place(
                    &mut machine,
                    &mut store_cache,
                    &chain,
                    pages,
                    &trace,
                    schedule,
                    idle,
                    net_rx_pending,
                );
                match res {
                    Ok(staged) => {
                        staged_in_place = Some(staged);
                        WorkerResp::ResultUnit(Ok(()))
                    }
                    Err(e) => {
                        staged_in_place = None;
                        WorkerResp::ResultUnit(Err(e))
                    }
                }
            }
            WorkerReq::CommitStagedRestoreInPlace => {
                let res = worker_commit_staged_restore_in_place(
                    &mut machine,
                    staged_in_place.take(),
                    &mut in_place_rollback,
                );
                WorkerResp::RestoredInPlace(res)
            }
            WorkerReq::DiscardStagedRestoreInPlace => {
                staged_in_place = None;
                in_place_rollback = None;
                WorkerResp::Unit
            }
            WorkerReq::RollbackInPlace => {
                if let Some(rb) = in_place_rollback.take()
                    && let Some(m) = machine.as_mut()
                {
                    m.rollback_in_place(rb);
                }
                WorkerResp::Unit
            }
            WorkerReq::ClearInPlaceRollback => {
                in_place_rollback = None;
                parked_machines.clear();
                WorkerResp::Unit
            }
            WorkerReq::RunSlice {
                slice_id,
                horizon_local,
                horizon_cluster_ns,
                max_steps,
                step_base,
                allow_idle_skip,
                wants_trace_records,
                watch_probe_hashes,
            } => {
                let res = match machine.as_mut() {
                    Some(m) => {
                        let mut obs = BufferingObserver {
                            step_base,
                            wants_trace_records,
                            events: SliceEvents::default(),
                        };
                        let should_run = shared_intr
                            .lock()
                            .map(|mut g| g.enter_slice(slice_id))
                            .unwrap_or(true);
                        let run_res = if should_run {
                            let res = m.set_coverage_now(horizon_cluster_ns).and_then(|()| {
                                m.run_cluster_slice(
                                    horizon_local,
                                    max_steps,
                                    allow_idle_skip,
                                    &mut obs,
                                )
                            });
                            if let Ok(mut g) = shared_intr.lock() {
                                g.leave_slice(slice_id);
                            }
                            res
                        } else {
                            Ok(Outcome::Interrupted)
                        };
                        run_res.and_then(|outcome| {
                            let outcome = SliceOutcome::from_outcome(outcome)?;
                            let tx_frames = m.take_tx_frames();
                            let vsock_requests = m.take_vsock_requests();
                            let vsock_closed = m.take_vsock_closed_conns();
                            let meta = NodeMeta::from_machine(m);
                            let probe_hits = m.probe_hits_by_hash(&watch_probe_hashes);
                            Ok(SliceReply {
                                outcome,
                                meta,
                                events: obs.events,
                                tx_frames,
                                vsock_requests,
                                vsock_closed,
                                probe_hits,
                            })
                        })
                    }
                    None => Err(anyhow!("worker has no live Machine for RunSlice")),
                };
                WorkerResp::Slice(Box::new(res))
            }
            WorkerReq::DeliverRx { frame } => {
                let res = match machine.as_mut() {
                    Some(m) => m
                        .deliver_rx_frame(&frame)
                        .map(|ok| (ok, NodeMeta::from_machine(m))),
                    None => Err(anyhow!("worker has no live Machine for DeliverRx")),
                };
                WorkerResp::DeliverRx(res)
            }
            WorkerReq::DeliverVsock { conn_id, resp } => {
                let res = match machine.as_mut() {
                    Some(m) => m
                        .deliver_vsock_response(conn_id, resp)
                        .map(|()| NodeMeta::from_machine(m)),
                    None => Err(anyhow!("worker has no live Machine for DeliverVsock")),
                };
                WorkerResp::DeliverVsock(res)
            }
            WorkerReq::AdvanceIdleTo { target_local } => {
                let res = match machine.as_mut() {
                    Some(m) => m
                        .advance_idle_to(target_local)
                        .map(|()| NodeMeta::from_machine(m)),
                    None => Err(anyhow!("worker has no live Machine for AdvanceIdleTo")),
                };
                WorkerResp::Meta(res)
            }
            WorkerReq::SendInput { data } => {
                let res = match machine.as_mut() {
                    Some(m) => m
                        .send_console_input(&data)
                        .map(|()| NodeMeta::from_machine(m)),
                    None => Err(anyhow!("worker has no live Machine for SendInput")),
                };
                WorkerResp::Meta(res)
            }
            WorkerReq::SendHid { events } => {
                let res = match machine.as_mut() {
                    Some(m) => m
                        .send_hid_events(&events)
                        .map(|()| NodeMeta::from_machine(m)),
                    None => Err(anyhow!("worker has no live Machine for SendHid")),
                };
                WorkerResp::Meta(res)
            }
            WorkerReq::ReadFramebuffer => {
                let res = match machine.as_ref() {
                    Some(m) => m.read_framebuffer(),
                    None => Ok(None),
                };
                WorkerResp::Framebuffer(Box::new(res))
            }
            WorkerReq::ReadCoverage => {
                let res = match machine.as_ref() {
                    Some(m) => m.read_coverage_region(),
                    None => Ok(None),
                };
                WorkerResp::Coverage(Box::new(res))
            }
            WorkerReq::ReadSyscallCoverage => {
                let res = match machine.as_ref() {
                    Some(m) => m.read_syscall_coverage_raw(),
                    None => Ok(None),
                };
                WorkerResp::Coverage(Box::new(res))
            }
            WorkerReq::ClearSyscallCoverage => {
                let res = match machine.as_mut() {
                    Some(m) => m.clear_syscall_coverage(),
                    None => Ok(()),
                };
                WorkerResp::CoverageWritten(res)
            }
            WorkerReq::WriteCoverage { offset, bytes } => {
                let res = match machine.as_mut() {
                    Some(m) => m.write_coverage_region(offset, &bytes),
                    None => Ok(()),
                };
                WorkerResp::CoverageWritten(res)
            }
            WorkerReq::KeyframeDirect { parent, store_path } => {
                let res = match machine.as_mut() {
                    Some(m) => store_cache.open(&store_path).and_then(|store| {
                        let mut sp = StoreMutPages(store);
                        let kf = m.keyframe(&mut sp, parent)?;
                        sp.0.sync()?;
                        Ok(Some((kf, m.can_restore_in_place())))
                    }),
                    None => Ok(None),
                };
                WorkerResp::Keyframe(Box::new(res))
            }
            WorkerReq::PrepareKeyframe { parent } => {
                let res = match machine.as_mut() {
                    Some(m) => m.prepare_keyframe(parent).map(Some),
                    None => Ok(None),
                };
                WorkerResp::PreparedKeyframe(Box::new(res))
            }
            WorkerReq::CommitPreparedKeyframe(origin_pages) => {
                let can_restore = if let Some(m) = machine.as_mut() {
                    m.commit_prepared_keyframe(origin_pages);
                    m.can_restore_in_place()
                } else {
                    false
                };
                WorkerResp::ResultBool(Ok(can_restore))
            }
            WorkerReq::SnapshotNonDestructive => {
                let res = match machine.as_mut() {
                    Some(m) => {
                        let enc = m.encoders();
                        let mut mem_pages = MemPages::default();
                        m.snapshot_non_destructive(&mut mem_pages)
                            .map(|kf| (kf, mem_pages, Some(enc)))
                    }
                    None => Err(anyhow!("node is currently crashed")),
                };
                WorkerResp::NonDestructive(Box::new(res))
            }
            WorkerReq::Encoders => {
                WorkerResp::Encoders(Box::new(machine.as_ref().map(Machine::encoders)))
            }
            WorkerReq::SetEncoders(pair) => {
                let (io, switches) = *pair;
                if let Some(m) = machine.as_mut() {
                    m.set_encoders(io, switches);
                }
                WorkerResp::Unit
            }
            WorkerReq::DiskStats => {
                let s = disk
                    .as_ref()
                    .and_then(|d| d.lock().ok().map(|g| g.stats()));
                WorkerResp::DiskStats(s)
            }
            WorkerReq::DiskSnapshot { store_path } => {
                let res = worker_snapshot_disk(&disk, store_path.as_deref(), &mut store_cache);
                WorkerResp::DiskSnapshot(Box::new(res))
            }
            WorkerReq::ExportDisk { path } => {
                WorkerResp::ResultBool(worker_export_disk(&disk, &path))
            }
            WorkerReq::StageRestoreDisk {
                snap,
                pages,
                spill_dir,
            } => {
                let res = worker_stage_disk(
                    &disk,
                    &mut store_cache,
                    snap.map(|b| *b),
                    pages,
                    spill_dir.as_deref(),
                )
                .map(|s| {
                    staged_disk = Some(s);
                });
                WorkerResp::ResultUnit(res)
            }
            WorkerReq::CommitStagedDisk => {
                if let Some(s) = staged_disk.take() {
                    worker_commit_staged_disk(&mut disk, &mut machine, s);
                }
                // Release invalidated disk checkpoints so old unlinked overlay
                // generations and their file descriptors are reclaimed (#1201).
                disk_checkpoints.clear();
                WorkerResp::Unit
            }
            WorkerReq::DiscardStagedDisk => {
                staged_disk = None;
                WorkerResp::Unit
            }
            WorkerReq::SetDiskFaults(faults) => {
                let res = match &disk {
                    Some(d) => d
                        .lock()
                        .map_err(|_| anyhow!("virtual disk lock poisoned"))
                        .map(|mut g| g.set_faults(faults)),
                    None => Err(anyhow!("node does not have a virtual disk attached")),
                };
                WorkerResp::ResultUnit(res)
            }
            WorkerReq::Checkpoint => {
                let res = (|| -> Result<(Option<CheckpointId>, Option<u64>)> {
                    let cp_id = match machine.as_mut() {
                        Some(m) => Some(m.checkpoint()?),
                        None => None,
                    };
                    let dcp = match &disk {
                        Some(d) => match d.lock() {
                            Ok(mut g) => Some(g.checkpoint()),
                            Err(_) => {
                                if let Some(id) = cp_id
                                    && let Some(m) = machine.as_mut()
                                {
                                    let _ = m.rollback_leaf_checkpoint(id);
                                }
                                bail!("virtual disk lock poisoned during checkpoint");
                            }
                        },
                        None => None,
                    };
                    let disk_cp_id = if let Some(dcp) = dcp {
                        let id = next_disk_cp_id;
                        next_disk_cp_id += 1;
                        disk_checkpoints.insert(id, dcp);
                        Some(id)
                    } else {
                        None
                    };
                    Ok((cp_id, disk_cp_id))
                })();
                WorkerResp::Checkpointed(res)
            }
            WorkerReq::RollbackCheckpoint {
                id,
                vm_gen,
                disk_cp,
            } => {
                if let Some(cp_id) = id
                    && current_vm_gen == vm_gen
                    && let Some(m) = machine.as_mut()
                {
                    let _ = m.rollback_leaf_checkpoint(cp_id);
                }
                if let Some(dcp_id) = disk_cp {
                    disk_checkpoints.remove(&dcp_id);
                }
                WorkerResp::Unit
            }
            WorkerReq::CanReleaseCheckpoint { id, vm_gen } => {
                let res = if current_vm_gen == vm_gen
                    && let Some(m) = machine.as_ref()
                {
                    m.can_release_checkpoint(id).map(|()| true)
                } else if let Some(parked) = parked_machines.get(&vm_gen) {
                    parked.can_release_parked_checkpoint(id).map(|()| true)
                } else {
                    Ok(false)
                };
                WorkerResp::Released(res)
            }
            WorkerReq::ReleaseCheckpoint {
                id,
                vm_gen,
                disk_cp,
            } => {
                let res = (|| -> Result<bool> {
                    if let Some(cp_id) = id {
                        if current_vm_gen == vm_gen
                            && let Some(m) = machine.as_mut()
                        {
                            m.release_checkpoint(cp_id)?;
                        } else if let Some(parked) = parked_machines.get_mut(&vm_gen) {
                            parked.release_parked_checkpoint(cp_id)?;
                            if !parked.has_checkpoints() {
                                parked_machines.remove(&vm_gen);
                            }
                        }
                    }
                    if let Some(dcp_id) = disk_cp {
                        disk_checkpoints.remove(&dcp_id);
                    }
                    Ok(machine.as_ref().is_some_and(Machine::has_checkpoints)
                        || !parked_machines.is_empty()
                        || !disk_checkpoints.is_empty())
                })();
                WorkerResp::Released(res)
            }
            WorkerReq::CanRewind {
                id,
                vm_gen,
                disk_cp,
            } => {
                let res = (|| -> Result<()> {
                    if let Some(dcp_id) = disk_cp {
                        let d = disk
                            .as_ref()
                            .context("cannot rewind node disk: no virtual disk attached")?;
                        if d.is_poisoned() {
                            bail!("cannot rewind node disk: virtual disk lock poisoned");
                        }
                        if !disk_checkpoints.contains_key(&dcp_id) {
                            bail!(
                                "cannot rewind node disk: unknown or released disk checkpoint {dcp_id}"
                            );
                        }
                    }
                    if let Some(cp_id) = id {
                        let target = if current_vm_gen == vm_gen
                            && let Some(m) = machine.as_ref()
                        {
                            m
                        } else {
                            parked_machines.get(&vm_gen).with_context(|| {
                                format!(
                                    "cannot rewind node: checkpointed VM for vm_gen {vm_gen} no longer live"
                                )
                            })?
                        };
                        target.can_rewind(cp_id)?;
                    }
                    Ok(())
                })();
                WorkerResp::ResultUnit(res)
            }
            WorkerReq::Rewind {
                id,
                vm_gen,
                disk_cp,
                schedule,
                disk_faults,
            } => {
                let res = (|| -> Result<(Option<NodeMeta>, usize)> {
                    // Stage/validate disk and VM preconditions BEFORE mutating
                    // either disk or machine state (#1350).
                    if let Some(dcp_id) = disk_cp {
                        let d = disk
                            .as_ref()
                            .context("cannot rewind node disk: no virtual disk attached")?;
                        if d.is_poisoned() {
                            bail!("cannot rewind node disk: virtual disk lock poisoned");
                        }
                        if !disk_checkpoints.contains_key(&dcp_id) {
                            bail!(
                                "cannot rewind node disk: unknown or released disk checkpoint {dcp_id}"
                            );
                        }
                    }
                    if let Some(cp_id) = id {
                        let target = if current_vm_gen == vm_gen
                            && let Some(m) = machine.as_ref()
                        {
                            m
                        } else {
                            parked_machines.get(&vm_gen).with_context(|| {
                                format!(
                                    "cannot rewind node: checkpointed VM for vm_gen {vm_gen} no longer live"
                                )
                            })?
                        };
                        target.can_rewind(cp_id)?;
                    }

                    // Rewind VM BEFORE touching disk so any fallible VM rewind
                    // leaves disk and active/parked machines untouched.
                    let out = match id {
                        Some(cp_id) => {
                            let is_active = current_vm_gen == vm_gen && machine.is_some();
                            let rewritten = if is_active {
                                let m = machine.as_mut().expect("checked active above");
                                m.rewind_local(cp_id)?
                            } else {
                                let parked = parked_machines
                                    .get_mut(&vm_gen)
                                    .expect("validated parked vm_gen above");
                                parked.rewind_local(cp_id)?
                            };
                            if !is_active {
                                let parked = parked_machines
                                    .remove(&vm_gen)
                                    .expect("validated parked vm_gen above");
                                if let Ok(mut g) = shared_intr.lock() {
                                    g.set_interrupter(None);
                                }
                                if let Some(prev) = machine.take()
                                    && prev.has_checkpoints()
                                {
                                    parked_machines.insert(current_vm_gen, prev);
                                }
                                machine = Some(parked);
                                current_vm_gen = vm_gen;
                            }
                            let m = machine.as_mut().expect("active machine installed");
                            if let Some(d) = &disk {
                                m.set_disk(d.clone());
                            }
                            if let Some(sched) = schedule {
                                m.set_schedule(sched);
                            }
                            if let Ok(mut g) = shared_intr.lock() {
                                g.set_interrupter(Some(m.interrupter()));
                            }
                            (Some(NodeMeta::from_machine(m)), rewritten)
                        }
                        None => {
                            if let Ok(mut g) = shared_intr.lock() {
                                g.set_interrupter(None);
                            }
                            if let Some(m) = machine.take()
                                && m.has_checkpoints()
                            {
                                parked_machines.insert(current_vm_gen, m);
                            }
                            current_vm_gen = vm_gen;
                            (None, 0)
                        }
                    };

                    // Commit infallible disk rewind and fault settings after VM
                    // rewind succeeds.
                    if let Some(dcp_id) = disk_cp
                        && let Some(dcp) = disk_checkpoints.get(&dcp_id)
                        && let Some(d) = &disk
                        && let Ok(mut g) = d.lock()
                    {
                        g.rewind(dcp);
                        if let Some(df) = disk_faults {
                            g.set_faults(df);
                        }
                    } else if let Some(df) = disk_faults
                        && let Some(d) = &disk
                        && let Ok(mut g) = d.lock()
                    {
                        g.set_faults(df);
                    }
                    Ok(out)
                })();
                WorkerResp::Rewound(res)
            }
            WorkerReq::SetBranch {
                schedule,
                disk_faults,
            } => {
                if let Some(m) = machine.as_mut() {
                    m.set_schedule(schedule);
                }
                if let Some(df) = disk_faults
                    && let Some(d) = &disk
                    && let Ok(mut g) = d.lock()
                {
                    g.set_faults(df);
                }
                WorkerResp::Unit
            }
            WorkerReq::RamHash => WorkerResp::RamHash(machine.as_ref().map(Machine::ram_hash)),
            WorkerReq::TakeMachine => {
                if let Ok(mut g) = shared_intr.lock() {
                    g.set_interrupter(None);
                }
                parked_machines.clear();
                let cps = std::mem::take(&mut disk_checkpoints);
                let taken = machine.take().map(|mut m| {
                    m.release_counters();
                    Box::new((m, cps))
                });
                WorkerResp::Machine(taken)
            }
            WorkerReq::Crash => {
                let res = (|| -> Result<(u64, Option<crate::disk::PowerLossOutcome>)> {
                    let power_loss = if let Some(d) = &disk {
                        let mut g = d
                            .lock()
                            .map_err(|_| anyhow!("virtual disk lock poisoned during crash"))?;
                        Some(g.on_power_loss_detail()?)
                    } else {
                        None
                    };
                    if let Ok(mut g) = shared_intr.lock() {
                        g.set_interrupter(None);
                    }
                    let steps = match machine.take() {
                        Some(m) => {
                            let s = m.step();
                            if m.has_checkpoints() {
                                parked_machines.insert(current_vm_gen, m);
                            }
                            s
                        }
                        None => 0,
                    };
                    Ok((steps, power_loss))
                })();
                WorkerResp::Crashed(res)
            }
            WorkerReq::DropMachine => {
                if let Ok(mut g) = shared_intr.lock() {
                    g.set_interrupter(None);
                }
                drop(machine.take());
                parked_machines.clear();
                WorkerResp::Unit
            }
            WorkerReq::Shutdown => {
                if let Ok(mut g) = shared_intr.lock() {
                    g.set_interrupter(None);
                }
                drop(machine.take());
                parked_machines.clear();
                break;
            }
        };
        if resp_tx.send(resp).is_err() {
            break;
        }
    }
}

/// Runs a single cluster node's VM inside a dedicated child worker process
/// communicating over stdin/stdout (used on macOS Hypervisor.framework where
/// each OS process may hold at most one VM).
#[cfg(not(target_os = "macos"))]
pub fn run_process_worker_stdio() -> Result<()> {
    bail!("cluster _worker is only used on macOS Hypervisor.framework")
}

#[cfg(target_os = "macos")]
mod proc_worker {
    use super::*;
    use std::io::{BufReader, BufWriter, Read, Write};
    use std::process::{Child, ChildStdin, Command, Stdio};

    /// Worker-IPC wrapper preserving out-of-band VirtIO device snapshots across
    /// `bincode` serialization while keeping [`Keyframe`]'s v1 bincode body frozen.
    #[derive(Serialize, Deserialize)]
    pub(super) struct IpcKeyframe(Keyframe, crate::virtio_mmio::VirtioDevicesSnapshot);

    impl IpcKeyframe {
        fn pack(kf: Keyframe) -> Self {
            let virtio = kf.virtio_state().clone();
            Self(kf, virtio)
        }
        fn unpack(mut self) -> Keyframe {
            self.0.set_virtio_state(self.1);
            self.0
        }
    }

    #[derive(Serialize, Deserialize)]
    pub(super) struct IpcPreparedKeyframe(
        PreparedKeyframe,
        crate::virtio_mmio::VirtioDevicesSnapshot,
    );

    impl IpcPreparedKeyframe {
        fn pack(pkf: PreparedKeyframe) -> Self {
            let virtio = pkf.virtio_state().clone();
            Self(pkf, virtio)
        }
        fn unpack(mut self) -> PreparedKeyframe {
            self.0.set_virtio_state(self.1);
            self.0
        }
    }

    #[derive(Serialize, Deserialize)]
    pub(super) enum WireReq {
        Boot {
            config: Box<Config>,
            dirty_log: DirtyLog,
            initial_local: u64,
            vm_gen: u64,
        },
        Restore {
            config: Box<Config>,
            chain: Vec<IpcKeyframe>,
            pages: PageSource,
            trace: Vec<(u64, Vec<u8>)>,
            dirty_log: DirtyLog,
            idle: bool,
            net_rx_pending: bool,
            vm_gen: u64,
        },
        NeededInPlaceHashes {
            chain: Vec<IpcKeyframe>,
        },
        StageRestoreInPlace {
            chain: Vec<IpcKeyframe>,
            pages: PageSource,
            trace: Vec<(u64, Vec<u8>)>,
            schedule: Option<rewind_trace::schedule::Schedule>,
            idle: bool,
            net_rx_pending: bool,
        },
        CommitStagedRestoreInPlace,
        DiscardStagedRestoreInPlace,
        RollbackInPlace,
        ClearInPlaceRollback,
        RunSlice {
            slice_id: u64,
            horizon_local: u64,
            horizon_cluster_ns: u64,
            max_steps: u64,
            step_base: u64,
            allow_idle_skip: bool,
            wants_trace_records: bool,
            watch_probe_hashes: Vec<u64>,
        },
        DeliverRx {
            frame: Vec<u8>,
        },
        DeliverVsock {
            conn_id: u64,
            resp: Vec<u8>,
        },
        AdvanceIdleTo {
            target_local: u64,
        },
        SendInput {
            data: Vec<u8>,
        },
        SendHid {
            events: Vec<HidEvent>,
        },
        ReadFramebuffer,
        ReadCoverage,
        ReadSyscallCoverage,
        ClearSyscallCoverage,
        WriteCoverage {
            offset: usize,
            bytes: Vec<u8>,
        },
        KeyframeDirect {
            parent: Option<u64>,
            store_path: PathBuf,
        },
        PrepareKeyframe {
            parent: Option<u64>,
        },
        CommitPreparedKeyframe(Option<Vec<(u32, [u8; 32])>>),
        SnapshotNonDestructive,
        Encoders,
        SetEncoders(Box<EncodersPair>),
        DiskStats,
        DiskSnapshot {
            store_path: Option<PathBuf>,
        },
        ExportDisk {
            path: PathBuf,
        },
        ImportDisk {
            path: PathBuf,
            spill_dir: Option<PathBuf>,
        },
        StageRestoreDisk {
            snap: Option<Box<crate::disk::DiskSnapshot>>,
            pages: PageSource,
            spill_dir: Option<PathBuf>,
        },
        CommitStagedDisk,
        DiscardStagedDisk,
        SetDiskFaults(DiskFaultConfig),
        Checkpoint,
        RollbackCheckpoint {
            id: Option<CheckpointId>,
            vm_gen: u64,
            disk_cp: Option<u64>,
        },
        HasCheckpoints,
        CanReleaseCheckpoint {
            id: CheckpointId,
            vm_gen: u64,
            parked: bool,
        },
        ReleaseCheckpoint {
            id: Option<CheckpointId>,
            vm_gen: u64,
            disk_cp: Option<u64>,
            parked: bool,
        },
        CanRewind {
            id: Option<CheckpointId>,
            vm_gen: u64,
            disk_cp: Option<u64>,
        },
        Rewind {
            id: Option<CheckpointId>,
            vm_gen: u64,
            disk_cp: Option<u64>,
            schedule: Option<rewind_trace::schedule::Schedule>,
            disk_faults: Option<DiskFaultConfig>,
        },
        SetBranch {
            schedule: rewind_trace::schedule::Schedule,
            disk_faults: Option<DiskFaultConfig>,
        },
        RamHash,
        Crash,
        DropMachine,
        Interrupt {
            slice_id: u64,
        },
        Shutdown,
    }

    #[derive(Serialize, Deserialize)]
    pub(super) enum WireResp {
        Meta(std::result::Result<NodeMeta, String>),
        RestoredInPlace(std::result::Result<(NodeMeta, usize), String>),
        Slice(Box<std::result::Result<SliceReply, String>>),
        DeliverRx(std::result::Result<(bool, NodeMeta), String>),
        DeliverVsock(std::result::Result<NodeMeta, String>),
        Keyframe(Box<std::result::Result<Option<(IpcKeyframe, bool)>, String>>),
        NeededHashes(std::result::Result<Vec<[u8; 32]>, String>),
        PreparedKeyframe(Box<std::result::Result<Option<IpcPreparedKeyframe>, String>>),
        NonDestructive(Box<std::result::Result<(IpcKeyframe, MemPages, NodeEncoders), String>>),
        Encoders(Box<NodeEncoders>),
        DiskStats(Option<crate::disk::DiskStats>),
        DiskSnapshot(Box<std::result::Result<Option<DiskSnapshotPayload>, String>>),
        Framebuffer(Box<std::result::Result<Option<FramebufferFrame>, String>>),
        Coverage(Box<std::result::Result<Option<Vec<u8>>, String>>),
        CoverageWritten(std::result::Result<(), String>),
        Checkpointed(std::result::Result<(Option<CheckpointId>, Option<u64>), String>),
        Released(std::result::Result<bool, String>),
        Rewound(std::result::Result<(Option<NodeMeta>, usize), String>),
        RamHash(Option<[u8; 32]>),
        Unit,
        ResultUnit(std::result::Result<(), String>),
        ResultBool(std::result::Result<bool, String>),
        Crashed(std::result::Result<(u64, Option<crate::disk::PowerLossOutcome>), String>),
    }

    const FRAME_MAGIC: [u8; 4] = *b"RWW1";
    const WORKER_ACTIVE_ENV: &str = "REWIND_CLUSTER_WORKER_ACTIVE";

    fn write_frame<W: Write, T: Serialize>(w: &mut W, msg: &T) -> Result<()> {
        let bytes = bincode::serialize(msg).context("serializing cluster worker IPC message")?;
        let len = u32::try_from(bytes.len()).context("cluster worker IPC message exceeds 4 GiB")?;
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
            Err(e) => return Err(e).context("reading cluster worker IPC header"),
        }
        if hdr[..4] != FRAME_MAGIC {
            bail!(
                "invalid cluster worker IPC magic {:?} (worker binary did not run `cluster _worker`)",
                &hdr[..4]
            );
        }
        let len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf)
            .context("reading cluster worker IPC payload")?;
        let msg = bincode::deserialize(&buf).context("deserializing cluster worker IPC message")?;
        Ok(Some(msg))
    }

    /// Per-node child process owning one HVF [`Machine`] on macOS.
    pub(super) struct NodeWorker {
        name: String,
        stdin: Mutex<BufWriter<ChildStdin>>,
        resp_rx: Receiver<WorkerResp>,
        next_slice_id: std::sync::atomic::AtomicU64,
        reader_handle: Option<JoinHandle<()>>,
        child: Option<Child>,
    }

    impl NodeWorker {
        pub(super) fn spawn(idx: usize, name: String) -> Result<NodeWorker> {
            if std::env::var_os(WORKER_ACTIVE_ENV).is_some() {
                bail!(
                    "refusing to recursively spawn macOS HVF cluster worker for node {name}: \
                     the spawned binary ignored `cluster _worker` (dispatch \
                     `rewind_vmm::cluster::run_process_worker_stdio()` or set \
                     `REWIND_CLUSTER_WORKER_BIN` to the `rewind` executable)"
                );
            }
            let exe = match std::env::var_os("REWIND_CLUSTER_WORKER_BIN") {
                Some(p) if !p.is_empty() => PathBuf::from(p),
                _ => std::env::current_exe().context("locating current rewind executable")?,
            };
            let mut child = Command::new(&exe)
                .args(["cluster", "_worker"])
                .env(WORKER_ACTIVE_ENV, "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .with_context(|| {
                    format!(
                        "spawning macOS HVF worker process ({}) for cluster node {name}",
                        exe.display()
                    )
                })?;
            let child_stdin = child
                .stdin
                .take()
                .context("capturing cluster worker stdin")?;
            let child_stdout = child
                .stdout
                .take()
                .context("capturing cluster worker stdout")?;

            let (resp_tx, resp_rx) = mpsc::sync_channel::<WorkerResp>(1);
            let reader_name = format!("rewind-node-{idx}-rx");
            let reader_handle = std::thread::Builder::new()
                .name(reader_name)
                .spawn(move || {
                    let mut r = BufReader::new(child_stdout);
                    loop {
                        match read_frame::<_, WireResp>(&mut r) {
                            Ok(Some(wire)) => {
                                let resp = match wire {
                                    WireResp::Meta(r) => {
                                        WorkerResp::Meta(r.map_err(|e| anyhow!(e)))
                                    }
                                    WireResp::RestoredInPlace(r) => {
                                        WorkerResp::RestoredInPlace(r.map_err(|e| anyhow!(e)))
                                    }
                                    WireResp::Slice(r) => {
                                        WorkerResp::Slice(Box::new((*r).map_err(|e| anyhow!(e))))
                                    }
                                    WireResp::DeliverRx(r) => {
                                        WorkerResp::DeliverRx(r.map_err(|e| anyhow!(e)))
                                    }
                                    WireResp::DeliverVsock(r) => {
                                        WorkerResp::DeliverVsock(r.map_err(|e| anyhow!(e)))
                                    }
                                    WireResp::Keyframe(r) => WorkerResp::Keyframe(Box::new(
                                        (*r).map(|opt| opt.map(|(kf, c)| (kf.unpack(), c)))
                                            .map_err(|e| anyhow!(e)),
                                    )),
                                    WireResp::NeededHashes(r) => {
                                        WorkerResp::NeededHashes(r.map_err(|e| anyhow!(e)))
                                    }
                                    WireResp::PreparedKeyframe(r) => WorkerResp::PreparedKeyframe(
                                        Box::new(
                                            (*r).map(|opt| opt.map(IpcPreparedKeyframe::unpack))
                                                .map_err(|e| anyhow!(e)),
                                        ),
                                    ),
                                    WireResp::NonDestructive(r) => WorkerResp::NonDestructive(
                                        Box::new(
                                            (*r).map(|(kf, pages, enc)| (kf.unpack(), pages, enc))
                                                .map_err(|e| anyhow!(e)),
                                        ),
                                    ),
                                    WireResp::Encoders(e) => WorkerResp::Encoders(e),
                                    WireResp::DiskStats(s) => WorkerResp::DiskStats(s),
                                    WireResp::DiskSnapshot(r) => WorkerResp::DiskSnapshot(
                                        Box::new((*r).map_err(|e| anyhow!(e))),
                                    ),
                                    WireResp::Framebuffer(r) => WorkerResp::Framebuffer(Box::new(
                                        (*r).map_err(|e| anyhow!(e)),
                                    )),
                                    WireResp::Coverage(r) => WorkerResp::Coverage(Box::new(
                                        (*r).map_err(|e| anyhow!(e)),
                                    )),
                                    WireResp::CoverageWritten(r) => {
                                        WorkerResp::CoverageWritten(r.map_err(|e| anyhow!(e)))
                                    }
                                    WireResp::Checkpointed(r) => {
                                        WorkerResp::Checkpointed(r.map_err(|e| anyhow!(e)))
                                    }
                                    WireResp::Released(r) => {
                                        WorkerResp::Released(r.map_err(|e| anyhow!(e)))
                                    }
                                    WireResp::Rewound(r) => {
                                        WorkerResp::Rewound(r.map_err(|e| anyhow!(e)))
                                    }
                                    WireResp::RamHash(h) => WorkerResp::RamHash(h),
                                    WireResp::Unit => WorkerResp::Unit,
                                    WireResp::ResultUnit(r) => {
                                        WorkerResp::ResultUnit(r.map_err(|e| anyhow!(e)))
                                    }
                                    WireResp::ResultBool(r) => {
                                        WorkerResp::ResultBool(r.map_err(|e| anyhow!(e)))
                                    }
                                    WireResp::Crashed(r) => {
                                        WorkerResp::Crashed(r.map_err(|e| anyhow!(e)))
                                    }
                                };
                                if resp_tx.send(resp).is_err() {
                                    break;
                                }
                            }
                            Ok(None) => break,
                            Err(e) => {
                                let _ = resp_tx.send(WorkerResp::Meta(Err(e)));
                                break;
                            }
                        }
                    }
                })
                .with_context(|| format!("spawning IPC reader thread for cluster node {name}"))?;

            Ok(NodeWorker {
                name,
                stdin: Mutex::new(BufWriter::new(child_stdin)),
                resp_rx,
                next_slice_id: std::sync::atomic::AtomicU64::new(1),
                reader_handle: Some(reader_handle),
                child: Some(child),
            })
        }

        pub(super) fn next_slice_id(&self) -> u64 {
            self.next_slice_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        }

        pub(super) fn send(&self, req: WorkerReq) -> Result<()> {
            let wire = match req {
                WorkerReq::Boot {
                    config,
                    dirty_log,
                    initial_local,
                    vm_gen,
                } => WireReq::Boot {
                    config,
                    dirty_log,
                    initial_local,
                    vm_gen,
                },
                WorkerReq::Restore {
                    config,
                    chain,
                    pages,
                    trace,
                    dirty_log,
                    idle,
                    net_rx_pending,
                    vm_gen,
                } => WireReq::Restore {
                    config,
                    chain: chain.into_iter().map(IpcKeyframe::pack).collect(),
                    pages,
                    trace,
                    dirty_log,
                    idle,
                    net_rx_pending,
                    vm_gen,
                },
                WorkerReq::NeededInPlaceHashes { chain } => WireReq::NeededInPlaceHashes {
                    chain: chain.into_iter().map(IpcKeyframe::pack).collect(),
                },
                WorkerReq::StageRestoreInPlace {
                    chain,
                    pages,
                    trace,
                    schedule,
                    idle,
                    net_rx_pending,
                } => WireReq::StageRestoreInPlace {
                    chain: chain.into_iter().map(IpcKeyframe::pack).collect(),
                    pages,
                    trace,
                    schedule,
                    idle,
                    net_rx_pending,
                },
                WorkerReq::CommitStagedRestoreInPlace => WireReq::CommitStagedRestoreInPlace,
                WorkerReq::DiscardStagedRestoreInPlace => WireReq::DiscardStagedRestoreInPlace,
                WorkerReq::RollbackInPlace => WireReq::RollbackInPlace,
                WorkerReq::ClearInPlaceRollback => WireReq::ClearInPlaceRollback,
                WorkerReq::RunSlice {
                    slice_id,
                    horizon_local,
                    horizon_cluster_ns,
                    max_steps,
                    step_base,
                    allow_idle_skip,
                    wants_trace_records,
                    watch_probe_hashes,
                } => WireReq::RunSlice {
                    slice_id,
                    horizon_local,
                    horizon_cluster_ns,
                    max_steps,
                    step_base,
                    allow_idle_skip,
                    wants_trace_records,
                    watch_probe_hashes,
                },
                WorkerReq::DeliverRx { frame } => WireReq::DeliverRx { frame },
                WorkerReq::DeliverVsock { conn_id, resp } => {
                    WireReq::DeliverVsock { conn_id, resp }
                }
                WorkerReq::AdvanceIdleTo { target_local } => {
                    WireReq::AdvanceIdleTo { target_local }
                }
                WorkerReq::SendInput { data } => WireReq::SendInput { data },
                WorkerReq::SendHid { events } => WireReq::SendHid { events },
                WorkerReq::ReadFramebuffer => WireReq::ReadFramebuffer,
                WorkerReq::ReadCoverage => WireReq::ReadCoverage,
                WorkerReq::ReadSyscallCoverage => WireReq::ReadSyscallCoverage,
                WorkerReq::ClearSyscallCoverage => WireReq::ClearSyscallCoverage,
                WorkerReq::WriteCoverage { offset, bytes } => {
                    WireReq::WriteCoverage { offset, bytes }
                }
                WorkerReq::KeyframeDirect { parent, store_path } => {
                    WireReq::KeyframeDirect { parent, store_path }
                }
                WorkerReq::PrepareKeyframe { parent } => WireReq::PrepareKeyframe { parent },
                WorkerReq::CommitPreparedKeyframe(p) => WireReq::CommitPreparedKeyframe(p),
                WorkerReq::SnapshotNonDestructive => WireReq::SnapshotNonDestructive,
                WorkerReq::Encoders => WireReq::Encoders,
                WorkerReq::SetEncoders(p) => WireReq::SetEncoders(p),
                WorkerReq::DiskStats => WireReq::DiskStats,
                WorkerReq::DiskSnapshot { store_path } => WireReq::DiskSnapshot { store_path },
                WorkerReq::ExportDisk { path } => WireReq::ExportDisk { path },
                WorkerReq::ImportDisk { path, spill_dir } => {
                    WireReq::ImportDisk { path, spill_dir }
                }
                WorkerReq::StageRestoreDisk {
                    snap,
                    pages,
                    spill_dir,
                } => WireReq::StageRestoreDisk {
                    snap,
                    pages,
                    spill_dir,
                },
                WorkerReq::CommitStagedDisk => WireReq::CommitStagedDisk,
                WorkerReq::DiscardStagedDisk => WireReq::DiscardStagedDisk,
                WorkerReq::SetDiskFaults(f) => WireReq::SetDiskFaults(f),
                WorkerReq::Checkpoint => WireReq::Checkpoint,
                WorkerReq::RollbackCheckpoint {
                    id,
                    vm_gen,
                    disk_cp,
                } => WireReq::RollbackCheckpoint {
                    id,
                    vm_gen,
                    disk_cp,
                },
                WorkerReq::HasCheckpoints => WireReq::HasCheckpoints,
                WorkerReq::CanReleaseCheckpoint { id, vm_gen, parked } => {
                    WireReq::CanReleaseCheckpoint { id, vm_gen, parked }
                }
                WorkerReq::ReleaseCheckpoint {
                    id,
                    vm_gen,
                    disk_cp,
                    parked,
                } => WireReq::ReleaseCheckpoint {
                    id,
                    vm_gen,
                    disk_cp,
                    parked,
                },
                WorkerReq::CanRewind {
                    id,
                    vm_gen,
                    disk_cp,
                } => WireReq::CanRewind {
                    id,
                    vm_gen,
                    disk_cp,
                },
                WorkerReq::Rewind {
                    id,
                    vm_gen,
                    disk_cp,
                    schedule,
                    disk_faults,
                } => WireReq::Rewind {
                    id,
                    vm_gen,
                    disk_cp,
                    schedule,
                    disk_faults,
                },
                WorkerReq::SetBranch {
                    schedule,
                    disk_faults,
                } => WireReq::SetBranch {
                    schedule,
                    disk_faults,
                },
                WorkerReq::RamHash => WireReq::RamHash,
                WorkerReq::Crash => WireReq::Crash,
                WorkerReq::DropMachine => WireReq::DropMachine,
            };
            let mut stdin = self
                .stdin
                .lock()
                .map_err(|_| anyhow!("cluster worker stdin lock poisoned for {}", self.name))?;
            write_frame(&mut *stdin, &wire).with_context(|| {
                format!("sending request to HVF worker process for node {}", self.name)
            })
        }

        pub(super) fn recv(&self) -> Result<WorkerResp> {
            self.resp_rx.recv().map_err(|_| {
                anyhow!(
                    "HVF worker process for node {} exited or disconnected unexpectedly",
                    self.name
                )
            })
        }

        pub(super) fn try_recv(&self) -> std::result::Result<WorkerResp, TryRecvError> {
            self.resp_rx.try_recv()
        }

        pub(super) fn recv_timeout(
            &self,
            timeout: Duration,
        ) -> std::result::Result<WorkerResp, RecvTimeoutError> {
            self.resp_rx.recv_timeout(timeout)
        }

        pub(super) fn interrupt(&self, slice_id: u64) {
            if let Ok(mut stdin) = self.stdin.lock() {
                let _ = write_frame(&mut *stdin, &WireReq::Interrupt { slice_id });
            }
        }

        #[cfg(test)]
        pub(super) fn mock_for_test(
            name: &str,
            mut handler: impl FnMut(WireReq) -> Option<WorkerResp> + Send + 'static,
        ) -> NodeWorker {
            let mut child = Command::new("/bin/cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn /bin/cat for mock macOS worker");
            let stdin = child.stdin.take().expect("piped stdin");
            let stdout = child.stdout.take().expect("piped stdout");
            let (resp_tx, resp_rx) = mpsc::sync_channel::<WorkerResp>(1);
            let reader_handle = std::thread::spawn(move || {
                let mut reader = BufReader::new(stdout);
                while let Ok(Some(req)) = read_frame::<_, WireReq>(&mut reader) {
                    if matches!(req, WireReq::Shutdown) {
                        break;
                    }
                    if let Some(resp) = handler(req) {
                        if resp_tx.send(resp).is_err() {
                            break;
                        }
                    } else {
                        break;
                    }
                }
            });
            NodeWorker {
                name: name.to_string(),
                stdin: Mutex::new(BufWriter::new(stdin)),
                resp_rx,
                next_slice_id: std::sync::atomic::AtomicU64::new(1),
                reader_handle: Some(reader_handle),
                child: Some(child),
            }
        }

        #[cfg(test)]
        pub(super) fn mock_dead_for_test(name: &str) -> NodeWorker {
            let mut child = Command::new("/usr/bin/true")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn /usr/bin/true for dead mock worker");
            let stdin = child.stdin.take().expect("piped stdin");
            let _ = child.wait();
            let (_tx, resp_rx) = mpsc::sync_channel::<WorkerResp>(1);
            drop(_tx);
            NodeWorker {
                name: name.to_string(),
                stdin: Mutex::new(BufWriter::new(stdin)),
                resp_rx,
                next_slice_id: std::sync::atomic::AtomicU64::new(1),
                reader_handle: None,
                child: Some(child),
            }
        }
    }

    impl Drop for NodeWorker {
        fn drop(&mut self) {
            if let Ok(mut stdin) = self.stdin.lock() {
                let _ = write_frame(&mut *stdin, &WireReq::Shutdown);
            }
            if let Some(mut child) = self.child.take() {
                let deadline = Instant::now() + Duration::from_millis(500);
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) if Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        _ => {
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                    }
                }
            }
            if let Some(h) = self.reader_handle.take() {
                let _ = h.join();
            }
        }
    }

    pub(super) fn run_stdio() -> Result<()> {
        let shared_intr: Arc<Mutex<SliceInterruptState>> =
            Arc::new(Mutex::new(SliceInterruptState::default()));
        let intr_reader = shared_intr.clone();
        let (req_tx, req_rx) = mpsc::sync_channel::<WireReq>(1);

        let reader = std::thread::spawn(move || {
            let mut stdin = BufReader::new(std::io::stdin().lock());
            while let Ok(Some(req)) = read_frame::<_, WireReq>(&mut stdin) {
                if let WireReq::Interrupt { slice_id } = req {
                    if let Ok(mut g) = intr_reader.lock() {
                        g.request_interrupt(slice_id);
                    }
                    continue;
                }
                let is_shutdown = matches!(req, WireReq::Shutdown);
                if req_tx.send(req).is_err() || is_shutdown {
                    break;
                }
            }
        });

        let mut stdout = BufWriter::new(std::io::stdout().lock());
        let mut machine: Option<Machine> = None;
        let mut vm_live = false;
        let mut current_vm_gen: u64 = 0;
        let mut disk: Option<Arc<Mutex<crate::disk::VirtualDisk>>> = None;
        let mut disk_checkpoints: BTreeMap<u64, DiskCheckpoint> = BTreeMap::new();
        let mut next_disk_cp_id: u64 = 0;
        let mut staged_disk: Option<StagedWorkerDisk> = None;
        let mut staged_in_place: Option<StagedWorkerInPlace> = None;
        let mut in_place_rollback: Option<crate::checkpoint::InPlaceRollback> = None;
        let mut store_cache = WorkerStoreCache::default();

        while let Ok(req) = req_rx.recv() {
            let resp = match req {
                WireReq::Boot {
                    config,
                    dirty_log,
                    initial_local,
                    vm_gen,
                } => {
                    // Destroy any previous VM before creating a new one (HVF 1-VM limit).
                    // Checkpointed VMs are parked as separate child processes on LiveNode.
                    if let Ok(mut g) = shared_intr.lock() {
                        g.set_interrupter(None);
                    }
                    drop(machine.take());
                    vm_live = false;
                    let res = (|| -> Result<NodeMeta> {
                        if disk.is_none()
                            && (config.disk_mib.is_some() || config.disk_image.is_some())
                            && let Some(d) = crate::disk::VirtualDisk::from_config(
                                config.disk_mib,
                                config.disk_image.as_deref(),
                                config.disk_image_hash,
                                config.disk_dir.as_deref(),
                            )?
                        {
                            disk = Some(Arc::new(Mutex::new(d)));
                        }
                        let boot_cfg = strip_disk_config(&config);
                        let mut m = Machine::boot(&boot_cfg, dirty_log)?;
                        if let Some(d) = &disk {
                            m.set_disk(d.clone());
                        }
                        m.set_cluster_mode(true);
                        if initial_local > 0 {
                            m.set_initial_now(initial_local)?;
                        }
                        let meta = NodeMeta::from_machine(&m);
                        if let Ok(mut g) = shared_intr.lock() {
                            g.set_interrupter(Some(m.interrupter()));
                        }
                        machine = Some(m);
                        vm_live = true;
                        current_vm_gen = vm_gen;
                        Ok(meta)
                    })();
                    WireResp::Meta(res.map_err(|e| format!("{e:#}")))
                }
                WireReq::Restore {
                    config,
                    chain,
                    pages,
                    trace,
                    dirty_log,
                    idle,
                    net_rx_pending,
                    vm_gen,
                } => {
                    let chain: Vec<Keyframe> =
                        chain.into_iter().map(IpcKeyframe::unpack).collect();
                    let res = worker_restore_full(
                        &mut machine,
                        &mut vm_live,
                        &shared_intr,
                        &mut store_cache,
                        &config,
                        &chain,
                        pages,
                        &trace,
                        dirty_log,
                        idle,
                        net_rx_pending,
                    );
                    if res.is_ok() {
                        current_vm_gen = vm_gen;
                    }
                    WireResp::Meta(res.map_err(|e| format!("{e:#}")))
                }
                WireReq::NeededInPlaceHashes { chain } => {
                    let chain: Vec<Keyframe> =
                        chain.into_iter().map(IpcKeyframe::unpack).collect();
                    let res = match if vm_live { machine.as_mut() } else { None } {
                        Some(m) => {
                            let chain_refs: Vec<&Keyframe> = chain.iter().collect();
                            m.needed_in_place_hashes(&chain_refs)
                        }
                        None => Err(anyhow!("worker has no live machine for in-place restore")),
                    };
                    WireResp::NeededHashes(res.map_err(|e| format!("{e:#}")))
                }
                WireReq::StageRestoreInPlace {
                    chain,
                    pages,
                    trace,
                    schedule,
                    idle,
                    net_rx_pending,
                } => {
                    let chain: Vec<Keyframe> =
                        chain.into_iter().map(IpcKeyframe::unpack).collect();
                    in_place_rollback = None;
                    let res = if vm_live {
                        worker_stage_restore_in_place(
                            &mut machine,
                            &mut store_cache,
                            &chain,
                            pages,
                            &trace,
                            schedule,
                            idle,
                            net_rx_pending,
                        )
                    } else {
                        Err(anyhow!("worker has no live machine for in-place restore"))
                    };
                    match res {
                        Ok(staged) => {
                            staged_in_place = Some(staged);
                            WireResp::ResultUnit(Ok(()))
                        }
                        Err(e) => {
                            staged_in_place = None;
                            WireResp::ResultUnit(Err(format!("{e:#}")))
                        }
                    }
                }
                WireReq::CommitStagedRestoreInPlace => {
                    let res = if vm_live {
                        worker_commit_staged_restore_in_place(
                            &mut machine,
                            staged_in_place.take(),
                            &mut in_place_rollback,
                        )
                    } else {
                        staged_in_place = None;
                        Err(anyhow!("worker has no live machine to commit in-place restore"))
                    };
                    WireResp::RestoredInPlace(res.map_err(|e| format!("{e:#}")))
                }
                WireReq::DiscardStagedRestoreInPlace => {
                    staged_in_place = None;
                    in_place_rollback = None;
                    WireResp::Unit
                }
                WireReq::RollbackInPlace => {
                    if let Some(rb) = in_place_rollback.take()
                        && vm_live
                        && let Some(m) = machine.as_mut()
                    {
                        m.rollback_in_place(rb);
                    }
                    WireResp::Unit
                }
                WireReq::ClearInPlaceRollback => {
                    in_place_rollback = None;
                    WireResp::Unit
                }
                WireReq::RunSlice {
                    slice_id,
                    horizon_local,
                    horizon_cluster_ns,
                    max_steps,
                    step_base,
                    allow_idle_skip,
                    wants_trace_records,
                    watch_probe_hashes,
                } => {
                    let res = match if vm_live { machine.as_mut() } else { None } {
                        Some(m) => {
                            let mut obs = BufferingObserver {
                                step_base,
                                wants_trace_records,
                                events: SliceEvents::default(),
                            };
                            let should_run = shared_intr
                                .lock()
                                .map(|mut g| g.enter_slice(slice_id))
                                .unwrap_or(true);
                            let run_res = if should_run {
                                let res = m.set_coverage_now(horizon_cluster_ns).and_then(|()| {
                                    m.run_cluster_slice(
                                        horizon_local,
                                        max_steps,
                                        allow_idle_skip,
                                        &mut obs,
                                    )
                                });
                                if let Ok(mut g) = shared_intr.lock() {
                                    g.leave_slice(slice_id);
                                }
                                res
                            } else {
                                Ok(Outcome::Interrupted)
                            };
                            run_res.and_then(|outcome| {
                                let outcome = SliceOutcome::from_outcome(outcome)?;
                                let tx_frames = m.take_tx_frames();
                                let vsock_requests = m.take_vsock_requests();
                                let vsock_closed = m.take_vsock_closed_conns();
                                let meta = NodeMeta::from_machine(m);
                                let probe_hits = m.probe_hits_by_hash(&watch_probe_hashes);
                                Ok(SliceReply {
                                    outcome,
                                    meta,
                                    events: obs.events,
                                    tx_frames,
                                    vsock_requests,
                                    vsock_closed,
                                    probe_hits,
                                })
                            })
                        }
                        None => Err(anyhow!("worker has no live Machine for RunSlice")),
                    };
                    WireResp::Slice(Box::new(res.map_err(|e| format!("{e:#}"))))
                }
                WireReq::DeliverRx { frame } => {
                    let res = match if vm_live { machine.as_mut() } else { None } {
                        Some(m) => m
                            .deliver_rx_frame(&frame)
                            .map(|ok| (ok, NodeMeta::from_machine(m))),
                        None => Err(anyhow!("worker has no live Machine for DeliverRx")),
                    };
                    WireResp::DeliverRx(res.map_err(|e| format!("{e:#}")))
                }
                WireReq::DeliverVsock { conn_id, resp } => {
                    let res = match if vm_live { machine.as_mut() } else { None } {
                        Some(m) => m
                            .deliver_vsock_response(conn_id, resp)
                            .map(|()| NodeMeta::from_machine(m)),
                        None => Err(anyhow!("worker has no live Machine for DeliverVsock")),
                    };
                    WireResp::DeliverVsock(res.map_err(|e| format!("{e:#}")))
                }
                WireReq::AdvanceIdleTo { target_local } => {
                    let res = match if vm_live { machine.as_mut() } else { None } {
                        Some(m) => m
                            .advance_idle_to(target_local)
                            .map(|()| NodeMeta::from_machine(m)),
                        None => Err(anyhow!("worker has no live Machine for AdvanceIdleTo")),
                    };
                    WireResp::Meta(res.map_err(|e| format!("{e:#}")))
                }
                WireReq::SendInput { data } => {
                    let res = match if vm_live { machine.as_mut() } else { None } {
                        Some(m) => m
                            .send_console_input(&data)
                            .map(|()| NodeMeta::from_machine(m)),
                        None => Err(anyhow!("worker has no live Machine for SendInput")),
                    };
                    WireResp::Meta(res.map_err(|e| format!("{e:#}")))
                }
                WireReq::SendHid { events } => {
                    let res = match if vm_live { machine.as_mut() } else { None } {
                        Some(m) => m
                            .send_hid_events(&events)
                            .map(|()| NodeMeta::from_machine(m)),
                        None => Err(anyhow!("worker has no live Machine for SendHid")),
                    };
                    WireResp::Meta(res.map_err(|e| format!("{e:#}")))
                }
                WireReq::ReadFramebuffer => {
                    let res = match if vm_live { machine.as_ref() } else { None } {
                        Some(m) => m.read_framebuffer(),
                        None => Ok(None),
                    };
                    WireResp::Framebuffer(Box::new(res.map_err(|e| format!("{e:#}"))))
                }
                WireReq::ReadCoverage => {
                    let res = match if vm_live { machine.as_ref() } else { None } {
                        Some(m) => m.read_coverage_region(),
                        None => Ok(None),
                    };
                    WireResp::Coverage(Box::new(res.map_err(|e| format!("{e:#}"))))
                }
                WireReq::ReadSyscallCoverage => {
                    let res = match if vm_live { machine.as_ref() } else { None } {
                        Some(m) => m.read_syscall_coverage_raw(),
                        None => Ok(None),
                    };
                    WireResp::Coverage(Box::new(res.map_err(|e| format!("{e:#}"))))
                }
                WireReq::ClearSyscallCoverage => {
                    let res = match if vm_live { machine.as_mut() } else { None } {
                        Some(m) => m.clear_syscall_coverage(),
                        None => Ok(()),
                    };
                    WireResp::CoverageWritten(res.map_err(|e| format!("{e:#}")))
                }
                WireReq::WriteCoverage { offset, bytes } => {
                    let res = match if vm_live { machine.as_mut() } else { None } {
                        Some(m) => m.write_coverage_region(offset, &bytes),
                        None => Ok(()),
                    };
                    WireResp::CoverageWritten(res.map_err(|e| format!("{e:#}")))
                }
                WireReq::KeyframeDirect { parent, store_path } => {
                    let res = match if vm_live { machine.as_mut() } else { None } {
                        Some(m) => store_cache.open(&store_path).and_then(|store| {
                            let mut sp = StoreMutPages(store);
                            let kf = m.keyframe(&mut sp, parent)?;
                            sp.0.sync()?;
                            Ok(Some((IpcKeyframe::pack(kf), m.can_restore_in_place())))
                        }),
                        None => Ok(None),
                    };
                    WireResp::Keyframe(Box::new(res.map_err(|e| format!("{e:#}"))))
                }
                WireReq::PrepareKeyframe { parent } => {
                    let res = match if vm_live { machine.as_mut() } else { None } {
                        Some(m) => m
                            .prepare_keyframe(parent)
                            .map(|pkf| Some(IpcPreparedKeyframe::pack(pkf))),
                        None => Ok(None),
                    };
                    WireResp::PreparedKeyframe(Box::new(res.map_err(|e| format!("{e:#}"))))
                }
                WireReq::CommitPreparedKeyframe(origin_pages) => {
                    let can_restore = if vm_live
                        && let Some(m) = machine.as_mut()
                    {
                        m.commit_prepared_keyframe(origin_pages);
                        m.can_restore_in_place()
                    } else {
                        false
                    };
                    WireResp::ResultBool(Ok(can_restore))
                }
                WireReq::SnapshotNonDestructive => {
                    let res = match if vm_live { machine.as_mut() } else { None } {
                        Some(m) => {
                            let enc = m.encoders();
                            let mut mem_pages = MemPages::default();
                            m.snapshot_non_destructive(&mut mem_pages)
                                .map(|kf| (IpcKeyframe::pack(kf), mem_pages, Some(enc)))
                        }
                        None => Err(anyhow!("node is currently crashed")),
                    };
                    WireResp::NonDestructive(Box::new(res.map_err(|e| format!("{e:#}"))))
                }
                WireReq::Encoders => {
                    let enc = if vm_live {
                        machine.as_ref().map(Machine::encoders)
                    } else {
                        None
                    };
                    WireResp::Encoders(Box::new(enc))
                }
                WireReq::SetEncoders(pair) => {
                    let (io, switches) = *pair;
                    if vm_live
                        && let Some(m) = machine.as_mut()
                    {
                        m.set_encoders(io, switches);
                    }
                    WireResp::Unit
                }
                WireReq::DiskStats => {
                    let s = disk
                        .as_ref()
                        .and_then(|d| d.lock().ok().map(|g| g.stats()));
                    WireResp::DiskStats(s)
                }
                WireReq::DiskSnapshot { store_path } => {
                    let res = worker_snapshot_disk(&disk, store_path.as_deref(), &mut store_cache)
                        .map_err(|e| format!("{e:#}"));
                    WireResp::DiskSnapshot(Box::new(res))
                }
                WireReq::ExportDisk { path } => {
                    let res = worker_export_disk(&disk, &path).map_err(|e| format!("{e:#}"));
                    WireResp::ResultBool(res)
                }
                WireReq::ImportDisk { path, spill_dir } => {
                    let res = crate::disk::VirtualDisk::import_transfer_file(
                        &path,
                        spill_dir.as_deref(),
                    )
                    .map(|imported| {
                        let d = Arc::new(Mutex::new(imported));
                        if vm_live
                            && let Some(m) = machine.as_mut()
                        {
                            m.set_disk(d.clone());
                        }
                        disk = Some(d);
                    })
                    .map_err(|e| format!("{e:#}"));
                    WireResp::ResultUnit(res)
                }
                WireReq::StageRestoreDisk {
                    snap,
                    pages,
                    spill_dir,
                } => {
                    let res = worker_stage_disk(
                        &disk,
                        &mut store_cache,
                        snap.map(|b| *b),
                        pages,
                        spill_dir.as_deref(),
                    )
                    .map(|s| {
                        staged_disk = Some(s);
                    })
                    .map_err(|e| format!("{e:#}"));
                    WireResp::ResultUnit(res)
                }
                WireReq::CommitStagedDisk => {
                    if let Some(s) = staged_disk.take() {
                        if vm_live {
                            worker_commit_staged_disk(&mut disk, &mut machine, s);
                        } else {
                            let mut no_machine = None;
                            worker_commit_staged_disk(&mut disk, &mut no_machine, s);
                        }
                    }
                    // Release invalidated disk checkpoints so old unlinked overlay
                    // generations and their file descriptors are reclaimed (#1201).
                    disk_checkpoints.clear();
                    WireResp::Unit
                }
                WireReq::DiscardStagedDisk => {
                    staged_disk = None;
                    WireResp::Unit
                }
                WireReq::SetDiskFaults(faults) => {
                    let res = match &disk {
                        Some(d) => d
                            .lock()
                            .map_err(|_| "virtual disk lock poisoned".to_string())
                            .map(|mut g| g.set_faults(faults)),
                        None => Err("node does not have a virtual disk attached".to_string()),
                    };
                    WireResp::ResultUnit(res)
                }
                WireReq::Checkpoint => {
                    let res = (|| -> Result<(Option<CheckpointId>, Option<u64>)> {
                        let cp_id = if vm_live
                            && let Some(m) = machine.as_mut()
                        {
                            Some(m.checkpoint()?)
                        } else {
                            None
                        };
                        let dcp = match &disk {
                            Some(d) => match d.lock() {
                                Ok(mut g) => Some(g.checkpoint()),
                                Err(_) => {
                                    if let Some(id) = cp_id
                                        && let Some(m) = machine.as_mut()
                                    {
                                        let _ = m.rollback_leaf_checkpoint(id);
                                    }
                                    bail!("virtual disk lock poisoned during checkpoint");
                                }
                            },
                            None => None,
                        };
                        let disk_cp_id = if let Some(dcp) = dcp {
                            let id = next_disk_cp_id;
                            next_disk_cp_id += 1;
                            disk_checkpoints.insert(id, dcp);
                            Some(id)
                        } else {
                            None
                        };
                        Ok((cp_id, disk_cp_id))
                    })()
                    .map_err(|e| format!("{e:#}"));
                    WireResp::Checkpointed(res)
                }
                WireReq::RollbackCheckpoint {
                    id,
                    vm_gen,
                    disk_cp,
                } => {
                    if let Some(cp_id) = id
                        && vm_live
                        && current_vm_gen == vm_gen
                        && let Some(m) = machine.as_mut()
                    {
                        let _ = m.rollback_leaf_checkpoint(cp_id);
                    }
                    if let Some(dcp_id) = disk_cp {
                        disk_checkpoints.remove(&dcp_id);
                    }
                    WireResp::Unit
                }
                WireReq::HasCheckpoints => {
                    let has_cps = machine.as_ref().is_some_and(Machine::has_checkpoints)
                        || !disk_checkpoints.is_empty();
                    WireResp::ResultBool(Ok(has_cps))
                }
                WireReq::CanReleaseCheckpoint { id, vm_gen, parked } => {
                    let res = if current_vm_gen == vm_gen
                        && let Some(m) = machine.as_ref()
                    {
                        if parked || !vm_live {
                            m.can_release_parked_checkpoint(id).map(|()| true)
                        } else {
                            m.can_release_checkpoint(id).map(|()| true)
                        }
                    } else {
                        Ok(false)
                    };
                    WireResp::Released(res.map_err(|e| format!("{e:#}")))
                }
                WireReq::ReleaseCheckpoint {
                    id,
                    vm_gen,
                    disk_cp,
                    parked,
                } => {
                    let res = (|| -> Result<bool> {
                        if let Some(cp_id) = id
                            && current_vm_gen == vm_gen
                            && let Some(m) = machine.as_mut()
                        {
                            if parked || !vm_live {
                                m.release_parked_checkpoint(cp_id)?;
                                if !vm_live && !m.has_checkpoints() {
                                    drop(machine.take());
                                }
                            } else {
                                m.release_checkpoint(cp_id)?;
                            }
                        }
                        if let Some(dcp_id) = disk_cp {
                            disk_checkpoints.remove(&dcp_id);
                        }
                        Ok(machine.as_ref().is_some_and(Machine::has_checkpoints)
                            || !disk_checkpoints.is_empty())
                    })()
                    .map_err(|e| format!("{e:#}"));
                    WireResp::Released(res)
                }
                WireReq::CanRewind {
                    id,
                    vm_gen,
                    disk_cp,
                } => {
                    let res = (|| -> Result<()> {
                        if let Some(dcp_id) = disk_cp {
                            let d = disk.as_ref().context(
                                "cannot rewind macOS node disk: no virtual disk attached",
                            )?;
                            if d.is_poisoned() {
                                bail!("cannot rewind macOS node disk: virtual disk lock poisoned");
                            }
                            if !disk_checkpoints.contains_key(&dcp_id) {
                                bail!(
                                    "cannot rewind macOS node disk: unknown or released disk checkpoint {dcp_id}"
                                );
                            }
                        }
                        if let Some(cp_id) = id {
                            if current_vm_gen != vm_gen {
                                bail!(
                                    "cannot rewind macOS node: worker holds vm_gen {current_vm_gen}, expected {vm_gen}"
                                );
                            }
                            let m = machine.as_ref().with_context(|| {
                                format!(
                                    "cannot rewind macOS node: VM for vm_gen {vm_gen} no longer live"
                                )
                            })?;
                            m.can_rewind(cp_id)?;
                        }
                        Ok(())
                    })()
                    .map_err(|e| format!("{e:#}"));
                    WireResp::ResultUnit(res)
                }
                WireReq::Rewind {
                    id,
                    vm_gen,
                    disk_cp,
                    schedule,
                    disk_faults,
                } => {
                    let res = (|| -> Result<(Option<NodeMeta>, usize)> {
                        // Validate all preconditions BEFORE mutating disk or VM (#1350).
                        if let Some(dcp_id) = disk_cp {
                            let d = disk.as_ref().context(
                                "cannot rewind macOS node disk: no virtual disk attached",
                            )?;
                            if d.is_poisoned() {
                                bail!("cannot rewind macOS node disk: virtual disk lock poisoned");
                            }
                            if !disk_checkpoints.contains_key(&dcp_id) {
                                bail!(
                                    "cannot rewind macOS node disk: unknown or released disk checkpoint {dcp_id}"
                                );
                            }
                        }
                        if let Some(cp_id) = id {
                            if current_vm_gen != vm_gen {
                                bail!(
                                    "cannot rewind macOS node: worker holds vm_gen {current_vm_gen}, expected {vm_gen}"
                                );
                            }
                            let m = machine.as_ref().with_context(|| {
                                format!(
                                    "cannot rewind macOS node: VM for vm_gen {vm_gen} no longer live"
                                )
                            })?;
                            m.can_rewind(cp_id)?;
                        }

                        // Rewind VM BEFORE disk so a fallible VM rewind never
                        // leaves disk rewound under the previous VM state.
                        let out = match id {
                            Some(cp_id) => {
                                let m = machine.as_mut().expect("validated machine above");
                                let rewritten = m.rewind_local(cp_id)?;
                                if let Some(d) = &disk {
                                    m.set_disk(d.clone());
                                }
                                if let Some(sched) = schedule {
                                    m.set_schedule(sched);
                                }
                                vm_live = true;
                                if let Ok(mut g) = shared_intr.lock() {
                                    g.set_interrupter(Some(m.interrupter()));
                                }
                                (Some(NodeMeta::from_machine(m)), rewritten)
                            }
                            None => {
                                if let Ok(mut g) = shared_intr.lock() {
                                    g.set_interrupter(None);
                                }
                                vm_live = false;
                                if machine.as_ref().is_some_and(|m| !m.has_checkpoints()) {
                                    drop(machine.take());
                                }
                                (None, 0)
                            }
                        };

                        if let Some(dcp_id) = disk_cp
                            && let Some(dcp) = disk_checkpoints.get(&dcp_id)
                            && let Some(d) = &disk
                            && let Ok(mut g) = d.lock()
                        {
                            g.rewind(dcp);
                            if let Some(df) = disk_faults {
                                g.set_faults(df);
                            }
                        } else if let Some(df) = disk_faults
                            && let Some(d) = &disk
                            && let Ok(mut g) = d.lock()
                        {
                            g.set_faults(df);
                        }
                        Ok(out)
                    })()
                    .map_err(|e| format!("{e:#}"));
                    WireResp::Rewound(res)
                }
                WireReq::SetBranch {
                    schedule,
                    disk_faults,
                } => {
                    if vm_live
                        && let Some(m) = machine.as_mut()
                    {
                        m.set_schedule(schedule);
                    }
                    if let Some(df) = disk_faults
                        && let Some(d) = &disk
                        && let Ok(mut g) = d.lock()
                    {
                        g.set_faults(df);
                    }
                    WireResp::Unit
                }
                WireReq::RamHash => {
                    let h = if vm_live {
                        machine.as_ref().map(Machine::ram_hash)
                    } else {
                        None
                    };
                    WireResp::RamHash(h)
                }
                WireReq::Crash => {
                    let res = (|| -> Result<(u64, Option<crate::disk::PowerLossOutcome>)> {
                        let power_loss = if let Some(d) = &disk {
                            let mut g = d
                                .lock()
                                .map_err(|_| anyhow!("virtual disk lock poisoned during crash"))?;
                            Some(g.on_power_loss_detail()?)
                        } else {
                            None
                        };
                        if let Ok(mut g) = shared_intr.lock() {
                            g.set_interrupter(None);
                        }
                        let steps = if vm_live {
                            vm_live = false;
                            match machine.as_ref() {
                                Some(m) => {
                                    let s = m.step();
                                    if !m.has_checkpoints() {
                                        drop(machine.take());
                                    }
                                    s
                                }
                                None => 0,
                            }
                        } else {
                            0
                        };
                        Ok((steps, power_loss))
                    })();
                    WireResp::Crashed(res.map_err(|e| format!("{e:#}")))
                }
                WireReq::DropMachine => {
                    if let Ok(mut g) = shared_intr.lock() {
                        g.set_interrupter(None);
                    }
                    drop(machine.take());
                    vm_live = false;
                    WireResp::Unit
                }
                WireReq::Interrupt { .. } => continue,
                WireReq::Shutdown => {
                    if let Ok(mut g) = shared_intr.lock() {
                        g.set_interrupter(None);
                    }
                    drop(machine.take());
                    break;
                }
            };
            if write_frame(&mut stdout, &resp).is_err() {
                break;
            }
        }
        drop(machine.take());
        let _ = reader.join();
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn read_frame_rejects_non_protocol_stdout() {
            let mut garbage: &[u8] = b"=== Rewind Exploration Baseline ===\n";
            let err = read_frame::<_, WireResp>(&mut garbage)
                .err()
                .expect("non-protocol stdout must be rejected");
            assert!(
                err.to_string().contains("invalid cluster worker IPC magic"),
                "unexpected error: {err}"
            );
        }

        #[test]
        fn write_and_read_frame_roundtrip() {
            let mut buf = Vec::new();
            write_frame(&mut buf, &WireResp::Crashed(Ok((42, None)))).unwrap();
            let mut slice = buf.as_slice();
            match read_frame::<_, WireResp>(&mut slice).unwrap() {
                Some(WireResp::Crashed(Ok((42, None)))) => {}
                _ => panic!("unexpected frame variant"),
            }
        }

        #[test]
        fn spawn_refuses_recursive_worker_fork_bomb() {
            // SAFETY: unit test scoped to verifying the recursion guard; restored immediately.
            unsafe {
                std::env::set_var(WORKER_ACTIVE_ENV, "1");
            }
            let res = NodeWorker::spawn(0, "n1".into());
            // SAFETY: unit test restores `WORKER_ACTIVE_ENV` immediately after `spawn` returns.
            unsafe {
                std::env::remove_var(WORKER_ACTIVE_ENV);
            }
            let err = res.err().expect("must refuse recursive spawn");
            assert!(
                err.to_string().contains("refusing to recursively spawn"),
                "unexpected error: {err}"
            );
        }
    }
}

#[cfg(target_os = "macos")]
use proc_worker::NodeWorker;

/// Runs a single cluster node's VM inside a dedicated child worker process
/// communicating over stdin/stdout (used on macOS Hypervisor.framework where
/// each OS process may hold at most one VM).
#[cfg(target_os = "macos")]
pub fn run_process_worker_stdio() -> Result<()> {
    proc_worker::run_stdio()
}

/// Where a node's [`Machine`] lives: inline on the calling thread (sequential
/// mode or 1-node cluster) or pinned to a dedicated [`NodeWorker`] thread.
enum NodeBackend {
    Local(Option<Box<Machine>>),
    Worker(NodeWorker),
}

/// Handle to an in-RAM whole-cluster checkpoint created by [`Cluster::checkpoint`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClusterCheckpointId(u64);

/// Summary returned by [`Cluster::rewind`] and [`Cluster::rewind_with_branch`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RewindStats {
    /// Total guest 4 KiB pages rewritten across all nodes.
    pub pages_rewritten: usize,
    /// Number of live nodes rewound in place.
    pub nodes_rewound: usize,
}

fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// One node's part of a branch that starts at its step `at_step`: its
/// schedule from there on, its RNG reseeded the step after when the seed
/// changes, and its disk's faults.
struct NodeBranch {
    schedule: rewind_trace::schedule::Schedule,
    disk_faults: Option<DiskFaultConfig>,
    base_seed: u64,
}

impl NodeBranch {
    fn new(b: &BranchConfig, idx: usize, at_step: u64, base_seed: u64) -> NodeBranch {
        let node_seed = mix64(b.seed ^ (idx as u64).wrapping_add(1));
        let node_sched = if b.schedule == 0 {
            0
        } else {
            mix64(b.schedule ^ ((idx as u64 + 1).wrapping_mul(0x517c_c1b7_2722_0a95))).max(1)
        };
        let mut schedule = rewind_trace::schedule::Schedule {
            seed: node_sched,
            window: at_step..u64::MAX,
            stall_max: rewind_trace::schedule::StallMax::default(),
            earlier: Vec::new(),
            reseeds: Vec::new(),
        };
        if node_seed != base_seed {
            schedule.reseeds.push(rewind_trace::schedule::Reseed {
                step: at_step.saturating_add(1),
                seed: node_seed,
            });
        }
        let disk_faults = b.disk_faults.map(|mut df| {
            df.seed = mix64(
                df.seed ^ b.seed ^ ((idx as u64 + 1).wrapping_mul(0x2545_f491_4f6c_dd1d)),
            );
            df
        });
        NodeBranch {
            schedule,
            disk_faults,
            base_seed: node_seed,
        }
    }
}

struct NodeCheckpointState {
    machine_cp: Option<CheckpointId>,
    /// Monotonic VM-instance generation that owns `machine_cp` (and
    /// `worker_disk_cp` on macOS). Never rewound so sibling reboots with the
    /// same `boot_count` always remain distinct owners (#1348).
    vm_gen: u64,
    local_disk_cp: Option<DiskCheckpoint>,
    worker_disk_cp: Option<u64>,
    meta: Option<NodeMeta>,
    cluster_ns: u64,
    boot_cluster_ns: u64,
    local_base_ns: u64,
    clock_drift_ppm: i32,
    boot_count: u32,
    step_base: u64,
    exited: bool,
    paused: bool,
    reset_switches_next: bool,
    reset_io_next: bool,
    last_stop: Option<Stop>,
    pending_rx: VecDeque<InFlightFrame>,
    pending_vsock_responses: VecDeque<(u64, Vec<u8>)>,
    coverage_carry: Option<Box<Coverage>>,
    base_seed: u64,
    active_schedule: rewind_trace::schedule::Schedule,
}

struct ClusterCheckpoint {
    switch_config: NetSwitchConfig,
    switch: NetSwitchState,
    dynamic_faults: Vec<(u64, FaultKind)>,
    switch_coverage: Option<crate::net::NetSwitchCoverage>,
    cluster_ns: u64,
    cluster_step: u64,
    nodes: Vec<NodeCheckpointState>,
    /// True once Phase 2 commit of `release_checkpoint` has begun. Rewinds
    /// reject releasing checkpoints, and retries skip already-cleared nodes.
    releasing: bool,
}

/// Live runtime state of one node in the cluster.
/// Per-node generation metadata passed to [`Cluster::visit_node_coverage_raw`].
#[derive(Clone, Copy, Debug)]
pub struct NodeCoverageMeta {
    pub node_idx: usize,
    pub vm_gen: u64,
    pub carry_gen: u64,
    pub syscall_clear_gen: u64,
}

struct LiveNode {
    #[cfg(target_os = "macos")]
    node_idx: usize,
    cfg: ClusterNodeConfig,
    backend: NodeBackend,
    /// Monotonic VM-instance generation of the active machine/worker (#1348).
    vm_gen: u64,
    /// Next VM-instance generation to allocate on reboot/restore; never rewound.
    next_vm_gen: u64,
    /// Checkpointed inline VMs keyed by `vm_gen`, parked across
    /// `crash()` / `restart()` / `rewind()` so [`Cluster::rewind`] restores
    /// each VM instance in place without a cold reboot.
    parked_machines: BTreeMap<u64, Box<Machine>>,
    /// Checkpointed macOS child worker processes keyed by `vm_gen`, kept alive
    /// across restarts so each process obeys HVF's 1-VM-per-process limit while
    /// preserving earlier checkpointed VMs and their disk checkpoints (#1349).
    #[cfg(target_os = "macos")]
    parked_workers: BTreeMap<u64, NodeWorker>,
    /// Persistent disk owned inline for `NodeBackend::Local` (for `Worker`, the
    /// worker thread/process owns the disk directly across reboots).
    disk: Option<Arc<Mutex<crate::disk::VirtualDisk>>>,
    /// Disk checkpoints transferred out of a Linux worker on `TakeMachine` so
    /// earlier `worker_disk_cp` IDs remain rewindable after handoff (#1023).
    disk_checkpoints: BTreeMap<u64, DiskCheckpoint>,
    meta: Option<NodeMeta>,
    /// Cluster virtual time this node has reached.
    cluster_ns: u64,
    /// Cluster virtual time at which the current boot started (anchor for
    /// path-independent clock drift conversion).
    boot_cluster_ns: u64,
    /// Local clock value at `boot_cluster_ns` (after skew).
    local_base_ns: u64,
    /// Effective clock rate drift (ppm); starts at `cfg.clock_drift_ppm` and
    /// may be updated dynamically via `FaultKind::SetClockDrift`.
    clock_drift_ppm: i32,
    /// Number of times this node has booted (1 = initial boot).
    boot_count: u32,
    /// Total steps accumulated in prior boots before a crash/restart.
    step_base: u64,
    /// Whether this node's VM exited cleanly or faulted (distinct from nemesis crash).
    exited: bool,
    /// Whether this node's vCPU is frozen via `FaultKind::Pause`.
    paused: bool,
    /// Whether the next emitted `switches` batch / `io_records` record for this
    /// node must carry `FLAG_RESET` (set after a reboot so multi-boot traces
    /// reset their dictionary cleanly).
    reset_switches_next: bool,
    reset_io_next: bool,
    last_stop: Option<Stop>,
    /// Frames that arrived while the guest RX ring was full, before setup, or while paused.
    pending_rx: VecDeque<InFlightFrame>,
    /// Deferred `virtio-vsock` control responses queued while this node is paused.
    pending_vsock_responses: VecDeque<(u64, Vec<u8>)>,
    /// Coverage of the node's earlier boots: a crash takes the node's RAM,
    /// coverage region included, so its counts are kept here and added to
    /// what the next boot counts.
    coverage_carry: Option<Box<Coverage>>,
    /// Monotonic generation incremented whenever `coverage_carry` is replaced
    /// or mutated (`crash`, `restart` carry seeding, `rewind`, `restore`,
    /// trace reset), so samplers refold carried coverage even for syscall-only
    /// VMs without a coverage region (#3026).
    carry_gen: u64,
    /// Monotonic generation incremented whenever the live guest syscall
    /// coverage table is cleared in place, so samplers reset their sampled slot
    /// bitsets even within the same `vm_gen` (#3025).
    syscall_clear_gen: u64,
    /// Active schedule currently applied to this node's live VM (initially
    /// `cfg.config.schedule`, updated on `branch_in_place` / `rewind_with_branch`
    /// and reset to `cfg.config.schedule` on reboot).
    active_schedule: rewind_trace::schedule::Schedule,
}

/// Pure, path-independent conversion from cluster virtual time to local virtual
/// time relative to a per-boot anchor `(boot_cluster_ns, local_base_ns, drift_ppm)`.
fn anchor_cluster_to_local_ns(
    boot_cluster_ns: u64,
    local_base_ns: u64,
    clock_drift_ppm: i32,
    cluster_ns: u64,
) -> u64 {
    let elapsed_c = cluster_ns.saturating_sub(boot_cluster_ns);
    let rate = (1_000_000i128 + i128::from(clock_drift_ppm)).max(1) as u128;
    let elapsed_l = (u128::from(elapsed_c) * rate / 1_000_000u128) as u64;
    local_base_ns.saturating_add(elapsed_l)
}

/// Pure, path-independent conversion from local virtual time to cluster virtual
/// time relative to a per-boot anchor.
fn anchor_local_to_cluster_ns(
    boot_cluster_ns: u64,
    local_base_ns: u64,
    clock_drift_ppm: i32,
    local_ns: u64,
) -> u64 {
    let elapsed_l = local_ns.saturating_sub(local_base_ns);
    let rate = (1_000_000i128 + i128::from(clock_drift_ppm)).max(1) as u128;
    let elapsed_c = (u128::from(elapsed_l) * 1_000_000u128 / rate) as u64;
    boot_cluster_ns.saturating_add(elapsed_c)
}

/// Pure, path-independent conversion of an armed local timer deadline to
/// cluster virtual time, rounded up so a timer never fires before
/// `local_now >= deadline_local`.
fn anchor_local_deadline_to_cluster_ns(
    boot_cluster_ns: u64,
    local_base_ns: u64,
    clock_drift_ppm: i32,
    deadline_local: u64,
) -> u64 {
    let elapsed_l = deadline_local.saturating_sub(local_base_ns);
    let rate = (1_000_000i128 + i128::from(clock_drift_ppm)).max(1) as u128;
    let elapsed_c = (u128::from(elapsed_l) * 1_000_000u128).div_ceil(rate) as u64;
    boot_cluster_ns.saturating_add(elapsed_c)
}

impl LiveNode {
    fn alloc_vm_gen(&mut self) -> u64 {
        let g = self.next_vm_gen;
        self.next_vm_gen += 1;
        g
    }

    fn cluster_to_local_ns(&self, cluster_ns: u64) -> u64 {
        anchor_cluster_to_local_ns(
            self.boot_cluster_ns,
            self.local_base_ns,
            self.clock_drift_ppm,
            cluster_ns,
        )
    }

    fn local_to_cluster_ns(&self, local_ns: u64) -> u64 {
        anchor_local_to_cluster_ns(
            self.boot_cluster_ns,
            self.local_base_ns,
            self.clock_drift_ppm,
            local_ns,
        )
    }

    fn local_deadline_to_cluster_ns(&self, deadline_local: u64) -> u64 {
        anchor_local_deadline_to_cluster_ns(
            self.boot_cluster_ns,
            self.local_base_ns,
            self.clock_drift_ppm,
            deadline_local,
        )
    }

    /// Current total steps across all boots of this node.
    fn total_steps(&self) -> u64 {
        self.step_base + self.meta.as_ref().map_or(0, |m| m.step)
    }

    /// Current local virtual clock of this node.
    fn local_now(&self) -> u64 {
        self.meta.as_ref().map_or(self.local_base_ns, |m| m.now)
    }

    fn timer_deadline(&self) -> Option<u64> {
        self.meta.as_ref()?.timer_deadline
    }

    /// Next armed local timer deadline converted to cluster virtual time.
    fn next_timer_cluster_ns(&self) -> Option<u64> {
        if self.paused {
            return None;
        }
        let deadline_local = self.timer_deadline()?;
        Some(
            self.local_deadline_to_cluster_ns(deadline_local)
                .max(self.cluster_ns),
        )
    }

    fn is_runnable(&self) -> bool {
        !self.exited
            && !self.paused
            && self
                .meta
                .as_ref()
                .is_some_and(|m| !m.is_idle && m.stopped.is_none())
    }

    fn is_alive(&self) -> bool {
        !self.exited && self.meta.as_ref().is_some_and(|m| m.stopped.is_none())
    }

    fn deliver_rx_frame(&mut self, frame: &[u8]) -> Result<bool> {
        match &mut self.backend {
            NodeBackend::Local(opt) => {
                let Some(m) = opt.as_mut() else {
                    return Ok(false);
                };
                let ok = m.deliver_rx_frame(frame)?;
                self.meta = Some(NodeMeta::from_machine(m));
                Ok(ok)
            }
            NodeBackend::Worker(w) => {
                if self.meta.is_none() {
                    return Ok(false);
                }
                w.send(WorkerReq::DeliverRx {
                    frame: frame.to_vec(),
                })?;
                match w.recv()? {
                    WorkerResp::DeliverRx(res) => {
                        let (ok, meta) = res?;
                        self.meta = Some(meta);
                        Ok(ok)
                    }
                    _ => bail!("unexpected response to DeliverRx from node {}", self.cfg.name),
                }
            }
        }
    }

    fn deliver_vsock_response(&mut self, conn_id: u64, resp: Vec<u8>) -> Result<()> {
        match &mut self.backend {
            NodeBackend::Local(opt) => {
                let Some(m) = opt.as_mut() else {
                    return Ok(());
                };
                m.deliver_vsock_response(conn_id, resp)?;
                self.meta = Some(NodeMeta::from_machine(m));
                Ok(())
            }
            NodeBackend::Worker(w) => {
                if self.meta.is_none() {
                    return Ok(());
                }
                w.send(WorkerReq::DeliverVsock { conn_id, resp })?;
                match w.recv()? {
                    WorkerResp::DeliverVsock(res) => {
                        self.meta = Some(res?);
                        Ok(())
                    }
                    _ => bail!(
                        "unexpected response to DeliverVsock from node {}",
                        self.cfg.name
                    ),
                }
            }
        }
    }

    fn send_input(&mut self, data: Vec<u8>) -> Result<()> {
        match &mut self.backend {
            NodeBackend::Local(opt) => {
                if let Some(m) = opt.as_mut() {
                    m.send_console_input(&data)?;
                    self.meta = Some(NodeMeta::from_machine(m));
                }
                Ok(())
            }
            NodeBackend::Worker(w) => {
                if self.meta.is_none() {
                    return Ok(());
                }
                w.send(WorkerReq::SendInput { data })?;
                match w.recv()? {
                    WorkerResp::Meta(res) => {
                        self.meta = Some(res?);
                        Ok(())
                    }
                    _ => bail!(
                        "unexpected response to SendInput from node {}",
                        self.cfg.name
                    ),
                }
            }
        }
    }

    fn send_hid(&mut self, events: Vec<HidEvent>) -> Result<()> {
        match &mut self.backend {
            NodeBackend::Local(opt) => {
                if let Some(m) = opt.as_mut() {
                    m.send_hid_events(&events)?;
                    self.meta = Some(NodeMeta::from_machine(m));
                }
                Ok(())
            }
            NodeBackend::Worker(w) => {
                if self.meta.is_none() {
                    return Ok(());
                }
                w.send(WorkerReq::SendHid { events })?;
                match w.recv()? {
                    WorkerResp::Meta(res) => {
                        self.meta = Some(res?);
                        Ok(())
                    }
                    _ => bail!(
                        "unexpected response to SendHid from node {}",
                        self.cfg.name
                    ),
                }
            }
        }
    }

    fn advance_idle_to(&mut self, target_local: u64) -> Result<()> {
        match &mut self.backend {
            NodeBackend::Local(opt) => {
                if let Some(m) = opt.as_mut() {
                    m.advance_idle_to(target_local)?;
                    self.meta = Some(NodeMeta::from_machine(m));
                }
                Ok(())
            }
            NodeBackend::Worker(w) => {
                if self.meta.is_none() {
                    return Ok(());
                }
                w.send(WorkerReq::AdvanceIdleTo { target_local })?;
                match w.recv()? {
                    WorkerResp::Meta(res) => {
                        self.meta = Some(res?);
                        Ok(())
                    }
                    _ => bail!(
                        "unexpected response to AdvanceIdleTo from node {}",
                        self.cfg.name
                    ),
                }
            }
        }
    }

    fn encoders(&self) -> NodeEncoders {
        match &self.backend {
            NodeBackend::Local(opt) => opt.as_deref().map(Machine::encoders),
            NodeBackend::Worker(w) => {
                self.meta.as_ref()?;
                if w.send(WorkerReq::Encoders).is_err() {
                    return None;
                }
                match w.recv() {
                    Ok(WorkerResp::Encoders(e)) => *e,
                    _ => None,
                }
            }
        }
    }

    fn set_encoders(
        &mut self,
        io: Option<rewind_trace::io_records::Encoder>,
        switches: Option<rewind_trace::switches::Encoder>,
    ) {
        match &mut self.backend {
            NodeBackend::Local(opt) => {
                if let Some(m) = opt.as_deref_mut() {
                    m.set_encoders(io, switches);
                }
            }
            NodeBackend::Worker(w) => {
                if self.meta.is_some()
                    && w.send(WorkerReq::SetEncoders(Box::new((io, switches))))
                        .is_ok()
                {
                    let _ = w.recv();
                }
            }
        }
    }

    fn crash(&mut self) -> Result<Option<crate::disk::PowerLossOutcome>> {
        let next_carry = self.coverage()?.map(Box::new);
        let (steps, power_loss) = match &mut self.backend {
            NodeBackend::Local(opt) => {
                let power_loss = if let Some(d) = &self.disk {
                    let mut g = d
                        .lock()
                        .map_err(|_| anyhow!("virtual disk lock poisoned on {}", self.cfg.name))?;
                    Some(g.on_power_loss_detail()?)
                } else {
                    None
                };
                let steps = match opt.take() {
                    Some(m) => {
                        let s = m.step();
                        if m.has_checkpoints() {
                            self.parked_machines.insert(self.vm_gen, m);
                        }
                        s
                    }
                    None => 0,
                };
                (steps, power_loss)
            }
            NodeBackend::Worker(w) => {
                w.send(WorkerReq::Crash)?;
                match w.recv()? {
                    WorkerResp::Crashed(res) => res?,
                    _ => bail!("unexpected response to Crash from node {}", self.cfg.name),
                }
            }
        };
        self.coverage_carry = next_carry;
        self.carry_gen = self.carry_gen.wrapping_add(1);
        self.step_base = self.step_base.saturating_add(steps).saturating_add(1);
        self.meta = None;
        self.paused = false;
        self.pending_rx.clear();
        self.pending_vsock_responses.clear();
        Ok(power_loss)
    }

    /// The node's coverage region's bytes, None when it has no live VM or
    /// no region.
    fn read_coverage_region(&self) -> Result<Option<Vec<u8>>> {
        match &self.backend {
            NodeBackend::Local(opt) => match opt.as_deref() {
                Some(m) => m.read_coverage_region(),
                None => Ok(None),
            },
            NodeBackend::Worker(w) => {
                if self.meta.is_none() {
                    return Ok(None);
                }
                w.send(WorkerReq::ReadCoverage)?;
                match w.recv()? {
                    WorkerResp::Coverage(res) => *res,
                    _ => bail!(
                        "unexpected response to ReadCoverage from node {}",
                        self.cfg.name
                    ),
                }
            }
        }
    }

    /// Writes into the node's coverage region; nothing when it has no live
    /// VM or no region.
    fn write_coverage_region(&mut self, offset: usize, bytes: &[u8]) -> Result<()> {
        if !self.cfg.config.coverage {
            return Ok(());
        }
        match &mut self.backend {
            NodeBackend::Local(opt) => match opt.as_deref_mut() {
                Some(m) => m.write_coverage_region(offset, bytes),
                None => Ok(()),
            },
            NodeBackend::Worker(w) => {
                if self.meta.is_none() {
                    return Ok(());
                }
                w.send(WorkerReq::WriteCoverage {
                    offset,
                    bytes: bytes.to_vec(),
                })?;
                match w.recv()? {
                    WorkerResp::CoverageWritten(res) => res,
                    _ => bail!(
                        "unexpected response to WriteCoverage from node {}",
                        self.cfg.name
                    ),
                }
            }
        }
    }

    /// The node's raw guest kernel syscall coverage table bytes, None when
    /// it has no live VM or the kernel does not publish one.
    fn read_syscall_coverage_raw(&self) -> Result<Option<Vec<u8>>> {
        match &self.backend {
            NodeBackend::Local(opt) => match opt.as_deref() {
                Some(m) => m.read_syscall_coverage_raw(),
                None => Ok(None),
            },
            NodeBackend::Worker(w) => {
                if self.meta.is_none() {
                    return Ok(None);
                }
                w.send(WorkerReq::ReadSyscallCoverage)?;
                match w.recv()? {
                    WorkerResp::Coverage(res) => *res,
                    _ => bail!(
                        "unexpected response to ReadSyscallCoverage from node {}",
                        self.cfg.name
                    ),
                }
            }
        }
    }

    /// Resets the node's guest kernel syscall coverage table in place.
    fn clear_syscall_coverage(&mut self) -> Result<()> {
        let res = match &mut self.backend {
            NodeBackend::Local(opt) => match opt.as_deref_mut() {
                Some(m) => m.clear_syscall_coverage(),
                None => Ok(()),
            },
            NodeBackend::Worker(w) => {
                if self.meta.is_none() {
                    return Ok(());
                }
                w.send(WorkerReq::ClearSyscallCoverage)?;
                match w.recv()? {
                    WorkerResp::CoverageWritten(res) => res,
                    _ => bail!(
                        "unexpected response to ClearSyscallCoverage from node {}",
                        self.cfg.name
                    ),
                }
            }
        };
        res?;
        self.syscall_clear_gen = self.syscall_clear_gen.wrapping_add(1);
        Ok(())
    }

    /// The node's coverage for its current live boot only, without absorbing
    /// carried coverage from earlier crashed boots.
    fn live_coverage(&self) -> Result<Option<Coverage>> {
        let region = self.read_coverage_region()?;
        let syscalls = self.read_syscall_coverage_raw()?;
        Ok(Coverage::parse_with_syscalls(
            region.as_deref(),
            syscalls.as_deref(),
        ))
    }

    /// The node's coverage over all its boots: its region now, with what
    /// earlier boots counted before a crash took their RAM. Slice horizons are
    /// stamped into `HDR_NOW_NS` in cluster virtual time directly before each
    /// slice so later clock steps or drift changes never rewrite historical
    /// event timestamps.
    fn coverage(&self) -> Result<Option<Coverage>> {
        let now = self.live_coverage()?;
        Ok(match (now, &self.coverage_carry) {
            (Some(mut now), Some(carry)) => {
                now.absorb(carry);
                Some(now)
            }
            (Some(now), None) => Some(now),
            (None, carry) => carry.as_deref().cloned(),
        })
    }

    /// Puts the node under a branch's schedule and disk faults from here on.
    fn set_branch(
        &mut self,
        schedule: rewind_trace::schedule::Schedule,
        disk_faults: Option<DiskFaultConfig>,
    ) -> Result<()> {
        match &mut self.backend {
            NodeBackend::Local(opt) => {
                if let Some(m) = opt.as_deref_mut() {
                    m.set_schedule(schedule.clone());
                }
                if let Some(df) = disk_faults
                    && let Some(d) = &self.disk
                    && let Ok(mut g) = d.lock()
                {
                    g.set_faults(df);
                }
                self.active_schedule = schedule;
                Ok(())
            }
            NodeBackend::Worker(w) => {
                w.send(WorkerReq::SetBranch {
                    schedule: schedule.clone(),
                    disk_faults,
                })?;
                match w.recv()? {
                    WorkerResp::Unit => {
                        self.active_schedule = schedule;
                        Ok(())
                    }
                    _ => bail!(
                        "unexpected response to SetBranch from node {}",
                        self.cfg.name
                    ),
                }
            }
        }
    }

    /// Writes BUGGIFY's settings into the node's coverage region.
    fn set_buggify(&mut self, cfg: &BuggifyConfig) -> Result<()> {
        self.write_coverage_region(crate::coverage::HDR_BUGGIFY_ENABLED, &cfg.encode())
    }

    fn disk_stats(&self) -> Result<Option<crate::disk::DiskStats>> {
        match &self.backend {
            NodeBackend::Local(_) => Ok(self
                .disk
                .as_ref()
                .and_then(|d| d.lock().ok().map(|g| g.stats()))),
            NodeBackend::Worker(w) => {
                w.send(WorkerReq::DiskStats)?;
                match w.recv()? {
                    WorkerResp::DiskStats(s) => Ok(s),
                    _ => bail!(
                        "unexpected response to DiskStats from node {}",
                        self.cfg.name
                    ),
                }
            }
        }
    }

    fn disk_snapshot(&self, pages: &mut dyn Pages) -> Result<Option<crate::disk::DiskSnapshot>> {
        match &self.backend {
            NodeBackend::Local(_) => {
                let Some(d) = self.disk.as_ref() else {
                    return Ok(None);
                };
                let g = d
                    .lock()
                    .map_err(|_| anyhow!("virtual disk lock poisoned on {}", self.cfg.name))?;
                Ok(Some(g.snapshot_to_pages(pages)?))
            }
            NodeBackend::Worker(w) => {
                let store_path = pages.store_path().map(Path::to_path_buf);
                w.send(WorkerReq::DiskSnapshot { store_path })?;
                match w.recv()? {
                    WorkerResp::DiskSnapshot(res) => match (*res)? {
                        None => Ok(None),
                        Some((snap, None)) => Ok(Some(snap)),
                        Some((mut snap, Some(mem))) => {
                            let mut remap: HashMap<[u8; 32], [u8; 32]> =
                                HashMap::with_capacity(mem.pages.len());
                            let mut batch_keys: Vec<[u8; 32]> = Vec::with_capacity(256);
                            let mut batch_slices: Vec<&[u8]> = Vec::with_capacity(256);
                            for (tmp_key, bytes) in &mem.pages {
                                batch_keys.push(*tmp_key);
                                batch_slices.push(bytes.as_slice());
                                if batch_keys.len() >= 256 {
                                    let real_hashes = pages.put_all(&batch_slices)?;
                                    for (tk, rh) in batch_keys.drain(..).zip(real_hashes) {
                                        remap.insert(tk, rh);
                                    }
                                    batch_slices.clear();
                                }
                            }
                            if !batch_keys.is_empty() {
                                let real_hashes = pages.put_all(&batch_slices)?;
                                for (tk, rh) in batch_keys.drain(..).zip(real_hashes) {
                                    remap.insert(tk, rh);
                                }
                            }
                            for (_, hash) in &mut snap.committed_hashes {
                                if *hash != crate::snapshot::ZERO_PAGE {
                                    *hash = *remap.get(hash).ok_or_else(|| {
                                        anyhow!("missing remapped committed disk page hash")
                                    })?;
                                }
                            }
                            for (_, _, hash) in &mut snap.dirty_hashes {
                                if *hash != crate::snapshot::ZERO_PAGE {
                                    *hash = *remap.get(hash).ok_or_else(|| {
                                        anyhow!("missing remapped dirty disk page hash")
                                    })?;
                                }
                            }
                            Ok(Some(snap))
                        }
                    },
                    _ => bail!(
                        "unexpected response to DiskSnapshot from node {}",
                        self.cfg.name
                    ),
                }
            }
        }
    }

    fn stage_disk_restore(
        &mut self,
        snap: Option<crate::disk::DiskSnapshot>,
        pages: &dyn Pages,
    ) -> Result<Option<StagedWorkerDisk>> {
        let spill_dir = self.cfg.config.disk_dir.clone();
        match &mut self.backend {
            NodeBackend::Local(_) => {
                let staged = match snap {
                    Some(s) => match &self.disk {
                        Some(d) => {
                            let g = d.lock().map_err(|_| {
                                anyhow!("virtual disk lock poisoned on {}", self.cfg.name)
                            })?;
                            StagedWorkerDisk::Apply(Box::new(g.stage_restore_from_pages(&s, pages)?))
                        }
                        None => {
                            let fresh = crate::disk::VirtualDisk::from_snapshot(
                                &s,
                                pages,
                                spill_dir.as_deref(),
                            )?;
                            StagedWorkerDisk::Replace(Arc::new(Mutex::new(fresh)))
                        }
                    },
                    None => StagedWorkerDisk::Clear,
                };
                Ok(Some(staged))
            }
            NodeBackend::Worker(w) => {
                let page_source = match &snap {
                    Some(s) => build_disk_page_source(s, pages)?,
                    None => PageSource::Inline(MemPages::default()),
                };
                w.send(WorkerReq::StageRestoreDisk {
                    snap: snap.map(Box::new),
                    pages: page_source,
                    spill_dir,
                })?;
                match w.recv()? {
                    WorkerResp::ResultUnit(res) => res.map(|()| None),
                    _ => bail!(
                        "unexpected response to StageRestoreDisk from node {}",
                        self.cfg.name
                    ),
                }
            }
        }
    }

    fn commit_staged_disk(&mut self, local_staged: Option<StagedWorkerDisk>) -> Result<()> {
        self.disk_checkpoints.clear();
        match &mut self.backend {
            NodeBackend::Local(opt) => {
                if let Some(staged) = local_staged {
                    match staged {
                        StagedWorkerDisk::Apply(s) => {
                            if let Some(d) = self.disk.as_ref() {
                                if let Ok(mut g) = d.lock() {
                                    g.apply_staged_restore(*s);
                                }
                                if let Some(m) = opt.as_mut() {
                                    m.set_disk(d.clone());
                                }
                            }
                        }
                        StagedWorkerDisk::Replace(d) => {
                            if let Some(m) = opt.as_mut() {
                                m.set_disk(d.clone());
                            }
                            self.disk = Some(d);
                        }
                        StagedWorkerDisk::Clear => {
                            if let Some(m) = opt.as_mut() {
                                m.clear_disk();
                            }
                            self.disk = None;
                        }
                    }
                }
                Ok(())
            }
            NodeBackend::Worker(w) => {
                w.send(WorkerReq::CommitStagedDisk)?;
                match w.recv()? {
                    WorkerResp::Unit => Ok(()),
                    _ => bail!(
                        "unexpected response to CommitStagedDisk from node {}",
                        self.cfg.name
                    ),
                }
            }
        }
    }

    fn discard_staged_disk(&mut self) {
        if let NodeBackend::Worker(w) = &self.backend
            && w.send(WorkerReq::DiscardStagedDisk).is_ok()
        {
            let _ = w.recv();
        }
    }

    fn restore_disk(
        &mut self,
        snap: Option<crate::disk::DiskSnapshot>,
        pages: &dyn Pages,
    ) -> Result<()> {
        let local_staged = self.stage_disk_restore(snap, pages)?;
        self.commit_staged_disk(local_staged)
    }

    fn boot_fresh(
        &mut self,
        cfg: Config,
        dirty_log: DirtyLog,
        boot_cluster_ns: u64,
        initial_local: u64,
        next_boot_count: u32,
    ) -> Result<()> {
        let booted_schedule = cfg.schedule.clone();
        let new_vm_gen = self.alloc_vm_gen();
        let meta = match &mut self.backend {
            NodeBackend::Local(opt) => {
                if self.disk.is_none()
                    && (cfg.disk_mib.is_some() || cfg.disk_image.is_some())
                    && let Some(d) = crate::disk::VirtualDisk::from_config(
                        cfg.disk_mib,
                        cfg.disk_image.as_deref(),
                        cfg.disk_image_hash,
                        cfg.disk_dir.as_deref(),
                    )?
                {
                    self.disk = Some(Arc::new(Mutex::new(d)));
                }
                let boot_cfg = strip_disk_config(&cfg);
                let mut m = Machine::boot(&boot_cfg, dirty_log).with_context(|| {
                    format!(
                        "restarting cluster node {} (boot {})",
                        self.cfg.name, next_boot_count
                    )
                })?;
                if let Some(d) = &self.disk {
                    m.set_disk(d.clone());
                }
                m.set_cluster_mode(true);
                if initial_local > 0 {
                    m.set_initial_now(initial_local)?;
                }
                let meta = NodeMeta::from_machine(&m);
                if let Some(prev) = opt.take()
                    && prev.has_checkpoints()
                {
                    self.parked_machines.insert(self.vm_gen, prev);
                }
                *opt = Some(Box::new(m));
                self.vm_gen = new_vm_gen;
                meta
            }
            NodeBackend::Worker(_) => {
                #[cfg(not(target_os = "macos"))]
                {
                    let NodeBackend::Worker(w) = &self.backend else {
                        unreachable!();
                    };
                    w.send(WorkerReq::Boot {
                        config: Box::new(cfg),
                        dirty_log,
                        initial_local,
                        vm_gen: new_vm_gen,
                    })?;
                    let meta = match w.recv()? {
                        WorkerResp::Meta(res) => res.with_context(|| {
                            format!(
                                "restarting cluster node {} (boot {})",
                                self.cfg.name, next_boot_count
                            )
                        })?,
                        _ => bail!("unexpected response to Boot from node {}", self.cfg.name),
                    };
                    self.vm_gen = new_vm_gen;
                    meta
                }
                #[cfg(target_os = "macos")]
                {
                    // On macOS HVF (1 VM/process), park the current child worker
                    // process when it still owns checkpoints and spawn a fresh
                    // child worker process for `new_vm_gen` (#1349).
                    let has_cps = {
                        let NodeBackend::Worker(w) = &self.backend else {
                            unreachable!();
                        };
                        w.send(WorkerReq::HasCheckpoints)?;
                        match w.recv()? {
                            WorkerResp::ResultBool(r) => r?,
                            _ => bail!(
                                "unexpected response to HasCheckpoints from node {}",
                                self.cfg.name
                            ),
                        }
                    };
                    if !has_cps {
                        let NodeBackend::Worker(w) = &self.backend else {
                            unreachable!();
                        };
                        w.send(WorkerReq::Boot {
                            config: Box::new(cfg),
                            dirty_log,
                            initial_local,
                            vm_gen: new_vm_gen,
                        })?;
                        let meta = match w.recv()? {
                            WorkerResp::Meta(res) => res.with_context(|| {
                                format!(
                                    "restarting cluster node {} (boot {})",
                                    self.cfg.name, next_boot_count
                                )
                            })?,
                            _ => bail!("unexpected response to Boot from node {}", self.cfg.name),
                        };
                        self.vm_gen = new_vm_gen;
                        meta
                    } else {
                        // Stage disk transfer + fresh child boot BEFORE parking
                        // the existing worker so any failure leaves live state intact.
                        let worker_has_disk = {
                            let NodeBackend::Worker(w) = &self.backend else {
                                unreachable!();
                            };
                            w.send(WorkerReq::DiskStats)?;
                            match w.recv()? {
                                WorkerResp::DiskStats(opt) => opt.is_some(),
                                _ => bail!(
                                    "unexpected response to DiskStats from node {}",
                                    self.cfg.name
                                ),
                            }
                        };
                        let xfer = if worker_has_disk {
                            let tmp =
                                TempDiskTransferFile::new(self.cfg.config.disk_dir.as_deref())?;
                            let NodeBackend::Worker(w) = &self.backend else {
                                unreachable!();
                            };
                            w.send(WorkerReq::ExportDisk {
                                path: tmp.0.clone(),
                            })?;
                            let exported = match w.recv()? {
                                WorkerResp::ResultBool(r) => r?,
                                _ => bail!(
                                    "unexpected response to ExportDisk from node {}",
                                    self.cfg.name
                                ),
                            };
                            if exported { Some(tmp) } else { None }
                        } else {
                            None
                        };

                        let new_worker =
                            NodeWorker::spawn(self.node_idx, self.cfg.name.clone())?;
                        if let Some(tmp) = xfer {
                            new_worker.send(WorkerReq::ImportDisk {
                                path: tmp.0.clone(),
                                spill_dir: self.cfg.config.disk_dir.clone(),
                            })?;
                            match new_worker.recv()? {
                                WorkerResp::ResultUnit(r) => r.with_context(|| {
                                    format!(
                                        "importing post-crash disk into restarted node {}",
                                        self.cfg.name
                                    )
                                })?,
                                _ => bail!(
                                    "unexpected response to ImportDisk from node {}",
                                    self.cfg.name
                                ),
                            }
                            drop(tmp);
                        }
                        new_worker.send(WorkerReq::Boot {
                            config: Box::new(cfg),
                            dirty_log,
                            initial_local,
                            vm_gen: new_vm_gen,
                        })?;
                        let meta = match new_worker.recv()? {
                            WorkerResp::Meta(res) => res.with_context(|| {
                                format!(
                                    "restarting cluster node {} (boot {})",
                                    self.cfg.name, next_boot_count
                                )
                            })?,
                            _ => bail!("unexpected response to Boot from node {}", self.cfg.name),
                        };
                        // Commit: swap in the new worker and park the old one.
                        let old_vm_gen = self.vm_gen;
                        let old_backend =
                            std::mem::replace(&mut self.backend, NodeBackend::Worker(new_worker));
                        let NodeBackend::Worker(old_worker) = old_backend else {
                            unreachable!();
                        };
                        self.parked_workers.insert(old_vm_gen, old_worker);
                        self.vm_gen = new_vm_gen;
                        meta
                    }
                }
            }
        };
        self.boot_count = next_boot_count;
        self.meta = Some(meta);
        self.cluster_ns = boot_cluster_ns;
        self.boot_cluster_ns = boot_cluster_ns;
        self.local_base_ns = initial_local;
        self.clock_drift_ppm = self.cfg.clock_drift_ppm;
        self.exited = false;
        self.paused = false;
        self.reset_switches_next = self.boot_count > 1;
        self.reset_io_next = self.boot_count > 1;
        self.active_schedule = booted_schedule;
        self.last_stop = None;
        self.pending_rx.clear();
        self.pending_vsock_responses.clear();
        // Seed carried probe sites into the freshly booted VM's coverage
        // region so subsequent guest increments cross cumulative AFL buckets
        // at their exact slice timestamps (#1358). Stage into a clone first
        // and commit `self.coverage_carry` only after the region write succeeds.
        if let Some(carry) = self.coverage_carry.as_deref()
            && let Some(mut region) = self.read_coverage_region()?
        {
            let mut next_carry = carry.clone();
            if crate::coverage::seed_probe_sites(&mut region, &mut next_carry) {
                let names_used = u32::from_le_bytes(
                    region[crate::coverage::HDR_NAMES_USED..crate::coverage::HDR_NAMES_USED + 4]
                        .try_into()
                        .expect("four bytes"),
                ) as usize;
                let sites_end = (crate::coverage::NAMES_OFFSET + names_used)
                    .min(crate::coverage::EVENTS_OFFSET);
                self.write_coverage_region(
                    crate::coverage::HDR_NAMES_USED,
                    &region[crate::coverage::HDR_NAMES_USED..crate::coverage::HDR_NAMES_USED + 4],
                )?;
                self.write_coverage_region(
                    crate::coverage::SITES_OFFSET,
                    &region[crate::coverage::SITES_OFFSET..sites_end],
                )?;
                self.coverage_carry = Some(Box::new(next_carry));
                self.carry_gen = self.carry_gen.wrapping_add(1);
            }
        }
        Ok(())
    }

    fn take_machine(&mut self, dirty_log: DirtyLog) -> Result<Machine> {
        #[cfg(not(target_os = "macos"))]
        let _ = dirty_log;
        let taken = match &mut self.backend {
            NodeBackend::Local(opt) => {
                self.parked_machines.clear();
                opt.take().map(|m| *m)
            }
            NodeBackend::Worker(w) => {
                #[cfg(not(target_os = "macos"))]
                {
                    w.send(WorkerReq::TakeMachine)?;
                    match w.recv()? {
                        WorkerResp::Machine(opt) => match opt {
                            Some(boxed) => {
                                let (m, cps) = *boxed;
                                self.disk = m.disk();
                                self.disk_checkpoints = cps;
                                Some(m)
                            }
                            None => None,
                        },
                        _ => bail!(
                            "unexpected response to TakeMachine from node {}",
                            self.cfg.name
                        ),
                    }
                }
                #[cfg(target_os = "macos")]
                {
                    if self.meta.is_none() {
                        None
                    } else {
                        // Only touch the spill directory if this worker actually
                        // owns a disk (#1017), and stage all fallible transfers
                        // BEFORE retiring the source worker (#865, #867).
                        w.send(WorkerReq::DiskStats)?;
                        let worker_has_disk = match w.recv()? {
                            WorkerResp::DiskStats(opt) => opt.is_some(),
                            _ => bail!(
                                "unexpected response to DiskStats from node {}",
                                self.cfg.name
                            ),
                        };
                        let imported_disk = if worker_has_disk {
                            let xfer =
                                TempDiskTransferFile::new(self.cfg.config.disk_dir.as_deref())?;
                            w.send(WorkerReq::ExportDisk {
                                path: xfer.0.clone(),
                            })?;
                            let has_disk = match w.recv()? {
                                WorkerResp::ResultBool(res) => res?,
                                _ => bail!(
                                    "unexpected response to ExportDisk from node {}",
                                    self.cfg.name
                                ),
                            };
                            let d = if has_disk {
                                Some(Arc::new(Mutex::new(
                                    crate::disk::VirtualDisk::import_transfer_file(
                                        &xfer.0,
                                        self.cfg.config.disk_dir.as_deref(),
                                    )?,
                                )))
                            } else {
                                None
                            };
                            drop(xfer);
                            d
                        } else {
                            None
                        };

                        w.send(WorkerReq::SnapshotNonDestructive)?;
                        let (kf, mem_pages, enc) = match w.recv()? {
                            WorkerResp::NonDestructive(res) => (*res)?,
                            _ => bail!(
                                "unexpected response to SnapshotNonDestructive from node {}",
                                self.cfg.name
                            ),
                        };
                        let mut cfg = strip_disk_config(&self.cfg.config);
                        cfg.schedule = self.active_schedule.clone();
                        if self.boot_count > 1 {
                            cfg.seed = reboot_seed(self.cfg.base_seed, self.boot_count);
                        }
                        let mut m = Machine::restore(&cfg, &[kf], &mem_pages, &[], dirty_log)?;
                        if let Some(arc) = imported_disk {
                            m.set_disk(arc.clone());
                            self.disk = Some(arc);
                        }
                        if let Some((io, switches)) = enc {
                            m.set_encoders(io, switches);
                        }
                        // Destination machine + disk materialized cleanly; now retire worker.
                        self.parked_workers.clear();
                        w.send(WorkerReq::Crash)?;
                        let _ = w.recv()?;
                        Some(m)
                    }
                }
            }
        };
        self.meta = None;
        taken.with_context(|| format!("node {} is crashed at this point", self.cfg.name))
    }

    fn set_disk_faults(&mut self, faults: DiskFaultConfig) -> Result<()> {
        match &mut self.backend {
            NodeBackend::Local(_) => {
                let disk = self.disk.as_ref().with_context(|| {
                    format!("node {} does not have a virtual disk attached", self.cfg.name)
                })?;
                let mut g = disk
                    .lock()
                    .map_err(|_| anyhow!("virtual disk lock poisoned"))?;
                g.set_faults(faults);
                Ok(())
            }
            NodeBackend::Worker(w) => {
                w.send(WorkerReq::SetDiskFaults(faults))?;
                match w.recv()? {
                    WorkerResp::ResultUnit(r) => r.with_context(|| {
                        format!("set_disk_faults on node {}", self.cfg.name)
                    }),
                    _ => bail!(
                        "unexpected response to SetDiskFaults from node {}",
                        self.cfg.name
                    ),
                }
            }
        }
    }

    fn ensure_local_machine_mut(&mut self, dirty_log: DirtyLog) -> Option<&mut Machine> {
        if let NodeBackend::Worker(w) = &self.backend {
            #[cfg(target_os = "macos")]
            {
                if !self.parked_workers.is_empty() {
                    return None;
                }
                w.send(WorkerReq::HasCheckpoints).ok()?;
                match w.recv().ok()? {
                    WorkerResp::ResultBool(Ok(false)) => {}
                    _ => return None,
                }
            }
            #[cfg(not(target_os = "macos"))]
            let _ = w;
            let mut m = self.take_machine(dirty_log).ok()?;
            m.set_cluster_mode(true);
            self.meta = Some(NodeMeta::from_machine(&m));
            self.backend = NodeBackend::Local(Some(Box::new(m)));
        }
        match &mut self.backend {
            NodeBackend::Local(opt) => opt.as_deref_mut(),
            NodeBackend::Worker(_) => unreachable!(),
        }
    }
}

/// Abstract node execution state used by [`compute_lookahead_from`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeExecState {
    Runnable { cluster_ns: u64 },
    Idle { next_timer_ns: Option<u64> },
    Dead,
}

/// Computes `(earliest_tx, incoming_bound)` for every node via multi-hop
/// Chandy–Misra–Bryant fixed-point relaxation over unblocked directed links.
///
/// - A runnable node `A` can transmit immediately at `cluster_ns(A)`.
/// - An idle node `A` advertises its earliest possible wakeup: the minimum of
///   its armed local timer, any already in-flight frame addressed to `A`, and
///   any transitive incoming path `C -> ... -> A` over unblocked links.
/// - Crashed or exited (`Dead`) nodes cannot transmit (`u64::MAX`) until a
///   fault restarts them (and `next_timed_fault_ns()` bounds all horizons).
/// - Blocked links (`is_blocked(A, B)`) do not constrain `B`'s lookahead.
fn compute_lookahead_from(
    states: &[NodeExecState],
    next_rx: &[Option<u64>],
    is_blocked: impl Fn(usize, usize) -> bool,
    link_min_latency: impl Fn(usize, usize) -> u64,
) -> (Vec<u64>, Vec<u64>) {
    let n = states.len();
    let mut earliest_tx = vec![u64::MAX; n];

    for i in 0..n {
        earliest_tx[i] = match states[i] {
            NodeExecState::Runnable { cluster_ns } => cluster_ns,
            NodeExecState::Idle { next_timer_ns } => [next_timer_ns, next_rx[i]]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(u64::MAX),
            NodeExecState::Dead => u64::MAX,
        };
    }

    // Relax multi-hop null messages across idle nodes to fixed point (<= n passes).
    for _ in 0..n {
        let mut changed = false;
        for b in 0..n {
            if !matches!(states[b], NodeExecState::Idle { .. }) {
                continue;
            }
            for a in 0..n {
                let et_a = earliest_tx[a];
                if a == b || et_a == u64::MAX || is_blocked(a, b) {
                    continue;
                }
                let arrival = et_a.saturating_add(link_min_latency(a, b));
                if arrival < earliest_tx[b] {
                    earliest_tx[b] = arrival;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    let mut incoming_bound = vec![u64::MAX; n];
    for (b, bound) in incoming_bound.iter_mut().enumerate() {
        for (a, &et_a) in earliest_tx.iter().enumerate() {
            if a == b || et_a == u64::MAX || is_blocked(a, b) {
                continue;
            }
            let arrival = et_a.saturating_add(link_min_latency(a, b));
            if arrival < *bound {
                *bound = arrival;
            }
        }
    }

    (earliest_tx, incoming_bound)
}

/// Deterministic RNG seed for a node reboot, derived from `(base_seed, boot_count)`.
fn reboot_seed(base_seed: u64, boot_count: u32) -> [u8; 32] {
    let mut state = base_seed
        .wrapping_add(u64::from(boot_count).wrapping_mul(0x9e37_79b9_7f4a_7c15))
        ^ 0x5257_424f_4f54;
    let mut out = [0u8; 32];
    for chunk in out.chunks_mut(8) {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        chunk.copy_from_slice(&z.to_le_bytes());
    }
    out
}

/// Multi-VM deterministic cluster.
pub struct Cluster {
    config: ClusterConfig,
    dirty_log: DirtyLog,
    nodes: Vec<LiveNode>,
    switch: NetSwitch,
    /// Monotone global virtual time floor across the cluster.
    cluster_ns: u64,
    /// Monotone deterministic coordinator step counter (bumped on every
    /// execution round and every applied fault).
    cluster_step: u64,
    min_skew_ns: i64,
    checkpoints: BTreeMap<ClusterCheckpointId, ClusterCheckpoint>,
    next_checkpoint_id: u64,
    /// Set when a catastrophic mid-commit error leaves sibling VMs potentially
    /// desynchronized; every subsequent mutating/execution operation fails closed.
    poisoned: Option<String>,
}

struct ClusterFaultHooks<'a> {
    nodes: &'a mut [LiveNode],
    cluster_ns: u64,
    min_skew_ns: i64,
    dirty_log: DirtyLog,
}

impl FaultHooks for ClusterFaultHooks<'_> {
    type Error = anyhow::Error;

    fn on_crash(&mut self, idx: usize) -> Result<Option<crate::disk::PowerLossOutcome>> {
        if let Some(node) = self.nodes.get_mut(idx) {
            return node.crash();
        }
        Ok(None)
    }

    fn on_restart(&mut self, at_ns: u64, idx: usize, buggify: BuggifyConfig) -> Result<u32> {
        let Some(node) = self.nodes.get_mut(idx) else {
            bail!("restart target node index {idx} out of range");
        };
        let boot_ns = at_ns.max(self.cluster_ns);
        let next_boot = node.boot_count + 1;
        let mut cfg = node.cfg.config.clone();
        cfg.seed = reboot_seed(node.cfg.base_seed, next_boot);
        // Advance wall-clock epoch to reflect elapsed cluster time.
        cfg.epoch = cfg.epoch.saturating_add(boot_ns / 1_000_000_000);
        let initial_local = (node.cfg.clock_skew_ns - self.min_skew_ns).max(0) as u64;
        node.boot_fresh(cfg, self.dirty_log, boot_ns, initial_local, next_boot)?;
        node.set_buggify(&buggify)?;
        Ok(node.boot_count)
    }

    fn on_set_disk_faults(&mut self, idx: usize, faults: DiskFaultConfig) -> Result<()> {
        let Some(node) = self.nodes.get_mut(idx) else {
            bail!("disk fault target node index {idx} out of range");
        };
        node.set_disk_faults(faults)
    }
}

impl std::fmt::Debug for Cluster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cluster")
            .field("nodes", &self.nodes.len())
            .field("cluster_ns", &self.cluster_ns)
            .field("cluster_step", &self.cluster_step)
            .field("parallel", &self.config.parallel)
            .finish_non_exhaustive()
    }
}

impl Cluster {
    fn use_workers(config: &ClusterConfig) -> bool {
        #[cfg(target_os = "macos")]
        {
            let _ = config;
            // macOS Hypervisor.framework allows at most one VM per OS process,
            // so every cluster node runs in its own child process. That keeps
            // parked checkpointed VMs alive across restarts alongside new boots
            // even for 1-node clusters (#1349).
            true
        }
        #[cfg(not(target_os = "macos"))]
        {
            config.parallel && config.nodes.len() > 1
        }
    }

    /// Whether this cluster has been poisoned fail-closed after an
    /// unrecoverable mid-commit error left sibling VMs desynchronized.
    pub fn is_poisoned(&self) -> bool {
        self.poisoned.is_some()
    }

    fn ensure_not_poisoned(&self) -> Result<()> {
        if let Some(reason) = &self.poisoned {
            bail!("cluster is poisoned after an unrecoverable mid-commit failure: {reason}");
        }
        Ok(())
    }

    /// Current effective network switch configuration (including branch mutations).
    pub fn switch_config(&self) -> &NetSwitchConfig {
        self.switch.config()
    }

    /// Enables or disables recording of concrete faults fired by nemesis ticks.
    pub fn set_record_nemesis_faults(&mut self, enabled: bool) {
        self.switch.set_record_nemesis_faults(enabled);
    }

    /// Drains concrete `(at_ns, FaultKind)` faults recorded from nemesis ticks.
    pub fn take_recorded_nemesis_faults(&mut self) -> Vec<(u64, FaultKind)> {
        self.switch.take_recorded_nemesis_faults()
    }

    /// Monotonic VM-instance generation of each node (bumped on every reboot or
    /// full restore, never reset on rewind).
    pub fn node_vm_gens(&self) -> Vec<u64> {
        self.nodes.iter().map(|n| n.vm_gen).collect()
    }

    /// Number of live whole-cluster checkpoints currently retained.
    pub fn live_checkpoint_count(&self) -> usize {
        self.checkpoints.len()
    }

    /// Returns `(taken_len, tree_parents_len, disk_checkpoints_len)` for a
    /// local-backed node (used to verify bounded sparse checkpoint tables).
    pub fn local_checkpoint_table_sizes(&self, idx: usize) -> Option<(usize, usize, usize)> {
        let node = self.nodes.get(idx)?;
        let NodeBackend::Local(Some(m)) = &node.backend else {
            return None;
        };
        let (taken, parents) = m.live_checkpoint_count();
        Some((taken, parents, node.disk_checkpoints.len()))
    }

    /// Boots all nodes of `config` at cluster time 0 (concurrently across
    /// dedicated worker threads when `config.parallel && nodes.len() > 1`).
    pub fn boot(config: ClusterConfig, dirty_log: DirtyLog) -> Result<Cluster> {
        if config.nodes.is_empty() {
            bail!("a cluster must have at least one node");
        }
        let min_skew_ns = config
            .nodes
            .iter()
            .map(|n| n.clock_skew_ns)
            .min()
            .unwrap_or(0)
            .min(0);

        let parallel_workers = Self::use_workers(&config);
        let mut nodes = Vec::with_capacity(config.nodes.len());

        if parallel_workers {
            let mut workers = Vec::with_capacity(config.nodes.len());
            let mut initial_locals = Vec::with_capacity(config.nodes.len());
            for (idx, node_cfg) in config.nodes.iter().enumerate() {
                let worker = NodeWorker::spawn(idx, node_cfg.name.clone())?;
                let initial_local = (node_cfg.clock_skew_ns - min_skew_ns).max(0) as u64;
                worker.send(WorkerReq::Boot {
                    config: Box::new(node_cfg.config.clone()),
                    dirty_log,
                    initial_local,
                    vm_gen: 1,
                })?;
                workers.push(worker);
                initial_locals.push(initial_local);
            }
            for ((idx, node_cfg), (worker, initial_local)) in config
                .nodes
                .iter()
                .enumerate()
                .zip(workers.into_iter().zip(initial_locals))
            {
                let _ = idx;
                let meta = match worker.recv()? {
                    WorkerResp::Meta(res) => res
                        .with_context(|| format!("booting cluster node {}", node_cfg.name))?,
                    _ => bail!("unexpected response to Boot from node {}", node_cfg.name),
                };
                nodes.push(LiveNode {
                    #[cfg(target_os = "macos")]
                    node_idx: idx,
                    cfg: node_cfg.clone(),
                    backend: NodeBackend::Worker(worker),
                    vm_gen: 1,
                    next_vm_gen: 2,
                    parked_machines: BTreeMap::new(),
                    #[cfg(target_os = "macos")]
                    parked_workers: BTreeMap::new(),
                    disk: None,
                    disk_checkpoints: BTreeMap::new(),
                    meta: Some(meta),
                    cluster_ns: 0,
                    boot_cluster_ns: 0,
                    local_base_ns: initial_local,
                    clock_drift_ppm: node_cfg.clock_drift_ppm,
                    boot_count: 1,
                    step_base: 0,
                    exited: false,
                    paused: false,
                    reset_switches_next: false,
                    reset_io_next: false,
                    last_stop: None,
                    pending_rx: VecDeque::new(),
                    pending_vsock_responses: VecDeque::new(),
                    coverage_carry: None,
                    carry_gen: 0,
                    syscall_clear_gen: 0,
                    active_schedule: node_cfg.config.schedule.clone(),
                });
            }
        } else {
            for (idx, node_cfg) in config.nodes.iter().enumerate() {
                let _ = idx;
                let disk = crate::disk::VirtualDisk::from_config(
                    node_cfg.config.disk_mib,
                    node_cfg.config.disk_image.as_deref(),
                    node_cfg.config.disk_image_hash,
                    node_cfg.config.disk_dir.as_deref(),
                )?
                .map(|d| Arc::new(Mutex::new(d)));
                let boot_cfg = strip_disk_config(&node_cfg.config);
                let mut m = Machine::boot(&boot_cfg, dirty_log)
                    .with_context(|| format!("booting cluster node {}", node_cfg.name))?;
                if let Some(d) = &disk {
                    m.set_disk(d.clone());
                }
                m.set_cluster_mode(true);
                let initial_local = (node_cfg.clock_skew_ns - min_skew_ns).max(0) as u64;
                if initial_local > 0 {
                    m.set_initial_now(initial_local)?;
                }
                let meta = NodeMeta::from_machine(&m);
                nodes.push(LiveNode {
                    #[cfg(target_os = "macos")]
                    node_idx: idx,
                    cfg: node_cfg.clone(),
                    backend: NodeBackend::Local(Some(Box::new(m))),
                    vm_gen: 1,
                    next_vm_gen: 2,
                    parked_machines: BTreeMap::new(),
                    #[cfg(target_os = "macos")]
                    parked_workers: BTreeMap::new(),
                    disk,
                    disk_checkpoints: BTreeMap::new(),
                    meta: Some(meta),
                    cluster_ns: 0,
                    boot_cluster_ns: 0,
                    local_base_ns: initial_local,
                    clock_drift_ppm: node_cfg.clock_drift_ppm,
                    boot_count: 1,
                    step_base: 0,
                    exited: false,
                    paused: false,
                    reset_switches_next: false,
                    reset_io_next: false,
                    last_stop: None,
                    pending_rx: VecDeque::new(),
                    pending_vsock_responses: VecDeque::new(),
                    coverage_carry: None,
                    carry_gen: 0,
                    syscall_clear_gen: 0,
                    active_schedule: node_cfg.config.schedule.clone(),
                });
            }
        }

        let switch = NetSwitch::new(config.network.clone());
        let mut cluster = Cluster {
            config,
            dirty_log,
            nodes,
            switch,
            cluster_ns: 0,
            cluster_step: 0,
            min_skew_ns,
            checkpoints: BTreeMap::new(),
            next_checkpoint_id: 0,
            poisoned: None,
        };
        cluster.push_buggify()?;
        Ok(cluster)
    }

    /// Restores a cluster from a chain of [`ClusterKeyframe`]s (full first,
    /// target last).
    pub fn restore(
        config: ClusterConfig,
        chain: &[ClusterKeyframe],
        pages: &(dyn Pages + Sync),
        node_traces: &[Vec<(u64, Vec<u8>)>],
        dirty_log: DirtyLog,
    ) -> Result<Cluster> {
        let last = chain.last().context("restoring from no cluster keyframes")?;
        if last.nodes.len() != config.nodes.len() {
            bail!(
                "cluster keyframe has {} nodes, spec has {}",
                last.nodes.len(),
                config.nodes.len()
            );
        }
        if let Some(sc) = &last.switch_config
            && sc.node_count != config.nodes.len()
        {
            bail!(
                "cluster keyframe switch_config has {} nodes, spec has {}",
                sc.node_count,
                config.nodes.len()
            );
        }
        let min_skew_ns = config
            .nodes
            .iter()
            .map(|n| n.clock_skew_ns)
            .min()
            .unwrap_or(0)
            .min(0);

        let parallel_workers = Self::use_workers(&config);
        let mut nodes = Vec::with_capacity(config.nodes.len());

        #[cfg(target_os = "macos")]
        if parallel_workers {
            let mut workers = Vec::with_capacity(config.nodes.len());
            let mut live_flags = Vec::with_capacity(config.nodes.len());
            for (idx, node_cfg) in config.nodes.iter().enumerate() {
                let last_nk = &last.nodes[idx];
                let worker = NodeWorker::spawn(idx, node_cfg.name.clone())?;
                if last_nk.keyframe.is_some() {
                    let node_chain = extract_node_chain(chain, idx, last_nk.boot_count);
                    // Always strip boot-time disk config so the snapshot's
                    // `last_nk.disk` is authoritative (even when `None`, #1159).
                    let mut m_cfg = strip_disk_config(&node_cfg.config);
                    if let Some(sched) = last.node_schedules.get(idx) {
                        m_cfg.schedule = sched.clone();
                    }
                    let eff_base_seed = last
                        .node_base_seeds
                        .get(idx)
                        .copied()
                        .unwrap_or(node_cfg.base_seed);
                    if last_nk.boot_count > 1 {
                        m_cfg.seed = reboot_seed(eff_base_seed, last_nk.boot_count);
                    }
                    let page_source = build_page_source(&node_chain, pages)?;
                    let trace = node_traces
                        .get(idx)
                        .map_or_else(Vec::new, |t| boot_local_trace(t, last_nk.step_base));
                    worker.send(WorkerReq::Restore {
                        config: Box::new(m_cfg),
                        chain: node_chain,
                        pages: page_source,
                        trace,
                        dirty_log,
                        idle: last_nk.idle,
                        net_rx_pending: last_nk.net_rx_pending,
                        vm_gen: 1,
                    })?;
                    live_flags.push(true);
                } else {
                    live_flags.push(false);
                }
                workers.push(worker);
            }

            for ((idx, node_cfg), (worker, is_live)) in config
                .nodes
                .iter()
                .enumerate()
                .zip(workers.into_iter().zip(live_flags))
            {
                let last_nk = &last.nodes[idx];
                let meta = if is_live {
                    match worker.recv()? {
                        WorkerResp::Meta(res) => Some(res.with_context(|| {
                            format!("restoring cluster node {}", node_cfg.name)
                        })?),
                        _ => bail!(
                            "unexpected response to Restore from node {}",
                            node_cfg.name
                        ),
                    }
                } else {
                    None
                };
                let (vm_gen, next_vm_gen) = if is_live { (1, 2) } else { (0, 1) };
                let mut live_cfg = node_cfg.clone();
                if let Some(&bs) = last.node_base_seeds.get(idx) {
                    live_cfg.base_seed = bs;
                }
                let active_schedule = last
                    .node_schedules
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| live_cfg.config.schedule.clone());
                let mut live = LiveNode {
                    node_idx: idx,
                    cfg: live_cfg,
                    backend: NodeBackend::Worker(worker),
                    vm_gen,
                    next_vm_gen,
                    parked_machines: BTreeMap::new(),
                    parked_workers: BTreeMap::new(),
                    disk: None,
                    disk_checkpoints: BTreeMap::new(),
                    meta,
                    cluster_ns: last_nk.cluster_ns,
                    boot_cluster_ns: last_nk.boot_cluster_ns,
                    local_base_ns: last_nk.local_base_ns,
                    clock_drift_ppm: last_nk.clock_drift_ppm.unwrap_or(node_cfg.clock_drift_ppm),
                    boot_count: last_nk.boot_count,
                    step_base: last_nk.step_base,
                    exited: last_nk.exited,
                    paused: last_nk.paused,
                    reset_switches_next: last_nk.reset_switches_next,
                    reset_io_next: last_nk.reset_io_next,
                    last_stop: None,
                    pending_rx: last_nk.pending_rx.iter().cloned().collect(),
                    pending_vsock_responses: last_nk
                        .pending_vsock_responses
                        .iter()
                        .cloned()
                        .collect(),
                    coverage_carry: last_nk.coverage_carry.clone(),
                    carry_gen: u64::from(last_nk.coverage_carry.is_some()),
                    syscall_clear_gen: 0,
                    active_schedule,
                };
                if last_nk.disk.is_some() {
                    live.restore_disk(last_nk.disk.clone(), pages)?;
                }
                nodes.push(live);
            }

            let net_cfg = last
                .switch_config
                .clone()
                .unwrap_or_else(|| config.network.clone());
            let mut switch = NetSwitch::restore(net_cfg, last.switch.clone());
            switch.set_dynamic_faults(last.dynamic_faults.clone());
            return Ok(Cluster {
                config,
                dirty_log,
                nodes,
                switch,
                cluster_ns: last.cluster_ns,
                cluster_step: last.cluster_step,
                min_skew_ns,
                checkpoints: BTreeMap::new(),
                next_checkpoint_id: 0,
                poisoned: None,
            });
        }

        // Restore each live node's Machine (in parallel across threads on Linux
        // when parallel mode is enabled; Machine::restore never runs KVM_RUN or
        // opens thread-bound PMU counters).
        let restore_one = |idx: usize| -> Result<Option<Machine>> {
            let node_cfg = &config.nodes[idx];
            let last_nk = &last.nodes[idx];
            if last_nk.keyframe.is_none() {
                return Ok(None);
            }
            let node_chain = extract_node_chain(chain, idx, last_nk.boot_count);
            // Always strip boot-time disk config so the snapshot's
            // `last_nk.disk` is authoritative (even when `None`, #1159).
            let mut m_cfg = strip_disk_config(&node_cfg.config);
            if let Some(sched) = last.node_schedules.get(idx) {
                m_cfg.schedule = sched.clone();
            }
            let eff_base_seed = last
                .node_base_seeds
                .get(idx)
                .copied()
                .unwrap_or(node_cfg.base_seed);
            if last_nk.boot_count > 1 {
                m_cfg.seed = reboot_seed(eff_base_seed, last_nk.boot_count);
            }
            let trace = node_traces
                .get(idx)
                .map_or_else(Vec::new, |t| boot_local_trace(t, last_nk.step_base));
            let mut m = Machine::restore(&m_cfg, &node_chain, pages, &trace, dirty_log)
                .with_context(|| format!("restoring cluster node {}", node_cfg.name))?;
            m.set_cluster_mode(true);
            m.set_idle(last_nk.idle, last_nk.net_rx_pending);
            Ok(Some(m))
        };

        let machines: Vec<Option<Machine>> = if parallel_workers {
            std::thread::scope(|s| {
                let handles: Vec<_> = (0..config.nodes.len())
                    .map(|idx| s.spawn(move || restore_one(idx)))
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .map_err(|_| anyhow!("cluster restore worker panicked"))?
                    })
                    .collect::<Result<Vec<_>>>()
            })?
        } else {
            (0..config.nodes.len())
                .map(restore_one)
                .collect::<Result<Vec<_>>>()?
        };

        for (idx, (node_cfg, machine)) in config.nodes.iter().zip(machines).enumerate() {
            let last_nk = &last.nodes[idx];
            let (vm_gen, next_vm_gen) = if machine.is_some() { (1, 2) } else { (0, 1) };
            #[cfg(not(target_os = "macos"))]
            let (backend, meta) = if parallel_workers {
                let worker = NodeWorker::spawn(idx, node_cfg.name.clone())?;
                let meta = if let Some(m) = machine {
                    worker.send(WorkerReq::Attach {
                        machine: Box::new(m),
                        vm_gen,
                    })?;
                    match worker.recv()? {
                        WorkerResp::Meta(res) => Some(res?),
                        _ => bail!("unexpected response to Attach from node {}", node_cfg.name),
                    }
                } else {
                    None
                };
                (NodeBackend::Worker(worker), meta)
            } else {
                let meta = machine.as_ref().map(NodeMeta::from_machine);
                (NodeBackend::Local(machine.map(Box::new)), meta)
            };
            #[cfg(target_os = "macos")]
            let (backend, meta) = {
                let meta = machine.as_ref().map(NodeMeta::from_machine);
                (NodeBackend::Local(machine.map(Box::new)), meta)
            };

            let mut live_cfg = node_cfg.clone();
            if let Some(&bs) = last.node_base_seeds.get(idx) {
                live_cfg.base_seed = bs;
            }
            let active_schedule = last
                .node_schedules
                .get(idx)
                .cloned()
                .unwrap_or_else(|| live_cfg.config.schedule.clone());
            let mut live = LiveNode {
                #[cfg(target_os = "macos")]
                node_idx: idx,
                cfg: live_cfg,
                backend,
                vm_gen,
                next_vm_gen,
                parked_machines: BTreeMap::new(),
                #[cfg(target_os = "macos")]
                parked_workers: BTreeMap::new(),
                disk: None,
                disk_checkpoints: BTreeMap::new(),
                meta,
                cluster_ns: last_nk.cluster_ns,
                boot_cluster_ns: last_nk.boot_cluster_ns,
                local_base_ns: last_nk.local_base_ns,
                clock_drift_ppm: last_nk.clock_drift_ppm.unwrap_or(node_cfg.clock_drift_ppm),
                boot_count: last_nk.boot_count,
                step_base: last_nk.step_base,
                exited: last_nk.exited,
                paused: last_nk.paused,
                reset_switches_next: last_nk.reset_switches_next,
                reset_io_next: last_nk.reset_io_next,
                last_stop: None,
                pending_rx: last_nk.pending_rx.iter().cloned().collect(),
                pending_vsock_responses: last_nk.pending_vsock_responses.iter().cloned().collect(),
                coverage_carry: last_nk.coverage_carry.clone(),
                carry_gen: u64::from(last_nk.coverage_carry.is_some()),
                syscall_clear_gen: 0,
                active_schedule,
            };
            if last_nk.disk.is_some() {
                live.restore_disk(last_nk.disk.clone(), pages)?;
            }
            nodes.push(live);
        }

        let net_cfg = last
            .switch_config
            .clone()
            .unwrap_or_else(|| config.network.clone());
        let mut switch = NetSwitch::restore(net_cfg, last.switch.clone());
        switch.set_dynamic_faults(last.dynamic_faults.clone());
        Ok(Cluster {
            config,
            dirty_log,
            nodes,
            switch,
            cluster_ns: last.cluster_ns,
            cluster_step: last.cluster_step,
            min_skew_ns,
            checkpoints: BTreeMap::new(),
            next_checkpoint_id: 0,
            poisoned: None,
        })
    }

    /// Captures a fast, purely in-RAM checkpoint of all cluster nodes (vCPU,
    /// dirty-page delta, CoW [`crate::disk::VirtualDisk`]) and the virtual
    /// switch. Zero `rewind-store` disk I/O and zero page bytes over IPC.
    ///
    /// Requires the cluster to have been booted with [`DirtyLog::On`].
    pub fn checkpoint(&mut self) -> Result<ClusterCheckpointId> {
        self.ensure_not_poisoned()?;
        if self.dirty_log != DirtyLog::On {
            bail!("Cluster::checkpoint requires DirtyLog::On");
        }
        let mut first_err: Option<anyhow::Error> = None;
        let mut dispatched: Vec<usize> = Vec::new();
        for (idx, node) in self.nodes.iter().enumerate() {
            if let NodeBackend::Worker(w) = &node.backend {
                match w.send(WorkerReq::Checkpoint) {
                    Ok(()) => dispatched.push(idx),
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                        break;
                    }
                }
            }
        }

        let mut local_results: Vec<Option<(Option<CheckpointId>, Option<DiskCheckpoint>)>> =
            (0..self.nodes.len()).map(|_| None).collect();
        if first_err.is_none() {
            for (idx, node) in self.nodes.iter_mut().enumerate() {
                if let NodeBackend::Local(opt) = &mut node.backend {
                    let res = (|| -> Result<(Option<CheckpointId>, Option<DiskCheckpoint>)> {
                        let cp = match opt.as_mut() {
                            Some(m) => Some(m.checkpoint()?),
                            None => None,
                        };
                        let dcp = match &node.disk {
                            Some(d) => match d.lock() {
                                Ok(mut g) => Some(g.checkpoint()),
                                Err(_) => {
                                    if let Some(cp_id) = cp
                                        && let Some(m) = opt.as_mut()
                                    {
                                        let _ = m.rollback_leaf_checkpoint(cp_id);
                                    }
                                    bail!("virtual disk lock poisoned on {}", node.cfg.name);
                                }
                            },
                            None => None,
                        };
                        Ok((cp, dcp))
                    })();
                    match res {
                        Ok(pair) => local_results[idx] = Some(pair),
                        Err(e) => {
                            first_err = Some(e);
                            break;
                        }
                    }
                }
            }
        }

        // Drain EVERY dispatched worker reply unconditionally so a partial
        // failure never leaves an unread reply queued in a worker pipe.
        let mut worker_results: Vec<Option<(Option<CheckpointId>, Option<u64>)>> =
            vec![None; self.nodes.len()];
        for idx in dispatched {
            let node = &self.nodes[idx];
            let NodeBackend::Worker(w) = &node.backend else {
                unreachable!("dispatched checkpoint entry is always a worker");
            };
            let reply_res = match w.recv() {
                Err(e) => Err(e),
                Ok(WorkerResp::Checkpointed(res)) => res.with_context(|| {
                    format!("checkpointing cluster node {}", node.cfg.name)
                }),
                Ok(_) => Err(anyhow!(
                    "unexpected response to Checkpoint from node {}",
                    node.cfg.name
                )),
            };
            match reply_res {
                Ok(pair) => worker_results[idx] = Some(pair),
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if let Some(err) = first_err {
            // Roll back every sibling that succeeded so a failed multi-node
            // checkpoint never strands machine or disk checkpoints.
            for (idx, res) in local_results.into_iter().enumerate() {
                if let Some((Some(cp_id), _dcp)) = res
                    && let NodeBackend::Local(Some(m)) = &mut self.nodes[idx].backend
                {
                    let _ = m.rollback_leaf_checkpoint(cp_id);
                }
            }
            let mut rollback_dispatched: Vec<usize> = Vec::new();
            for (idx, res) in worker_results.into_iter().enumerate() {
                if let Some((cp_id, wdcp)) = res
                    && (cp_id.is_some() || wdcp.is_some())
                    && let NodeBackend::Worker(w) = &self.nodes[idx].backend
                    && w.send(WorkerReq::RollbackCheckpoint {
                        id: cp_id,
                        vm_gen: self.nodes[idx].vm_gen,
                        disk_cp: wdcp,
                    })
                    .is_ok()
                {
                    rollback_dispatched.push(idx);
                }
            }
            for idx in rollback_dispatched {
                if let NodeBackend::Worker(w) = &self.nodes[idx].backend {
                    let _ = w.recv();
                }
            }
            return Err(err);
        }

        let mut node_states = Vec::with_capacity(self.nodes.len());
        for (idx, node) in self.nodes.iter().enumerate() {
            let (machine_cp, local_disk_cp, worker_disk_cp) = match &node.backend {
                NodeBackend::Local(_) => {
                    let (cp, dcp) = local_results[idx]
                        .take()
                        .expect("local checkpoint captured");
                    (cp, dcp, None)
                }
                NodeBackend::Worker(_) => {
                    let (cp, wdcp) = worker_results[idx]
                        .take()
                        .expect("worker checkpoint captured");
                    (cp, None, wdcp)
                }
            };
            node_states.push(NodeCheckpointState {
                machine_cp,
                vm_gen: node.vm_gen,
                local_disk_cp,
                worker_disk_cp,
                meta: node.meta.clone(),
                cluster_ns: node.cluster_ns,
                boot_cluster_ns: node.boot_cluster_ns,
                local_base_ns: node.local_base_ns,
                clock_drift_ppm: node.clock_drift_ppm,
                boot_count: node.boot_count,
                step_base: node.step_base,
                exited: node.exited,
                paused: node.paused,
                reset_switches_next: node.reset_switches_next,
                reset_io_next: node.reset_io_next,
                last_stop: node.last_stop,
                pending_rx: node.pending_rx.clone(),
                pending_vsock_responses: node.pending_vsock_responses.clone(),
                coverage_carry: node.coverage_carry.clone(),
                base_seed: node.cfg.base_seed,
                active_schedule: node.active_schedule.clone(),
            });
        }
        let id = ClusterCheckpointId(self.next_checkpoint_id);
        self.next_checkpoint_id += 1;
        self.checkpoints.insert(
            id,
            ClusterCheckpoint {
                switch_config: self.switch.config().clone(),
                switch: self.switch.snapshot(),
                dynamic_faults: self.switch.dynamic_faults().to_vec(),
                switch_coverage: self.switch.coverage().cloned(),
                cluster_ns: self.cluster_ns,
                cluster_step: self.cluster_step,
                nodes: node_states,
                releasing: false,
            },
        );
        Ok(id)
    }

    /// Whether [`Cluster::release_checkpoint`] can free `id` right now without
    /// error on a sequential cluster: `id` is live (not releasing), and every
    /// local node's active or parked machine checkpoint is a releasable leaf.
    pub fn can_release_checkpoint(&self, id: ClusterCheckpointId) -> bool {
        let Some(cp) = self.checkpoints.get(&id) else {
            return false;
        };
        if cp.releasing {
            return false;
        }
        let targets: Vec<(Option<CheckpointId>, u64, Option<u64>, bool)> = cp
            .nodes
            .iter()
            .map(|n| {
                (
                    n.machine_cp,
                    n.vm_gen,
                    n.worker_disk_cp,
                    n.local_disk_cp.is_some(),
                )
            })
            .collect();
        self.preflight_release_checkpoint(&targets).is_ok()
    }

    /// Read-only Phase 1 validation shared by [`Cluster::can_release_checkpoint`]
    /// and [`Cluster::release_checkpoint`]: checks every remaining local or
    /// worker node with zero state mutation.
    fn preflight_release_checkpoint(
        &self,
        targets: &[(Option<CheckpointId>, u64, Option<u64>, bool)],
    ) -> Result<()> {
        let mut preflight_err: Option<anyhow::Error> = None;
        #[cfg(target_os = "macos")]
        let mut preflight_pending: Vec<(usize, Option<u64>)> = Vec::new();
        #[cfg(not(target_os = "macos"))]
        let mut preflight_pending: Vec<usize> = Vec::new();

        for (idx, (node, &(machine_cp, vm_gen, _, _))) in
            self.nodes.iter().zip(targets).enumerate()
        {
            let Some(cp_id) = machine_cp else {
                continue;
            };
            match &node.backend {
                NodeBackend::Local(opt) => {
                    let res = if node.vm_gen == vm_gen
                        && let Some(m) = opt.as_deref()
                    {
                        m.can_release_checkpoint(cp_id).with_context(|| {
                            format!("checking checkpoint release on node {}", node.cfg.name)
                        })
                    } else if let Some(parked) = node.parked_machines.get(&vm_gen) {
                        parked.can_release_parked_checkpoint(cp_id).with_context(|| {
                            format!(
                                "checking parked vm_gen {vm_gen} checkpoint release on node {}",
                                node.cfg.name
                            )
                        })
                    } else {
                        Ok(())
                    };
                    if let Err(e) = res
                        && preflight_err.is_none()
                    {
                        preflight_err = Some(e);
                    }
                }
                NodeBackend::Worker(w) => {
                    #[cfg(not(target_os = "macos"))]
                    {
                        match w.send(WorkerReq::CanReleaseCheckpoint { id: cp_id, vm_gen }) {
                            Ok(()) => preflight_pending.push(idx),
                            Err(e) => {
                                if preflight_err.is_none() {
                                    preflight_err = Some(e);
                                }
                            }
                        }
                    }
                    #[cfg(target_os = "macos")]
                    {
                        if node.vm_gen == vm_gen {
                            match w.send(WorkerReq::CanReleaseCheckpoint {
                                id: cp_id,
                                vm_gen,
                                parked: false,
                            }) {
                                Ok(()) => preflight_pending.push((idx, None)),
                                Err(e) => {
                                    if preflight_err.is_none() {
                                        preflight_err = Some(e);
                                    }
                                }
                            }
                        } else if let Some(parked_w) = node.parked_workers.get(&vm_gen) {
                            // If a parked worker process has already died, its
                            // checkpoints are gone; let Phase 2 reap it instead
                            // of blocking preflight on a broken pipe.
                            if parked_w
                                .send(WorkerReq::CanReleaseCheckpoint {
                                    id: cp_id,
                                    vm_gen,
                                    parked: true,
                                })
                                .is_ok()
                            {
                                preflight_pending.push((idx, Some(vm_gen)));
                            }
                        }
                    }
                }
            }
        }
        // Drain EVERY dispatched preflight reply unconditionally.
        #[cfg(not(target_os = "macos"))]
        for idx in preflight_pending {
            let node = &self.nodes[idx];
            let NodeBackend::Worker(w) = &node.backend else {
                unreachable!();
            };
            let res = match w.recv() {
                Err(e) => Err(e),
                Ok(WorkerResp::Released(r)) => r.map(|_| ()).with_context(|| {
                    format!("checking checkpoint release on node {}", node.cfg.name)
                }),
                Ok(_) => Err(anyhow!(
                    "unexpected response to CanReleaseCheckpoint from node {}",
                    node.cfg.name
                )),
            };
            if let Err(e) = res
                && preflight_err.is_none()
            {
                preflight_err = Some(e);
            }
        }
        #[cfg(target_os = "macos")]
        for (idx, parked_gen) in preflight_pending {
            let node = &self.nodes[idx];
            let w = match parked_gen {
                Some(g) => node
                    .parked_workers
                    .get(&g)
                    .expect("parked worker existed during preflight"),
                None => match &node.backend {
                    NodeBackend::Worker(w) => w,
                    NodeBackend::Local(_) => unreachable!(),
                },
            };
            let res = match w.recv() {
                Err(e) if parked_gen.is_some() => {
                    // Dead parked worker: Phase 2 will drop it and clear target.
                    let _ = e;
                    Ok(())
                }
                Err(e) => Err(e),
                Ok(WorkerResp::Released(r)) => r.map(|_| ()).with_context(|| {
                    format!("checking checkpoint release on node {}", node.cfg.name)
                }),
                Ok(_) => Err(anyhow!(
                    "unexpected response to CanReleaseCheckpoint from node {}",
                    node.cfg.name
                )),
            };
            if let Err(e) = res
                && preflight_err.is_none()
            {
                preflight_err = Some(e);
            }
        }
        if let Some(err) = preflight_err {
            return Err(err);
        }
        Ok(())
    }

    /// Frees checkpoint `id`'s entire payload on every node, for good. Only a
    /// checkpoint no rewind can need any more can go: not the one the
    /// cluster last rewound to or took, and none a checkpoint still kept
    /// was taken over (see [`Machine::release_checkpoint`]).
    ///
    /// Two-phase transactional: Phase 1 validates releasability across every
    /// remaining node with zero state mutation; Phase 2 marks the handle
    /// `releasing = true` (blocking any rewind to it) and clears each node
    /// target as its release succeeds, removing `id` only once every node is
    /// cleared so a mid-commit worker error stays retryable without losing the
    /// handle.
    pub fn release_checkpoint(&mut self, id: ClusterCheckpointId) -> Result<()> {
        let Some(cp) = self.checkpoints.get(&id) else {
            bail!("unknown, invalidated, or released cluster checkpoint {id:?}");
        };
        let targets: Vec<(Option<CheckpointId>, u64, Option<u64>, bool)> = cp
            .nodes
            .iter()
            .map(|n| {
                (
                    n.machine_cp,
                    n.vm_gen,
                    n.worker_disk_cp,
                    n.local_disk_cp.is_some(),
                )
            })
            .collect();

        // Phase 1: read-only validation across all remaining nodes with zero mutation.
        self.preflight_release_checkpoint(&targets)?;

        // Phase 2: mark the handle `releasing = true` (so no rewind can ever
        // target a half-released checkpoint) while keeping `id` in
        // `self.checkpoints` until every node's release succeeds.
        if let Some(cp) = self.checkpoints.get_mut(&id) {
            cp.releasing = true;
        }
        let mut commit_err: Option<anyhow::Error> = None;
        let mut cleared: Vec<bool> = vec![false; targets.len()];

        for (idx, (node, (machine_cp, vm_gen, disk_cp, has_local_disk))) in
            self.nodes.iter_mut().zip(targets).enumerate()
        {
            if machine_cp.is_none() && disk_cp.is_none() && !has_local_disk {
                cleared[idx] = true;
                continue;
            }
            match &mut node.backend {
                NodeBackend::Local(opt) => {
                    let res = if let Some(cp_id) = machine_cp {
                        if node.vm_gen == vm_gen
                            && let Some(m) = opt.as_deref_mut()
                        {
                            m.release_checkpoint(cp_id)
                        } else if let Some(parked) = node.parked_machines.get_mut(&vm_gen) {
                            let r = parked.release_parked_checkpoint(cp_id);
                            if r.is_ok() && !parked.has_checkpoints() {
                                node.parked_machines.remove(&vm_gen);
                            }
                            r
                        } else {
                            Ok(())
                        }
                    } else {
                        Ok(())
                    };
                    if let Some(dcp_id) = disk_cp {
                        node.disk_checkpoints.remove(&dcp_id);
                    }
                    match res {
                        Ok(()) => cleared[idx] = true,
                        Err(e) => {
                            if commit_err.is_none() {
                                commit_err = Some(e);
                            }
                        }
                    }
                }
                NodeBackend::Worker(w) => {
                    #[cfg(not(target_os = "macos"))]
                    {
                        let res = w
                            .send(WorkerReq::ReleaseCheckpoint {
                                id: machine_cp,
                                vm_gen,
                                disk_cp,
                            })
                            .and_then(|()| match w.recv()? {
                                WorkerResp::Released(r) => r.map(|_| ()).with_context(|| {
                                    format!("releasing a checkpoint on node {}", node.cfg.name)
                                }),
                                _ => bail!(
                                    "unexpected response to ReleaseCheckpoint from node {}",
                                    node.cfg.name
                                ),
                            });
                        match res {
                            Ok(()) => cleared[idx] = true,
                            Err(e) => {
                                if commit_err.is_none() {
                                    commit_err = Some(e);
                                }
                            }
                        }
                    }
                    #[cfg(target_os = "macos")]
                    {
                        if machine_cp.is_none() && disk_cp.is_none() {
                            cleared[idx] = true;
                            continue;
                        }
                        if node.vm_gen == vm_gen {
                            let res = w
                                .send(WorkerReq::ReleaseCheckpoint {
                                    id: machine_cp,
                                    vm_gen,
                                    disk_cp,
                                    parked: false,
                                })
                                .and_then(|()| match w.recv()? {
                                    WorkerResp::Released(r) => r.map(|_| ()).with_context(|| {
                                        format!("releasing a checkpoint on node {}", node.cfg.name)
                                    }),
                                    _ => bail!(
                                        "unexpected response to ReleaseCheckpoint from node {}",
                                        node.cfg.name
                                    ),
                                });
                            match res {
                                Ok(()) => cleared[idx] = true,
                                Err(e) => {
                                    if commit_err.is_none() {
                                        commit_err = Some(e);
                                    }
                                }
                            }
                        } else if let Some(parked_w) = node.parked_workers.get(&vm_gen) {
                            let ipc_res = parked_w
                                .send(WorkerReq::ReleaseCheckpoint {
                                    id: machine_cp,
                                    vm_gen,
                                    disk_cp,
                                    parked: true,
                                })
                                .and_then(|()| parked_w.recv());
                            match ipc_res {
                                Ok(WorkerResp::Released(Ok(still_has_checkpoints))) => {
                                    if !still_has_checkpoints {
                                        // Shut down and drop the parked child worker immediately.
                                        node.parked_workers.remove(&vm_gen);
                                    }
                                    cleared[idx] = true;
                                }
                                Ok(WorkerResp::Released(Err(e))) => {
                                    let err = e.context(format!(
                                        "releasing a parked checkpoint on node {}",
                                        node.cfg.name
                                    ));
                                    if commit_err.is_none() {
                                        commit_err = Some(err);
                                    }
                                }
                                Ok(_) | Err(_) => {
                                    // The parked child worker disconnected/died: drop it
                                    // immediately so it cannot leak, and clear its target
                                    // since its in-memory checkpoints are gone.
                                    node.parked_workers.remove(&vm_gen);
                                    cleared[idx] = true;
                                }
                            }
                        } else {
                            cleared[idx] = true;
                        }
                    }
                }
            }
        }

        let mut all_cleared = true;
        if let Some(cp) = self.checkpoints.get_mut(&id) {
            for (idx, was_cleared) in cleared.into_iter().enumerate() {
                if was_cleared {
                    cp.nodes[idx].machine_cp = None;
                    cp.nodes[idx].local_disk_cp = None;
                    cp.nodes[idx].worker_disk_cp = None;
                } else {
                    all_cleared = false;
                }
            }
        }
        if all_cleared {
            self.checkpoints.remove(&id);
        }
        if let Some(err) = commit_err {
            return Err(err);
        }
        Ok(())
    }

    /// Rewinds the entire cluster back to an in-RAM [`ClusterCheckpointId`]
    /// captured by [`Cluster::checkpoint`], preserving the checkpoint's
    /// original schedule and switch seed.
    pub fn rewind(&mut self, id: ClusterCheckpointId) -> Result<RewindStats> {
        self.rewind_impl(id, None, None)
    }

    /// Rewinds the cluster back to an in-RAM [`ClusterCheckpointId`] and
    /// applies fresh branch perturbations (switch RNG seed, buggify seed,
    /// fault window, nemesis profile, optional link delay/loss mutations, and
    /// per-node guest kernel RNG reseeds + preemption schedules).
    pub fn rewind_with_branch(
        &mut self,
        id: ClusterCheckpointId,
        branch: &BranchConfig,
    ) -> Result<RewindStats> {
        self.rewind_impl(id, Some(branch), None)
    }

    /// Like [`Cluster::rewind_with_branch`], delivering all committed immediate
    /// and zero-delay branch fault events to `obs`.
    pub fn rewind_with_branch_observed(
        &mut self,
        id: ClusterCheckpointId,
        branch: &BranchConfig,
        obs: &mut dyn ClusterObserver,
    ) -> Result<RewindStats> {
        self.rewind_impl(id, Some(branch), Some(obs))
    }

    fn rewind_impl(
        &mut self,
        id: ClusterCheckpointId,
        branch: Option<&BranchConfig>,
        obs: Option<&mut dyn ClusterObserver>,
    ) -> Result<RewindStats> {
        self.ensure_not_poisoned()?;
        if let Some(b) = branch {
            b.validate_no_nested_apply_branch()
                .map_err(|msg| anyhow!("{msg}"))?;
        }
        let Some(cp) = self.checkpoints.get(&id) else {
            bail!("unknown, invalidated, or released cluster checkpoint {:?}", id);
        };
        if cp.releasing {
            bail!(
                "cluster checkpoint {:?} is being released and cannot be rewound to",
                id
            );
        }
        let cp_cluster_ns = cp.cluster_ns;
        let cp_cluster_step = cp.cluster_step;
        let cp_switch_config = cp.switch_config.clone();
        let cp_switch = cp.switch.clone();
        let cp_dynamic_faults = cp.dynamic_faults.clone();
        let cp_switch_coverage = cp.switch_coverage.clone();
        let node_count = self.nodes.len();

        // Per-node branch schedules, seeds and disk faults, from the steps
        // the nodes were at in the checkpoint.
        let mut node_schedules: Vec<Option<rewind_trace::schedule::Schedule>> =
            vec![None; node_count];
        let mut node_disk_faults: Vec<Option<DiskFaultConfig>> = vec![None; node_count];
        let mut node_base_seeds: Vec<u64> = cp.nodes.iter().map(|n| n.base_seed).collect();
        if let Some(b) = branch {
            for (idx, ncp) in cp.nodes.iter().enumerate() {
                let at_step = ncp.meta.as_ref().map_or(0, |m| m.step);
                let nb = NodeBranch::new(b, idx, at_step, ncp.base_seed);
                node_schedules[idx] = Some(nb.schedule);
                node_disk_faults[idx] = nb.disk_faults;
                node_base_seeds[idx] = nb.base_seed;
            }
        }

        // Phase 1: Read-only pre-validation across ALL nodes BEFORE mutating
        // any disk or CPU state, draining every dispatched worker reply (#1350).
        let mut preflight_err: Option<anyhow::Error> = None;
        #[cfg(not(target_os = "macos"))]
        let mut preflight_workers: Vec<usize> = Vec::new();
        #[cfg(target_os = "macos")]
        let mut preflight_workers: Vec<(usize, Option<u64>)> = Vec::new();
        #[cfg(target_os = "macos")]
        let mut swap_outgoing_checks: Vec<usize> = Vec::new();
        #[cfg(target_os = "macos")]
        let mut swap_outgoing_has_cps: Vec<bool> = vec![false; node_count];
        #[cfg(target_os = "macos")]
        let mut swap_target_gen: Vec<Option<u64>> = vec![None; node_count];

        for (idx, node) in self.nodes.iter().enumerate() {
            let ncp = &cp.nodes[idx];
            match &node.backend {
                NodeBackend::Local(opt) => {
                    let res = (|| -> Result<()> {
                        let wants_disk =
                            ncp.local_disk_cp.is_some() || ncp.worker_disk_cp.is_some();
                        if wants_disk {
                            let d = node.disk.as_ref().with_context(|| {
                                format!(
                                    "cannot rewind local node {}: no virtual disk attached",
                                    node.cfg.name
                                )
                            })?;
                            if d.is_poisoned() {
                                bail!(
                                    "cannot rewind local node {}: virtual disk lock poisoned",
                                    node.cfg.name
                                );
                            }
                            let dcp_ref = ncp.local_disk_cp.as_ref().or_else(|| {
                                ncp.worker_disk_cp
                                    .and_then(|k| node.disk_checkpoints.get(&k))
                            });
                            if dcp_ref.is_none() {
                                bail!(
                                    "cannot rewind local node {}: disk checkpoint missing",
                                    node.cfg.name
                                );
                            }
                        }
                        if let Some(cp_id) = ncp.machine_cp {
                            let target = if node.vm_gen == ncp.vm_gen
                                && let Some(m) = opt.as_deref()
                            {
                                m
                            } else {
                                node.parked_machines
                                    .get(&ncp.vm_gen)
                                    .map(Box::as_ref)
                                    .with_context(|| {
                                        format!(
                                            "cannot rewind local node {}: checkpointed VM for vm_gen {} missing",
                                            node.cfg.name, ncp.vm_gen
                                        )
                                    })?
                            };
                            target.can_rewind(cp_id)?;
                        }
                        Ok(())
                    })();
                    if let Err(e) = res
                        && preflight_err.is_none()
                    {
                        preflight_err = Some(e);
                    }
                }
                NodeBackend::Worker(w) => {
                    #[cfg(not(target_os = "macos"))]
                    {
                        match w.send(WorkerReq::CanRewind {
                            id: ncp.machine_cp,
                            vm_gen: ncp.vm_gen,
                            disk_cp: ncp.worker_disk_cp,
                        }) {
                            Ok(()) => preflight_workers.push(idx),
                            Err(e) => {
                                if preflight_err.is_none() {
                                    preflight_err = Some(e);
                                }
                            }
                        }
                    }
                    #[cfg(target_os = "macos")]
                    {
                        let needs_owner =
                            ncp.machine_cp.is_some() || ncp.worker_disk_cp.is_some();
                        if !needs_owner {
                            // Crashed node with no disk: active worker stays in
                            // place (deactivating its VM if live).
                            continue;
                        }
                        if node.vm_gen == ncp.vm_gen {
                            match w.send(WorkerReq::CanRewind {
                                id: ncp.machine_cp,
                                vm_gen: ncp.vm_gen,
                                disk_cp: ncp.worker_disk_cp,
                            }) {
                                Ok(()) => preflight_workers.push((idx, None)),
                                Err(e) => {
                                    if preflight_err.is_none() {
                                        preflight_err = Some(e);
                                    }
                                }
                            }
                        } else if let Some(parked_w) = node.parked_workers.get(&ncp.vm_gen) {
                            match parked_w.send(WorkerReq::CanRewind {
                                id: ncp.machine_cp,
                                vm_gen: ncp.vm_gen,
                                disk_cp: ncp.worker_disk_cp,
                            }) {
                                Ok(()) => {
                                    preflight_workers.push((idx, Some(ncp.vm_gen)));
                                    swap_target_gen[idx] = Some(ncp.vm_gen);
                                }
                                Err(e) => {
                                    if preflight_err.is_none() {
                                        preflight_err = Some(e);
                                    }
                                }
                            }
                            match w.send(WorkerReq::HasCheckpoints) {
                                Ok(()) => swap_outgoing_checks.push(idx),
                                Err(e) => {
                                    if preflight_err.is_none() {
                                        preflight_err = Some(e);
                                    }
                                }
                            }
                        } else if preflight_err.is_none() {
                            preflight_err = Some(anyhow!(
                                "cannot rewind macOS node {}: checkpointed worker for vm_gen {} missing",
                                node.cfg.name,
                                ncp.vm_gen
                            ));
                        }
                    }
                }
            }
        }

        // Unconditionally drain all Phase-1 worker replies.
        #[cfg(not(target_os = "macos"))]
        for idx in preflight_workers {
            let node = &self.nodes[idx];
            let NodeBackend::Worker(w) = &node.backend else {
                unreachable!();
            };
            let res = match w.recv() {
                Err(e) => Err(e),
                Ok(WorkerResp::ResultUnit(r)) => r.with_context(|| {
                    format!("validating rewind on cluster node {}", node.cfg.name)
                }),
                Ok(_) => Err(anyhow!(
                    "unexpected response to CanRewind from node {}",
                    node.cfg.name
                )),
            };
            if let Err(e) = res
                && preflight_err.is_none()
            {
                preflight_err = Some(e);
            }
        }
        #[cfg(target_os = "macos")]
        {
            for (idx, parked_gen) in preflight_workers {
                let node = &self.nodes[idx];
                let w = match parked_gen {
                    Some(g) => node
                        .parked_workers
                        .get(&g)
                        .expect("parked worker validated above"),
                    None => match &node.backend {
                        NodeBackend::Worker(w) => w,
                        NodeBackend::Local(_) => unreachable!(),
                    },
                };
                let res = match w.recv() {
                    Err(e) => Err(e),
                    Ok(WorkerResp::ResultUnit(r)) => r.with_context(|| {
                        format!("validating rewind on cluster node {}", node.cfg.name)
                    }),
                    Ok(_) => Err(anyhow!(
                        "unexpected response to CanRewind from node {}",
                        node.cfg.name
                    )),
                };
                if let Err(e) = res
                    && preflight_err.is_none()
                {
                    preflight_err = Some(e);
                }
            }
            for idx in swap_outgoing_checks {
                let node = &self.nodes[idx];
                let NodeBackend::Worker(w) = &node.backend else {
                    unreachable!();
                };
                let res = match w.recv() {
                    Err(e) => Err(e),
                    Ok(WorkerResp::ResultBool(r)) => r.with_context(|| {
                        format!("checking checkpoints on outgoing node {}", node.cfg.name)
                    }),
                    Ok(_) => Err(anyhow!(
                        "unexpected response to HasCheckpoints from node {}",
                        node.cfg.name
                    )),
                };
                match res {
                    Ok(has_cps) => swap_outgoing_has_cps[idx] = has_cps,
                    Err(e) => {
                        if preflight_err.is_none() {
                            preflight_err = Some(e);
                        }
                    }
                }
            }
        }
        if let Some(err) = preflight_err {
            return Err(err);
        }

        // Phase 2: All nodes validated. On macOS, swap any parked target
        // workers into `node.backend` infallibly (parking or shutting down the
        // outgoing worker according to `swap_outgoing_has_cps`).
        let mut any_committed = false;
        let mut any_rollback_failed = false;
        #[cfg(target_os = "macos")]
        for (idx, target_gen) in swap_target_gen.into_iter().enumerate() {
            if let Some(vg) = target_gen {
                any_committed = true;
                let node = &mut self.nodes[idx];
                let target_w = node
                    .parked_workers
                    .remove(&vg)
                    .expect("parked worker validated in Phase 1");
                let old_gen = node.vm_gen;
                let old_backend =
                    std::mem::replace(&mut node.backend, NodeBackend::Worker(target_w));
                let NodeBackend::Worker(old_w) = old_backend else {
                    unreachable!();
                };
                if swap_outgoing_has_cps[idx] {
                    node.parked_workers.insert(old_gen, old_w);
                } else {
                    drop(old_w);
                }
                node.vm_gen = vg;
            }
        }

        // Dispatch Worker rewinds concurrently first, recording every
        // dispatched worker so all replies are drained unconditionally (#1350).
        let mut first_err: Option<anyhow::Error> = None;
        let mut dispatched_workers: Vec<usize> = Vec::new();
        for (idx, node) in self.nodes.iter().enumerate() {
            if let NodeBackend::Worker(w) = &node.backend {
                let ncp = &cp.nodes[idx];
                #[cfg(target_os = "macos")]
                let req_vm_gen = if ncp.machine_cp.is_some() || ncp.worker_disk_cp.is_some() {
                    ncp.vm_gen
                } else {
                    node.vm_gen
                };
                #[cfg(not(target_os = "macos"))]
                let req_vm_gen = ncp.vm_gen;
                match w.send(WorkerReq::Rewind {
                    id: ncp.machine_cp,
                    vm_gen: req_vm_gen,
                    disk_cp: ncp.worker_disk_cp,
                    schedule: node_schedules[idx].clone(),
                    disk_faults: node_disk_faults[idx],
                }) {
                    Ok(()) => dispatched_workers.push(idx),
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                        break;
                    }
                }
            }
        }

        let mut stats = RewindStats::default();

        // Rewind Local nodes inline while workers run concurrently. Rewind the
        // VM BEFORE rewinding the disk or swapping parked machines (#1350).
        if first_err.is_none() {
            for (idx, node) in self.nodes.iter_mut().enumerate() {
                let ncp = &cp.nodes[idx];
                if let NodeBackend::Local(opt) = &mut node.backend {
                    let local_res = (|| -> Result<()> {
                        match ncp.machine_cp {
                            Some(cp_id) => {
                                let is_active = node.vm_gen == ncp.vm_gen && opt.is_some();
                                let rewritten = if is_active {
                                    opt.as_deref_mut()
                                        .expect("checked active above")
                                        .rewind_local(cp_id)?
                                } else {
                                    node.parked_machines
                                        .get_mut(&ncp.vm_gen)
                                        .expect("validated parked vm_gen in Phase 1")
                                        .rewind_local(cp_id)?
                                };
                                if !is_active {
                                    let parked = node
                                        .parked_machines
                                        .remove(&ncp.vm_gen)
                                        .expect("validated parked vm_gen in Phase 1");
                                    if let Some(prev) = opt.take()
                                        && prev.has_checkpoints()
                                    {
                                        node.parked_machines.insert(node.vm_gen, prev);
                                    }
                                    *opt = Some(parked);
                                    node.vm_gen = ncp.vm_gen;
                                }
                                let m = opt.as_deref_mut().expect("active machine installed");
                                if let Some(d) = &node.disk {
                                    m.set_disk(d.clone());
                                }
                                if let Some(sched) = node_schedules[idx].clone() {
                                    m.set_schedule(sched);
                                }
                                node.meta = Some(NodeMeta::from_machine(m));
                                stats.pages_rewritten += rewritten;
                                stats.nodes_rewound += 1;
                            }
                            None => {
                                if let Some(m) = opt.take()
                                    && m.has_checkpoints()
                                {
                                    node.parked_machines.insert(node.vm_gen, m);
                                }
                                node.vm_gen = ncp.vm_gen;
                                node.meta = None;
                            }
                        }

                        // Commit infallible disk rewind and fault settings after VM rewind succeeds.
                        let dcp_ref = ncp.local_disk_cp.as_ref().or_else(|| {
                            ncp.worker_disk_cp
                                .and_then(|k| node.disk_checkpoints.get(&k))
                        });
                        if let (Some(d), Some(dcp)) = (&node.disk, dcp_ref)
                            && let Ok(mut g) = d.lock()
                        {
                            g.rewind(dcp);
                            if let Some(df) = node_disk_faults[idx] {
                                g.set_faults(df);
                            }
                        } else if let Some(df) = node_disk_faults[idx]
                            && let Some(d) = &node.disk
                            && let Ok(mut g) = d.lock()
                        {
                            g.set_faults(df);
                        }
                        Ok(())
                    })();
                    match local_res {
                        Ok(()) => any_committed = true,
                        Err(e) => {
                            if format!("{e:#}")
                                .contains(crate::checkpoint::REWIND_ROLLBACK_FAILED_MARKER)
                            {
                                any_rollback_failed = true;
                            }
                            first_err = Some(e);
                            break;
                        }
                    }
                }
            }
        }

        // Unconditionally collect EVERY dispatched Worker rewind reply so no
        // unread reply can ever be left behind in a worker pipe (#1350).
        let mut worker_metas: Vec<Option<(Option<NodeMeta>, usize)>> = vec![None; node_count];
        for idx in dispatched_workers {
            let node = &self.nodes[idx];
            let NodeBackend::Worker(w) = &node.backend else {
                unreachable!();
            };
            let reply_res = match w.recv() {
                Err(e) => Err(e),
                Ok(WorkerResp::Rewound(res)) => {
                    res.with_context(|| format!("rewinding cluster node {}", node.cfg.name))
                }
                Ok(_) => Err(anyhow!(
                    "unexpected response to Rewind from node {}",
                    node.cfg.name
                )),
            };
            match reply_res {
                Ok(pair) => {
                    any_committed = true;
                    worker_metas[idx] = Some(pair);
                }
                Err(e) => {
                    if format!("{e:#}")
                        .contains(crate::checkpoint::REWIND_ROLLBACK_FAILED_MARKER)
                    {
                        any_rollback_failed = true;
                    }
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if let Some(err) = first_err {
            if any_committed || any_rollback_failed {
                self.poisoned = Some(format!("mid-commit rewind failure: {err:#}"));
            }
            return Err(err);
        }

        for (idx, node) in self.nodes.iter_mut().enumerate() {
            if let Some((meta, rewritten)) = worker_metas[idx].take() {
                node.meta = meta;
                stats.pages_rewritten += rewritten;
                if node.meta.is_some() {
                    stats.nodes_rewound += 1;
                }
            }
            let ncp = &cp.nodes[idx];
            node.cluster_ns = ncp.cluster_ns;
            node.boot_cluster_ns = ncp.boot_cluster_ns;
            node.local_base_ns = ncp.local_base_ns;
            node.clock_drift_ppm = ncp.clock_drift_ppm;
            node.boot_count = ncp.boot_count;
            #[cfg(not(target_os = "macos"))]
            {
                node.vm_gen = ncp.vm_gen;
            }
            node.step_base = ncp.step_base;
            node.exited = ncp.exited;
            node.paused = ncp.paused;
            node.reset_switches_next = ncp.reset_switches_next;
            node.reset_io_next = ncp.reset_io_next;
            node.last_stop = ncp.last_stop;
            node.pending_rx = ncp.pending_rx.clone();
            node.pending_vsock_responses = ncp.pending_vsock_responses.clone();
            node.coverage_carry = ncp.coverage_carry.clone();
            node.carry_gen = node.carry_gen.wrapping_add(1);
            node.syscall_clear_gen = node.syscall_clear_gen.wrapping_add(1);
            node.cfg.base_seed = node_base_seeds[idx];
            node.active_schedule = node_schedules[idx]
                .clone()
                .unwrap_or_else(|| ncp.active_schedule.clone());
        }

        self.switch = NetSwitch::restore(cp_switch_config, cp_switch);
        self.switch.set_dynamic_faults(cp_dynamic_faults);
        self.switch.set_coverage(cp_switch_coverage);
        self.cluster_ns = cp_cluster_ns;
        self.cluster_step = cp_cluster_step;
        if let Some(b) = branch {
            let mut any_irreversible = true;
            if let Err(err) = self.branch_switch(b, obs, &mut any_irreversible) {
                self.poisoned = Some(format!(
                    "mid-commit branch_switch failure during rewind: {err:#}"
                ));
                return Err(err);
            }
        }
        Ok(stats)
    }

    /// Applies `branch` where the cluster is, with no checkpoint and no
    /// rewind: from here on each node runs under the branch's schedule and
    /// reseeded RNG, and the switch under its seed, faults and BUGGIFY, as
    /// [`Cluster::rewind_with_branch`] to a checkpoint taken here would.
    /// Running a lineage of branches this way from one checkpoint goes
    /// through the same states every time, and leaves no checkpoint behind.
    pub fn branch_in_place(&mut self, branch: &BranchConfig) -> Result<()> {
        self.branch_in_place_inner(branch, None)
    }

    /// Like [`Cluster::branch_in_place`], but delivers all committed immediate
    /// and zero-delay branch fault events to `obs` (#1552).
    pub fn branch_in_place_observed(
        &mut self,
        branch: &BranchConfig,
        obs: &mut dyn ClusterObserver,
    ) -> Result<()> {
        self.branch_in_place_inner(branch, Some(obs))
    }

    fn branch_in_place_inner(
        &mut self,
        branch: &BranchConfig,
        obs: Option<&mut dyn ClusterObserver>,
    ) -> Result<()> {
        self.ensure_not_poisoned()?;
        branch
            .validate_no_nested_apply_branch()
            .map_err(|msg| anyhow!("{msg}"))?;
        let prev_base_seeds: Vec<u64> = self.nodes.iter().map(|n| n.cfg.base_seed).collect();
        let prev_active_schedules: Vec<rewind_trace::schedule::Schedule> =
            self.nodes.iter().map(|n| n.active_schedule.clone()).collect();
        let prev_switch_cfg = self.switch.config().clone();
        let prev_switch = self.switch.snapshot();
        let prev_dynamic_faults = self.switch.dynamic_faults().to_vec();
        let prev_switch_cov = self.switch.coverage().cloned();
        let prev_cluster_step = self.cluster_step;
        let prev_node_state: Vec<(bool, u64, i32)> = self
            .nodes
            .iter()
            .map(|n| (n.paused, n.local_base_ns, n.clock_drift_ppm))
            .collect();

        let mut any_irreversible = false;
        let res = (|| -> Result<()> {
            for (idx, node) in self.nodes.iter_mut().enumerate() {
                let at_step = node.meta.as_ref().map_or(0, |m| m.step);
                let nb = NodeBranch::new(branch, idx, at_step, node.cfg.base_seed);
                // Mark irreversible BEFORE calling set_branch so a lost worker
                // ACK or a disk-fault mutation on a crashed local node still
                // poisons fail-closed (#1586).
                let touches_vm_or_disk = match &node.backend {
                    NodeBackend::Local(opt) => {
                        opt.is_some() || (nb.disk_faults.is_some() && node.disk.is_some())
                    }
                    NodeBackend::Worker(_) => true,
                };
                if touches_vm_or_disk {
                    any_irreversible = true;
                }
                node.cfg.base_seed = nb.base_seed;
                node.set_branch(nb.schedule, nb.disk_faults)?;
            }
            self.branch_switch(branch, obs, &mut any_irreversible)
        })();
        if let Err(err) = res {
            // Always restore switch and reversible per-node state so an
            // earlier immediate fault (e.g. Pause) never remains active
            // without its event reaching the observer (#1572).
            self.switch = NetSwitch::restore(prev_switch_cfg, prev_switch);
            self.switch.set_dynamic_faults(prev_dynamic_faults);
            self.switch.set_coverage(prev_switch_cov);
            self.cluster_step = prev_cluster_step;
            for (idx, node) in self.nodes.iter_mut().enumerate() {
                node.cfg.base_seed = prev_base_seeds[idx];
                node.active_schedule = prev_active_schedules[idx].clone();
                let (paused, local_base_ns, clock_drift_ppm) = prev_node_state[idx];
                node.paused = paused;
                node.local_base_ns = local_base_ns;
                node.clock_drift_ppm = clock_drift_ppm;
            }
            if any_irreversible {
                self.poisoned = Some(format!("mid-commit branch_in_place failure: {err:#}"));
            }
            return Err(err);
        }
        Ok(())
    }

    /// The switch's part of a branch, at the cluster's time now.
    fn branch_switch(
        &mut self,
        b: &BranchConfig,
        obs: Option<&mut dyn ClusterObserver>,
        any_irreversible: &mut bool,
    ) -> Result<()> {
        b.validate_no_nested_apply_branch()
            .map_err(|msg| anyhow!("{msg}"))?;
        let switch_seed = mix64(b.seed ^ b.schedule.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let effective_jitter = b.jitter_ns.or(
            if b.schedule != 0 && self.config.network.jitter_ns == 0 {
                Some(self.config.network.latency_ns / 4)
            } else {
                None
            },
        );
        self.switch.reconfigure_for_branch(
            self.cluster_ns,
            switch_seed,
            b.fault_window.clone(),
            effective_jitter,
            b.nemesis.clone(),
            b.buggify_enabled,
            &b.link_overrides,
        );
        let any_live_vm = self.nodes.iter().any(|n| match &n.backend {
            NodeBackend::Local(opt) => opt.is_some(),
            NodeBackend::Worker(_) => true,
        });
        if b.buggify_enabled {
            if any_live_vm {
                *any_irreversible = true;
            }
            self.reset_buggify_sites()?;
        }
        if any_live_vm {
            *any_irreversible = true;
        }
        self.push_buggify()?;
        for &(hash, active) in &b.force_buggify {
            if any_live_vm {
                *any_irreversible = true;
            }
            self.force_buggify_site(hash, active)?;
        }
        if !b.faults.is_empty() || !b.delayed_faults.is_empty() {
            let mut net_events = Vec::new();
            let at_ns = self.cluster_ns;
            let max_crashed = b.nemesis.as_ref().map(|n| n.max_crashed);
            let mut applied_immediate = false;
            for kind in &b.faults {
                if matches!(kind, FaultKind::Crash { .. })
                    && max_crashed.is_some_and(|cap| self.switch.crashed_count() >= cap)
                {
                    continue;
                }
                let mut hooks = ClusterFaultHooks {
                    nodes: &mut self.nodes,
                    cluster_ns: self.cluster_ns,
                    min_skew_ns: self.min_skew_ns,
                    dirty_log: self.dirty_log,
                };
                let actions = self.switch.apply_immediate_fault_with(
                    at_ns,
                    kind,
                    &mut net_events,
                    &mut hooks,
                )?;
                if matches!(kind, FaultKind::Crash { .. } | FaultKind::Restart { .. }) {
                    *any_irreversible = true;
                }
                for action in actions {
                    self.apply_fault_action(action, at_ns, &mut net_events)?;
                }
                applied_immediate = true;
            }
            for &(delay_ns, ref kind) in &b.delayed_faults {
                if delay_ns == 0 {
                    if matches!(kind, FaultKind::Crash { .. })
                        && max_crashed.is_some_and(|cap| self.switch.crashed_count() >= cap)
                    {
                        continue;
                    }
                    let mut hooks = ClusterFaultHooks {
                        nodes: &mut self.nodes,
                        cluster_ns: self.cluster_ns,
                        min_skew_ns: self.min_skew_ns,
                        dirty_log: self.dirty_log,
                    };
                    let actions = self.switch.apply_immediate_fault_with(
                        at_ns,
                        kind,
                        &mut net_events,
                        &mut hooks,
                    )?;
                    if matches!(kind, FaultKind::Crash { .. } | FaultKind::Restart { .. }) {
                        *any_irreversible = true;
                    }
                    for action in actions {
                        self.apply_fault_action(action, at_ns, &mut net_events)?;
                    }
                    applied_immediate = true;
                } else {
                    self.switch
                        .schedule_dynamic_fault(at_ns.saturating_add(delay_ns), kind.clone());
                }
            }
            let _ = applied_immediate;
            if let Some(obs) = obs {
                self.flush_net_events(&mut net_events, obs);
            }
        }
        // Always bump `cluster_step` by 1 on a committed branch mutation so
        // step-pinned `FaultKind::ApplyBranch` replay and keyframe
        // `next_pinned_fault_idx` boundaries match `apply_fault_now` even when
        // the branch carries no immediate faults.
        self.cluster_step += 1;
        Ok(())
    }

    /// Returns BLAKE3 hashes of every live node's full guest physical RAM (for
    /// rewind bit-for-bit RAM equivalence tests).
    pub fn ram_hashes(&self) -> Result<Vec<Option<[u8; 32]>>> {
        for node in &self.nodes {
            if let NodeBackend::Worker(w) = &node.backend {
                w.send(WorkerReq::RamHash)?;
            }
        }
        let mut out = Vec::with_capacity(self.nodes.len());
        for node in &self.nodes {
            match &node.backend {
                NodeBackend::Local(opt) => out.push(opt.as_deref().map(Machine::ram_hash)),
                NodeBackend::Worker(w) => match w.recv()? {
                    WorkerResp::RamHash(h) => out.push(h),
                    _ => bail!("unexpected response to RamHash from node {}", node.cfg.name),
                },
            }
        }
        Ok(out)
    }

    /// Rolls the live cluster back in place to the state at the end of `chain`
    /// (full cluster keyframe first, target last).
    ///
    /// Live nodes whose `boot_count` matches the target snapshot and whose VM
    /// has dirty logging enabled roll back in place via
    /// [`Machine::restore_in_place`], rewriting only pages dirtied since the
    /// snapshot without tearing down the VM or respawning worker processes.
    /// Nodes that were crashed or on a different `boot_count` perform a full
    /// restore inside their existing worker.
    pub fn restore_in_place(
        &mut self,
        chain: &[ClusterKeyframe],
        pages: &(dyn Pages + Sync),
        node_traces: &[Vec<(u64, Vec<u8>)>],
    ) -> Result<RestoreStats> {
        self.ensure_not_poisoned()?;
        let last = chain.last().context("restoring from no cluster keyframes")?;
        if last.nodes.len() != self.nodes.len() {
            bail!(
                "cluster keyframe has {} nodes, cluster has {}",
                last.nodes.len(),
                self.nodes.len()
            );
        }
        if let Some(sc) = &last.switch_config
            && sc.node_count != self.nodes.len()
        {
            bail!(
                "cluster keyframe switch_config has {} nodes, cluster has {}",
                sc.node_count,
                self.nodes.len()
            );
        }

        let mut stats = RestoreStats::default();

        // Phase 1a: Stage every fallible disk restore (including `Clear` for
        // diskless targets so an intervening restore's disk is detached, #1160)
        // BEFORE mutating any node's guest RAM, CPU state, cluster clock, or
        // virtual switch.
        let mut staged_disks: Vec<Option<(bool, Option<StagedWorkerDisk>)>> =
            (0..self.nodes.len()).map(|_| None).collect();
        for (idx, node) in self.nodes.iter_mut().enumerate() {
            let last_nk = &last.nodes[idx];
            match node.stage_disk_restore(last_nk.disk.clone(), pages) {
                Ok(local_staged) => {
                    staged_disks[idx] = Some((true, local_staged));
                }
                Err(e) => {
                    for (prev_idx, entry) in staged_disks.iter_mut().enumerate() {
                        if entry.take().is_some() {
                            self.nodes[prev_idx].discard_staged_disk();
                        }
                    }
                    return Err(e);
                }
            }
        }

        let mut worker_staged_in_place: Vec<bool> = vec![false; self.nodes.len()];
        let mut local_staged_in_place: Vec<Option<(crate::checkpoint::StagedInPlaceRestore, bool, bool)>> =
            (0..self.nodes.len()).map(|_| None).collect();
        let discard_all_staged = |nodes: &mut [LiveNode],
                                  disks: &mut [Option<(bool, Option<StagedWorkerDisk>)>],
                                  w_in_place: &mut [bool],
                                  l_in_place: &mut [Option<(
            crate::checkpoint::StagedInPlaceRestore,
            bool,
            bool,
        )>]| {
            for (i, entry) in disks.iter_mut().enumerate() {
                if entry.take().is_some() {
                    nodes[i].discard_staged_disk();
                }
            }
            for (i, staged) in w_in_place.iter_mut().enumerate() {
                if *staged {
                    *staged = false;
                    if let NodeBackend::Worker(w) = &nodes[i].backend
                        && w.send(WorkerReq::DiscardStagedRestoreInPlace).is_ok()
                    {
                        let _ = w.recv();
                    }
                }
            }
            for entry in l_in_place.iter_mut() {
                *entry = None;
            }
        };

        // Pre-build worker restore requests BEFORE sending any message so a
        // page-source error never leaves another worker with an unread reply.
        // Live reusable nodes take the O(dirty-pages) StageRestoreInPlace path
        // (negotiating only needed hashes when `Pages::store_path()` is absent,
        // #1130); crashed, Origin::Boot, or boot-changed nodes take Full restore
        // in Phase 2 (#1065, #1125).
        let mut inplace_stage_dispatches: Vec<(usize, WorkerReq)> = Vec::new();
        struct FullWorkerPlan {
            idx: usize,
            was_live: bool,
            req: WorkerReq,
        }
        let mut full_worker_vm_gens: Vec<Option<u64>> = vec![None; self.nodes.len()];
        let mut full_dispatches: Vec<FullWorkerPlan> = Vec::new();
        for (idx, full_vm_gen_slot) in full_worker_vm_gens.iter_mut().enumerate() {
            if matches!(self.nodes[idx].backend, NodeBackend::Worker(_)) {
                let last_nk = &last.nodes[idx];
                if last_nk.keyframe.is_some() {
                    let node_chain = extract_node_chain(chain, idx, last_nk.boot_count);
                    if node_chain.is_empty() {
                        let name = self.nodes[idx].cfg.name.clone();
                        discard_all_staged(
                            &mut self.nodes,
                            &mut staged_disks,
                            &mut worker_staged_in_place,
                            &mut local_staged_in_place,
                        );
                        bail!("missing keyframe chain for cluster node {name}");
                    }
                    // Always strip boot-time disk config so the snapshot's
                    // `last_nk.disk` is authoritative (even when `None`, #1159).
                    let mut m_cfg = strip_disk_config(&self.nodes[idx].cfg.config);
                    if let Some(sched) = last.node_schedules.get(idx) {
                        m_cfg.schedule = sched.clone();
                    }
                    let eff_base_seed = last
                        .node_base_seeds
                        .get(idx)
                        .copied()
                        .unwrap_or(self.config.nodes[idx].base_seed);
                    if last_nk.boot_count > 1 {
                        m_cfg.seed = reboot_seed(eff_base_seed, last_nk.boot_count);
                    }
                    let trace = node_traces
                        .get(idx)
                        .map_or_else(Vec::new, |t| boot_local_trace(t, last_nk.step_base));
                    let can_reuse = self.dirty_log == DirtyLog::On
                        && self.nodes[idx].boot_count == last_nk.boot_count
                        && self.nodes[idx]
                            .meta
                            .as_ref()
                            .is_some_and(|m| m.can_restore_in_place);
                    if can_reuse {
                        // When `Pages` is an in-memory implementation without a
                        // `store_path`, ask the worker which dirty hashes it
                        // actually needs so clean workers do 0 `pages.get` calls (#1130).
                        let page_source = if let Some(sp) = pages.store_path() {
                            PageSource::StorePath(sp.to_path_buf())
                        } else {
                            let needed_res: Result<Vec<[u8; 32]>> = {
                                let NodeBackend::Worker(w) = &self.nodes[idx].backend else {
                                    unreachable!();
                                };
                                w.send(WorkerReq::NeededInPlaceHashes {
                                    chain: node_chain.clone(),
                                })?;
                                match w.recv()? {
                                    WorkerResp::NeededHashes(r) => r,
                                    _ => Err(anyhow!(
                                        "unexpected response to NeededInPlaceHashes from node {}",
                                        self.nodes[idx].cfg.name
                                    )),
                                }
                            };
                            let needed = match needed_res {
                                Ok(h) => h,
                                Err(e) => {
                                    discard_all_staged(
                                        &mut self.nodes,
                                        &mut staged_disks,
                                        &mut worker_staged_in_place,
                                        &mut local_staged_in_place,
                                    );
                                    return Err(e);
                                }
                            };
                            let mut mem = MemPages::default();
                            let mut buf = vec![0u8; crate::layout::PAGE_SIZE];
                            for h in needed {
                                if let Err(e) = pages.get(&h, &mut buf) {
                                    discard_all_staged(
                                        &mut self.nodes,
                                        &mut staged_disks,
                                        &mut worker_staged_in_place,
                                        &mut local_staged_in_place,
                                    );
                                    return Err(e);
                                }
                                mem.pages.insert(h, buf.clone());
                            }
                            PageSource::Inline(mem)
                        };
                        inplace_stage_dispatches.push((
                            idx,
                            WorkerReq::StageRestoreInPlace {
                                chain: node_chain,
                                pages: page_source,
                                trace,
                                schedule: Some(m_cfg.schedule.clone()),
                                idle: last_nk.idle,
                                net_rx_pending: last_nk.net_rx_pending,
                            },
                        ));
                    } else {
                        let page_source = match build_page_source(&node_chain, pages) {
                            Ok(ps) => ps,
                            Err(e) => {
                                discard_all_staged(
                                    &mut self.nodes,
                                    &mut staged_disks,
                                    &mut worker_staged_in_place,
                                    &mut local_staged_in_place,
                                );
                                return Err(e);
                            }
                        };
                        let was_live =
                            self.nodes[idx].meta.is_some() || !self.checkpoints.is_empty();
                        let new_vm_gen = self.nodes[idx].alloc_vm_gen();
                        *full_vm_gen_slot = Some(new_vm_gen);
                        #[cfg(target_os = "macos")]
                        let req = WorkerReq::Restore {
                            config: Box::new(m_cfg),
                            chain: node_chain,
                            pages: page_source,
                            trace,
                            dirty_log: self.dirty_log,
                            idle: last_nk.idle,
                            net_rx_pending: last_nk.net_rx_pending,
                            vm_gen: new_vm_gen,
                        };
                        #[cfg(not(target_os = "macos"))]
                        let req = WorkerReq::StageRestoreFull {
                            config: Box::new(m_cfg),
                            chain: node_chain,
                            pages: page_source,
                            trace,
                            dirty_log: self.dirty_log,
                            idle: last_nk.idle,
                            net_rx_pending: last_nk.net_rx_pending,
                            vm_gen: new_vm_gen,
                        };
                        full_dispatches.push(FullWorkerPlan { idx, was_live, req });
                    }
                }
            }
        }

        // Phase 1b: Stage all O(dirty-pages) InPlace restores concurrently on
        // workers and inline on local nodes WITHOUT mutating any guest RAM/CPU.
        let mut first_err: Option<anyhow::Error> = None;
        let mut stage_pending: Vec<usize> = Vec::with_capacity(inplace_stage_dispatches.len());
        for (idx, req) in inplace_stage_dispatches {
            let NodeBackend::Worker(w) = &self.nodes[idx].backend else {
                unreachable!("dispatched entry is always a worker");
            };
            match w.send(req) {
                Ok(()) => stage_pending.push(idx),
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                    break;
                }
            }
        }
        if first_err.is_none() {
            for (idx, node) in self.nodes.iter_mut().enumerate() {
                let NodeBackend::Local(opt) = &mut node.backend else {
                    continue;
                };
                let last_nk = &last.nodes[idx];
                if last_nk.keyframe.is_none() {
                    continue;
                }
                let can_reuse = self.dirty_log == DirtyLog::On
                    && node.boot_count == last_nk.boot_count
                    && opt.as_ref().is_some_and(|m| m.can_restore_in_place());
                if !can_reuse {
                    continue;
                }
                let node_chain = extract_node_chain(chain, idx, last_nk.boot_count);
                let trace = node_traces
                    .get(idx)
                    .map_or_else(Vec::new, |t| boot_local_trace(t, last_nk.step_base));
                let m = opt.as_mut().expect("checked live above");
                let chain_refs: Vec<&Keyframe> = node_chain.iter().collect();
                match m.stage_restore_in_place(&chain_refs, pages, &trace).with_context(|| {
                    format!("staging in-place restore for cluster node {}", node.cfg.name)
                }) {
                    Ok(mut staged) => {
                        staged.schedule = Some(
                            last.node_schedules
                                .get(idx)
                                .cloned()
                                .unwrap_or_else(|| node.cfg.config.schedule.clone()),
                        );
                        local_staged_in_place[idx] = Some((staged, last_nk.idle, last_nk.net_rx_pending));
                    }
                    Err(e) => {
                        first_err = Some(e);
                        break;
                    }
                }
            }
        }
        // Drain every dispatched StageRestoreInPlace reply unconditionally (#858).
        for idx in stage_pending {
            let node = &self.nodes[idx];
            let NodeBackend::Worker(w) = &node.backend else {
                unreachable!("pending entry is always a worker");
            };
            let reply_res = match w.recv() {
                Err(e) => Err(e),
                Ok(WorkerResp::ResultUnit(res)) => match res.with_context(|| {
                    format!("staging in-place restore for cluster node {}", node.cfg.name)
                }) {
                    Ok(()) => {
                        worker_staged_in_place[idx] = true;
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
                Ok(_) => Err(anyhow!(
                    "unexpected response to StageRestoreInPlace from node {}",
                    node.cfg.name
                )),
            };
            if let Err(e) = reply_res
                && first_err.is_none()
            {
                first_err = Some(e);
            }
        }
        if let Some(err) = first_err {
            discard_all_staged(
                &mut self.nodes,
                &mut staged_disks,
                &mut worker_staged_in_place,
                &mut local_staged_in_place,
            );
            return Err(err);
        }

        // Phase 2: Stage/execute Full restores while keeping every live VM
        // untouched until all siblings succeed (#1065, #1125):
        // - On macOS HVF (1 VM/process), live workers restore into fresh
        //   replacement worker subprocesses and swap only in Phase 3; crashed
        //   workers restore in place and drop on error.
        // - On Linux KVM (many VMs/process), workers stage into `staged_full`
        //   without replacing `machine` until Phase 3 CommitStagedRestoreFull.
        #[cfg(target_os = "macos")]
        struct MacosLocalBackup {
            idx: usize,
            kf: Keyframe,
            pages: MemPages,
            encoders: EncodersPair,
            disk: Option<Arc<Mutex<crate::disk::VirtualDisk>>>,
            cfg: Config,
            state: crate::checkpoint::LocalMachineBackupState,
            old_meta: Option<NodeMeta>,
        }
        #[cfg(target_os = "macos")]
        let restore_macos_local_backups =
            |nodes: &mut [LiveNode], backups: Vec<MacosLocalBackup>, dirty_log: DirtyLog| {
                for b in backups {
                    if let Ok(mut restored_old) =
                        Machine::restore(&b.cfg, &[b.kf], &b.pages, &[], dirty_log)
                    {
                        restored_old.restore_local_backup_state(b.state);
                        restored_old.set_encoders(b.encoders.0, b.encoders.1);
                        if let Some(d) = b.disk {
                            restored_old.set_disk(d);
                        }
                        nodes[b.idx].meta =
                            b.old_meta.or_else(|| Some(NodeMeta::from_machine(&restored_old)));
                        if let NodeBackend::Local(opt) = &mut nodes[b.idx].backend {
                            *opt = Some(Box::new(restored_old));
                        }
                    }
                }
            };

        #[cfg(target_os = "macos")]
        let mut replacement_workers: Vec<(usize, NodeWorker, NodeMeta)> = Vec::new();
        #[cfg(target_os = "macos")]
        let mut crashed_full_metas: Vec<(usize, NodeMeta)> = Vec::new();
        #[cfg(target_os = "macos")]
        let mut macos_local_backups: Vec<MacosLocalBackup> = Vec::new();
        #[cfg(not(target_os = "macos"))]
        let mut linux_staged_full: Vec<usize> = Vec::new();
        let mut full_local_machines: Vec<(usize, Machine, NodeMeta)> = Vec::new();

        #[cfg(target_os = "macos")]
        {
            let mut spawned_pending: Vec<(usize, NodeWorker)> = Vec::new();
            let mut in_place_crashed_pending: Vec<usize> = Vec::new();
            for plan in full_dispatches {
                if plan.was_live {
                    match NodeWorker::spawn(plan.idx, self.nodes[plan.idx].cfg.name.clone()) {
                        Ok(w) => match w.send(plan.req) {
                            Ok(()) => spawned_pending.push((plan.idx, w)),
                            Err(e) => {
                                if first_err.is_none() {
                                    first_err = Some(e);
                                }
                                break;
                            }
                        },
                        Err(e) => {
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                            break;
                        }
                    }
                } else {
                    let NodeBackend::Worker(w) = &self.nodes[plan.idx].backend else {
                        unreachable!("dispatched entry is always a worker");
                    };
                    match w.send(plan.req) {
                        Ok(()) => in_place_crashed_pending.push(plan.idx),
                        Err(e) => {
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                            break;
                        }
                    }
                }
            }
            for (idx, w) in spawned_pending {
                let name = &self.nodes[idx].cfg.name;
                let reply_res = match w.recv() {
                    Err(e) => Err(e),
                    Ok(WorkerResp::Meta(res)) => match res
                        .with_context(|| format!("restoring cluster node {name}"))
                    {
                        Ok(meta) => {
                            // Attach target disk onto the replacement worker now so
                            // swapping in Phase 3 is atomic and disk-complete. Never
                            // propagate `?` out of this loop so remaining pending
                            // workers are ALWAYS drained (#1155).
                            let last_nk = &last.nodes[idx];
                            let disk_res: Result<()> = (|| {
                                if let Some(ds) = &last_nk.disk {
                                    let disk_pages = build_disk_page_source(ds, pages)?;
                                    w.send(WorkerReq::StageRestoreDisk {
                                        snap: Some(Box::new(ds.clone())),
                                        pages: disk_pages,
                                        spill_dir: self.nodes[idx].cfg.config.disk_dir.clone(),
                                    })?;
                                    match w.recv()? {
                                        WorkerResp::ResultUnit(r) => r?,
                                        _ => bail!(
                                            "unexpected response to StageRestoreDisk from replacement node {name}"
                                        ),
                                    }
                                    w.send(WorkerReq::CommitStagedDisk)?;
                                    match w.recv()? {
                                        WorkerResp::Unit => Ok(()),
                                        _ => bail!(
                                            "unexpected response to CommitStagedDisk from replacement node {name}"
                                        ),
                                    }
                                } else {
                                    Ok(())
                                }
                            })();
                            match disk_res {
                                Ok(()) => {
                                    replacement_workers.push((idx, w, meta));
                                    Ok(())
                                }
                                Err(e) => Err(e),
                            }
                        }
                        Err(e) => Err(e),
                    },
                    Ok(_) => Err(anyhow!("unexpected response to Restore from node {name}")),
                };
                if let Err(e) = reply_res
                    && first_err.is_none()
                {
                    first_err = Some(e);
                }
            }
            for idx in in_place_crashed_pending {
                let node = &self.nodes[idx];
                let NodeBackend::Worker(w) = &node.backend else {
                    unreachable!("pending entry is always a worker");
                };
                let reply_res = match w.recv() {
                    Err(e) => Err(e),
                    Ok(WorkerResp::Meta(res)) => match res
                        .with_context(|| format!("restoring cluster node {}", node.cfg.name))
                    {
                        Ok(meta) => {
                            crashed_full_metas.push((idx, meta));
                            Ok(())
                        }
                        Err(e) => Err(e),
                    },
                    Ok(_) => Err(anyhow!(
                        "unexpected response to Restore from node {}",
                        node.cfg.name
                    )),
                };
                if let Err(e) = reply_res
                    && first_err.is_none()
                {
                    first_err = Some(e);
                }
            }
        }

        #[cfg(not(target_os = "macos"))]
        {
            let mut full_pending: Vec<usize> = Vec::with_capacity(full_dispatches.len());
            for plan in full_dispatches {
                let _ = plan.was_live;
                let NodeBackend::Worker(w) = &self.nodes[plan.idx].backend else {
                    unreachable!("dispatched entry is always a worker");
                };
                match w.send(plan.req) {
                    Ok(()) => full_pending.push(plan.idx),
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                        break;
                    }
                }
            }
            for idx in full_pending {
                let node = &self.nodes[idx];
                let NodeBackend::Worker(w) = &node.backend else {
                    unreachable!("pending entry is always a worker");
                };
                let reply_res = match w.recv() {
                    Err(e) => Err(e),
                    Ok(WorkerResp::Meta(res)) => match res
                        .with_context(|| format!("staging full restore for cluster node {}", node.cfg.name))
                    {
                        Ok(_) => {
                            linux_staged_full.push(idx);
                            Ok(())
                        }
                        Err(e) => Err(e),
                    },
                    Ok(_) => Err(anyhow!(
                        "unexpected response to StageRestoreFull from node {}",
                        node.cfg.name
                    )),
                };
                if let Err(e) = reply_res
                    && first_err.is_none()
                {
                    first_err = Some(e);
                }
            }
        }

        if first_err.is_none() {
            for (idx, node) in self.nodes.iter_mut().enumerate() {
                let NodeBackend::Local(opt) = &mut node.backend else {
                    continue;
                };
                let last_nk = &last.nodes[idx];
                if last_nk.keyframe.is_none() || local_staged_in_place[idx].is_some() {
                    continue;
                }
                let node_chain = extract_node_chain(chain, idx, last_nk.boot_count);
                // Always strip boot-time disk config so the snapshot's
                // `last_nk.disk` is authoritative (even when `None`, #1159).
                let mut m_cfg = strip_disk_config(&node.cfg.config);
                if let Some(sched) = last.node_schedules.get(idx) {
                    m_cfg.schedule = sched.clone();
                }
                let eff_base_seed = last
                    .node_base_seeds
                    .get(idx)
                    .copied()
                    .unwrap_or(self.config.nodes[idx].base_seed);
                if last_nk.boot_count > 1 {
                    m_cfg.seed = reboot_seed(eff_base_seed, last_nk.boot_count);
                }
                let trace = node_traces
                    .get(idx)
                    .map_or_else(Vec::new, |t| boot_local_trace(t, last_nk.step_base));

                // On macOS HVF (at most 1 VM per process), pre-validate the
                // target chain, pages, CPU state, and guest PV interface BEFORE
                // dropping the live local VM, and keep a complete backup
                // (including the pure-Rust checkpoint tree and origin) until
                // Phase 3 commits so neither a local failure nor a sibling
                // failure loses the VM or its checkpoints (#1125, #1152, #1153).
                #[cfg(target_os = "macos")]
                let preloaded_pages: Option<MemPages> = {
                    let pre_res: Result<MemPages> = (|| {
                        let target_last = node_chain
                            .last()
                            .context("restoring from no keyframes")?;
                        let ram_pages = crate::ram_pages_for_mem_bytes(m_cfg.mem_bytes)?;
                        let ram_len = ram_pages * crate::layout::PAGE_SIZE;
                        let node_refs: Vec<&Keyframe> = node_chain.iter().collect();
                        let final_p =
                            crate::snapshot::validate_keyframe_chain(&node_refs, ram_pages)?;
                        if let Some(old_m) = opt.as_ref() {
                            old_m.validate_state(
                                &target_last.cpu,
                                &target_last.irqchips,
                                &target_last.devices,
                            )?;
                        }
                        let mut mem = MemPages::default();
                        let mut scratch = vec![0u8; crate::layout::PAGE_SIZE];
                        for &(_, h) in &final_p {
                            if *h != crate::snapshot::ZERO_PAGE && !mem.pages.contains_key(h) {
                                pages.get(h, &mut scratch)?;
                                mem.pages.insert(*h, scratch.clone());
                            }
                        }
                        if let Some(shared) = target_last.devices.shared {
                            let base_off = shared
                                .checked_sub(crate::layout::RAM_BASE)
                                .and_then(|o| o.checked_add(crate::pv::SHARED_INTERFACE))
                                .context("keyframe shared page address is outside guest RAM")?;
                            let end_off = base_off
                                .checked_add(4)
                                .context("keyframe shared interface offset overflow")?;
                            if end_off as usize > ram_len {
                                bail!(
                                    "keyframe shared interface offset {base_off:#x} exceeds guest RAM"
                                );
                            }
                            let mut ver = [0u8; 4];
                            for (i, byte) in ver.iter_mut().enumerate() {
                                let off = base_off as usize + i;
                                let page = (off / crate::layout::PAGE_SIZE) as u32;
                                let in_page = off % crate::layout::PAGE_SIZE;
                                *byte = match final_p.binary_search_by_key(&page, |(p, _)| *p) {
                                    Ok(pos) => mem
                                        .pages
                                        .get(final_p[pos].1)
                                        .map_or(0, |buf| buf[in_page]),
                                    Err(_) => 0,
                                };
                            }
                            crate::pv::check_interface(u32::from_le_bytes(ver))?;
                        }
                        Ok(mem)
                    })();
                    match pre_res {
                        Ok(mem) => Some(mem),
                        Err(e) => {
                            first_err = Some(
                                e.context(format!("restoring cluster node {}", node.cfg.name)),
                            );
                            break;
                        }
                    }
                };
                #[cfg(target_os = "macos")]
                if let Some(old_m) = opt.as_mut() {
                    let mut backup_pages = MemPages::default();
                    let backup_kf = old_m.snapshot_non_destructive(&mut backup_pages).ok();
                    let backup_enc = old_m.encoders();
                    let backup_disk = old_m.disk();
                    let backup_state = old_m.take_local_backup_state();
                    let mut backup_cfg = strip_disk_config(&node.cfg.config);
                    if node.boot_count > 1 {
                        backup_cfg.seed = reboot_seed(node.cfg.base_seed, node.boot_count);
                    }
                    let old_meta = node.meta.clone();
                    *opt = None;
                    node.parked_machines.clear();
                    if let Some(kf) = backup_kf {
                        macos_local_backups.push(MacosLocalBackup {
                            idx,
                            kf,
                            pages: backup_pages,
                            encoders: backup_enc,
                            disk: backup_disk,
                            cfg: backup_cfg,
                            state: backup_state,
                            old_meta,
                        });
                    }
                } else {
                    node.parked_machines.clear();
                }
                #[cfg(not(target_os = "macos"))]
                let _ = opt;

                #[cfg(target_os = "macos")]
                let restore_res = Machine::restore(
                    &m_cfg,
                    &node_chain,
                    preloaded_pages.as_ref().expect("preloaded pages on macOS"),
                    &trace,
                    self.dirty_log,
                );
                #[cfg(not(target_os = "macos"))]
                let restore_res =
                    Machine::restore(&m_cfg, &node_chain, pages, &trace, self.dirty_log);

                match restore_res
                    .with_context(|| format!("restoring cluster node {}", node.cfg.name))
                {
                    Ok(mut m) => {
                        m.set_cluster_mode(true);
                        m.set_idle(last_nk.idle, last_nk.net_rx_pending);
                        let meta = NodeMeta::from_machine(&m);
                        full_local_machines.push((idx, m, meta));
                    }
                    Err(e) => {
                        first_err = Some(e);
                        break;
                    }
                }
            }
        }

        if let Some(err) = first_err {
            #[cfg(target_os = "macos")]
            {
                drop(replacement_workers);
                for (idx, _) in crashed_full_metas {
                    if let NodeBackend::Worker(w) = &self.nodes[idx].backend
                        && w.send(WorkerReq::DropMachine).is_ok()
                    {
                        let _ = w.recv();
                    }
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                for idx in linux_staged_full {
                    if let NodeBackend::Worker(w) = &self.nodes[idx].backend
                        && w.send(WorkerReq::DiscardStagedRestoreFull).is_ok()
                    {
                        let _ = w.recv();
                    }
                }
            }
            drop(full_local_machines);
            #[cfg(target_os = "macos")]
            restore_macos_local_backups(&mut self.nodes, macos_local_backups, self.dirty_log);
            discard_all_staged(
                &mut self.nodes,
                &mut staged_disks,
                &mut worker_staged_in_place,
                &mut local_staged_in_place,
            );
            return Err(err);
        }

        // Phase 3a: Commit all fallible in-place restores first, retaining
        // O(dirty-pages) rollback handles for every committed node so if ANY
        // sibling fails commit, EVERY already-committed node reverts cleanly
        // without leaving nodes diverged (#1127, #1151, #1152).
        let old_metas: Vec<Option<NodeMeta>> = self.nodes.iter().map(|n| n.meta.clone()).collect();
        let mut commit_err: Option<anyhow::Error> = None;
        let mut commit_pending: Vec<usize> = Vec::new();
        let mut committed_worker_in_place: Vec<usize> = Vec::new();
        let mut committed_local_in_place: Vec<(usize, crate::checkpoint::InPlaceRollback)> =
            Vec::new();
        for (idx, staged) in worker_staged_in_place.iter_mut().enumerate() {
            if *staged {
                *staged = false;
                let NodeBackend::Worker(w) = &self.nodes[idx].backend else {
                    unreachable!("worker staged entry is always a worker");
                };
                match w.send(WorkerReq::CommitStagedRestoreInPlace) {
                    Ok(()) => commit_pending.push(idx),
                    Err(e) => {
                        if commit_err.is_none() {
                            commit_err = Some(e);
                        }
                    }
                }
            }
        }
        for (idx, entry) in local_staged_in_place.iter_mut().enumerate() {
            if let Some((staged, idle, net_rx_pending)) = entry.take() {
                let node = &mut self.nodes[idx];
                let NodeBackend::Local(Some(m)) = &mut node.backend else {
                    unreachable!("local staged entry always has live machine");
                };
                match m.apply_staged_restore_in_place(staged) {
                    Ok((rewritten, rb)) => {
                        m.set_cluster_mode(true);
                        m.set_idle(idle, net_rx_pending);
                        node.meta = Some(NodeMeta::from_machine(m));
                        stats.in_place_nodes += 1;
                        stats.pages_rewritten += rewritten;
                        committed_local_in_place.push((idx, rb));
                    }
                    Err(e) => {
                        if commit_err.is_none() {
                            commit_err = Some(e);
                        }
                    }
                }
            }
        }
        for idx in commit_pending {
            let node = &mut self.nodes[idx];
            let NodeBackend::Worker(w) = &node.backend else {
                unreachable!("commit pending entry is always a worker");
            };
            let reply_res = match w.recv() {
                Err(e) => Err(e),
                Ok(WorkerResp::RestoredInPlace(res)) => match res.with_context(|| {
                    format!("committing in-place restore for node {}", node.cfg.name)
                }) {
                    Ok((meta, rewritten)) => {
                        node.meta = Some(meta);
                        stats.in_place_nodes += 1;
                        stats.pages_rewritten += rewritten;
                        committed_worker_in_place.push(idx);
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
                Ok(_) => Err(anyhow!(
                    "unexpected response to CommitStagedRestoreInPlace from node {}",
                    node.cfg.name
                )),
            };
            if let Err(e) = reply_res
                && commit_err.is_none()
            {
                commit_err = Some(e);
            }
        }
        if let Some(err) = commit_err {
            for (idx, rb) in committed_local_in_place {
                if let NodeBackend::Local(Some(m)) = &mut self.nodes[idx].backend {
                    m.rollback_in_place(rb);
                }
                self.nodes[idx].meta = old_metas[idx].clone();
            }
            let mut rollback_pending: Vec<usize> = Vec::new();
            for idx in committed_worker_in_place {
                if let NodeBackend::Worker(w) = &self.nodes[idx].backend
                    && w.send(WorkerReq::RollbackInPlace).is_ok()
                {
                    rollback_pending.push(idx);
                }
                self.nodes[idx].meta = old_metas[idx].clone();
            }
            for idx in rollback_pending {
                if let NodeBackend::Worker(w) = &self.nodes[idx].backend {
                    let _ = w.recv();
                }
            }
            #[cfg(target_os = "macos")]
            {
                drop(replacement_workers);
                for (idx, _) in crashed_full_metas {
                    if let NodeBackend::Worker(w) = &self.nodes[idx].backend
                        && w.send(WorkerReq::DropMachine).is_ok()
                    {
                        let _ = w.recv();
                    }
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                for idx in linux_staged_full {
                    if let NodeBackend::Worker(w) = &self.nodes[idx].backend
                        && w.send(WorkerReq::DiscardStagedRestoreFull).is_ok()
                    {
                        let _ = w.recv();
                    }
                }
            }
            drop(full_local_machines);
            #[cfg(target_os = "macos")]
            restore_macos_local_backups(&mut self.nodes, macos_local_backups, self.dirty_log);
            discard_all_staged(
                &mut self.nodes,
                &mut staged_disks,
                &mut worker_staged_in_place,
                &mut local_staged_in_place,
            );
            return Err(err);
        }

        // Phase 3b: All fallible commits succeeded. Release rollback buffers
        // and perform the remaining infallible swaps.
        drop(committed_local_in_place);
        #[cfg(target_os = "macos")]
        drop(macos_local_backups);
        {
            let mut clear_pending: Vec<usize> = Vec::new();
            for idx in committed_worker_in_place {
                if let NodeBackend::Worker(w) = &self.nodes[idx].backend
                    && w.send(WorkerReq::ClearInPlaceRollback).is_ok()
                {
                    clear_pending.push(idx);
                }
            }
            for idx in clear_pending {
                if let NodeBackend::Worker(w) = &self.nodes[idx].backend {
                    let _ = w.recv();
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let mut full_commit_pending: Vec<usize> = Vec::new();
            let mut full_err: Option<anyhow::Error> = None;
            for idx in linux_staged_full {
                let NodeBackend::Worker(w) = &self.nodes[idx].backend else {
                    unreachable!("staged full entry is always a worker");
                };
                match w.send(WorkerReq::CommitStagedRestoreFull) {
                    Ok(()) => full_commit_pending.push(idx),
                    Err(e) => {
                        if full_err.is_none() {
                            full_err = Some(e);
                        }
                    }
                }
            }
            for idx in full_commit_pending {
                let node = &mut self.nodes[idx];
                let NodeBackend::Worker(w) = &node.backend else {
                    unreachable!("full commit pending entry is always a worker");
                };
                let reply_res = match w.recv() {
                    Err(e) => Err(e),
                    Ok(WorkerResp::Meta(res)) => match res.with_context(|| {
                        format!("committing full restore for node {}", node.cfg.name)
                    }) {
                        Ok(meta) => {
                            node.meta = Some(meta);
                            if let Some(vg) = full_worker_vm_gens[idx] {
                                node.vm_gen = vg;
                            }
                            stats.full_restore_nodes += 1;
                            Ok(())
                        }
                        Err(e) => Err(e),
                    },
                    Ok(_) => Err(anyhow!(
                        "unexpected response to CommitStagedRestoreFull from node {}",
                        node.cfg.name
                    )),
                };
                if let Err(e) = reply_res
                    && full_err.is_none()
                {
                    full_err = Some(e);
                }
            }
            if let Some(err) = full_err {
                return Err(err);
            }
        }

        #[cfg(target_os = "macos")]
        {
            for (idx, w, meta) in replacement_workers {
                // Replacement worker already has the target disk attached/absent;
                // drop the old worker subprocess cleanly and clear old staged disk.
                staged_disks[idx] = None;
                self.nodes[idx].backend = NodeBackend::Worker(w);
                self.nodes[idx].meta = Some(meta);
                if let Some(vg) = full_worker_vm_gens[idx] {
                    self.nodes[idx].vm_gen = vg;
                }
                stats.full_restore_nodes += 1;
            }
            for (idx, meta) in crashed_full_metas {
                self.nodes[idx].meta = Some(meta);
                if let Some(vg) = full_worker_vm_gens[idx] {
                    self.nodes[idx].vm_gen = vg;
                }
                stats.full_restore_nodes += 1;
            }
        }
        for (idx, m, meta) in full_local_machines {
            let node = &mut self.nodes[idx];
            let new_vm_gen = node.alloc_vm_gen();
            let NodeBackend::Local(opt) = &mut node.backend else {
                unreachable!("local full entry is always local");
            };
            node.parked_machines.clear();
            node.vm_gen = new_vm_gen;
            *opt = Some(Box::new(m));
            node.meta = Some(meta);
            stats.full_restore_nodes += 1;
        }

        for (idx, node) in self.nodes.iter_mut().enumerate() {
            let last_nk = &last.nodes[idx];
            if last_nk.keyframe.is_none() {
                match &mut node.backend {
                    NodeBackend::Local(opt) => {
                        *opt = None;
                        node.parked_machines.clear();
                    }
                    NodeBackend::Worker(w) => {
                        w.send(WorkerReq::DropMachine)?;
                        match w.recv()? {
                            WorkerResp::Unit => {}
                            _ => bail!(
                                "unexpected response to DropMachine from node {}",
                                node.cfg.name
                            ),
                        }
                    }
                }
                node.meta = None;
                stats.crashed_nodes += 1;
            } else {
                node.parked_machines.clear();
            }
            #[cfg(target_os = "macos")]
            node.parked_workers.clear();
            node.cluster_ns = last_nk.cluster_ns;
            node.boot_cluster_ns = last_nk.boot_cluster_ns;
            node.local_base_ns = last_nk.local_base_ns;
            node.clock_drift_ppm = last_nk.clock_drift_ppm.unwrap_or(node.cfg.clock_drift_ppm);
            node.boot_count = last_nk.boot_count;
            node.step_base = last_nk.step_base;
            node.exited = last_nk.exited;
            node.paused = last_nk.paused;
            node.reset_switches_next = last_nk.reset_switches_next;
            node.reset_io_next = last_nk.reset_io_next;
            node.last_stop = None;
            node.pending_rx = last_nk.pending_rx.iter().cloned().collect();
            node.pending_vsock_responses =
                last_nk.pending_vsock_responses.iter().cloned().collect();
            node.coverage_carry = last_nk.coverage_carry.clone();
            node.carry_gen = node.carry_gen.wrapping_add(1);
            node.syscall_clear_gen = node.syscall_clear_gen.wrapping_add(1);
            node.cfg.base_seed = last
                .node_base_seeds
                .get(idx)
                .copied()
                .unwrap_or(self.config.nodes[idx].base_seed);
            node.active_schedule = last
                .node_schedules
                .get(idx)
                .cloned()
                .unwrap_or_else(|| node.cfg.config.schedule.clone());
            if let Some((_, local_staged)) = staged_disks[idx].take() {
                node.commit_staged_disk(local_staged)?;
            }
        }
        let net_cfg = last
            .switch_config
            .clone()
            .unwrap_or_else(|| self.config.network.clone());
        self.switch = NetSwitch::restore(net_cfg, last.switch.clone());
        self.switch.set_dynamic_faults(last.dynamic_faults.clone());
        self.cluster_ns = last.cluster_ns;
        self.cluster_step = last.cluster_step;
        // Invalidate prior in-RAM checkpoints because restored machines have
        // reset their checkpoint trees (#1163). Monotonic `next_checkpoint_id`
        // ensures old `ClusterCheckpointId`s never alias newly created ones.
        self.checkpoints.clear();
        Ok(stats)
    }

    /// Captures a synchronized keyframe of the entire cluster (every live node
    /// and the virtual switch). In parallel mode, workers capture dirty pages
    /// and VM state concurrently; when `pages` is backed by a `rewind-store`
    /// directory, workers write pages directly to the store in parallel without
    /// copying raw page bytes over IPC.
    pub fn keyframe(
        &mut self,
        pages: &mut dyn Pages,
        parent: Option<u64>,
        node_parents: &[Option<u64>],
    ) -> Result<ClusterKeyframe> {
        self.ensure_not_poisoned()?;
        let store_path = pages.store_path().map(Path::to_path_buf);

        // Capture non-destructive disk snapshots BEFORE draining guest RAM
        // dirty logs so a disk capture failure never discards dirty RAM pages
        // before a retry.
        let mut node_disks_opt: Vec<Option<crate::disk::DiskSnapshot>> =
            Vec::with_capacity(self.nodes.len());
        for node in &self.nodes {
            node_disks_opt.push(node.disk_snapshot(pages)?);
        }

        let mut node_kfs_opt: Vec<Option<Keyframe>> = vec![None; self.nodes.len()];

        if let Some(store_path) = store_path {
            // Fast path: every worker hashes, compresses, and writes its own
            // pages directly into the shared rewind-store in parallel. Drain
            // EVERY dispatched worker reply unconditionally on error (#1164).
            let mut first_err: Option<anyhow::Error> = None;
            let mut worker_indices = Vec::new();
            for (idx, node) in self.nodes.iter().enumerate() {
                if let NodeBackend::Worker(w) = &node.backend {
                    let np = node_parents.get(idx).copied().flatten();
                    match w.send(WorkerReq::KeyframeDirect {
                        parent: np,
                        store_path: store_path.clone(),
                    }) {
                        Ok(()) => worker_indices.push(idx),
                        Err(e) => {
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                            break;
                        }
                    }
                }
            }
            if first_err.is_none() {
                for (idx, node) in self.nodes.iter_mut().enumerate() {
                    if let NodeBackend::Local(Some(m)) = &mut node.backend {
                        let np = node_parents.get(idx).copied().flatten();
                        match m.keyframe(pages, np) {
                            Ok(kf) => {
                                node_kfs_opt[idx] = Some(kf);
                                if let Some(meta) = node.meta.as_mut() {
                                    meta.can_restore_in_place = m.can_restore_in_place();
                                }
                            }
                            Err(e) => {
                                first_err = Some(e);
                                break;
                            }
                        }
                    }
                }
            }
            for idx in worker_indices {
                if let NodeBackend::Worker(w) = &self.nodes[idx].backend {
                    let reply_res: Result<()> = match w.recv() {
                        Err(e) => Err(e),
                        Ok(WorkerResp::Keyframe(res)) => match *res {
                            Ok(Some((kf, can_restore))) => {
                                node_kfs_opt[idx] = Some(kf);
                                if let Some(meta) = self.nodes[idx].meta.as_mut() {
                                    meta.can_restore_in_place = can_restore;
                                }
                                Ok(())
                            }
                            Ok(None) => Ok(()),
                            Err(e) => Err(e),
                        },
                        Ok(_) => Err(anyhow!(
                            "unexpected response to KeyframeDirect from node {}",
                            self.nodes[idx].cfg.name
                        )),
                    };
                    if let Err(e) = reply_res
                        && first_err.is_none()
                    {
                        first_err = Some(e);
                    }
                }
            }
            if let Some(err) = first_err {
                return Err(err);
            }
        } else {
            // In-memory Pages fallback (e.g. unit tests with MemPages). Drain
            // EVERY dispatched PrepareKeyframe and SetKeyframeOrigin reply
            // unconditionally before returning any error (#1164).
            let mut first_err: Option<anyhow::Error> = None;
            let mut worker_indices = Vec::new();
            for (idx, node) in self.nodes.iter().enumerate() {
                if let NodeBackend::Worker(w) = &node.backend {
                    let np = node_parents.get(idx).copied().flatten();
                    match w.send(WorkerReq::PrepareKeyframe { parent: np }) {
                        Ok(()) => worker_indices.push(idx),
                        Err(e) => {
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                            break;
                        }
                    }
                }
            }
            if first_err.is_none() {
                for (idx, node) in self.nodes.iter_mut().enumerate() {
                    if let NodeBackend::Local(Some(m)) = &mut node.backend {
                        let np = node_parents.get(idx).copied().flatten();
                        match m.keyframe(pages, np) {
                            Ok(kf) => {
                                node_kfs_opt[idx] = Some(kf);
                                if let Some(meta) = node.meta.as_mut() {
                                    meta.can_restore_in_place = m.can_restore_in_place();
                                }
                            }
                            Err(e) => {
                                first_err = Some(e);
                                break;
                            }
                        }
                    }
                }
            }
            let mut prepared_commits = Vec::new();
            for idx in worker_indices {
                if let NodeBackend::Worker(w) = &self.nodes[idx].backend {
                    let reply_res: Result<()> = match w.recv() {
                        Err(e) => Err(e),
                        Ok(WorkerResp::PreparedKeyframe(res)) => match *res {
                            Ok(Some(p)) => {
                                if first_err.is_some() {
                                    Ok(())
                                } else {
                                    let is_full = p.parent.is_none();
                                    match finish_keyframe(p, pages) {
                                        Ok(kf) => {
                                            let origin = if is_full
                                                && self.dirty_log == DirtyLog::On
                                            {
                                                Some(kf.pages.clone())
                                            } else {
                                                None
                                            };
                                            prepared_commits.push((idx, origin));
                                            node_kfs_opt[idx] = Some(kf);
                                            Ok(())
                                        }
                                        Err(e) => Err(e),
                                    }
                                }
                            }
                            Ok(None) => Ok(()),
                            Err(e) => Err(e),
                        },
                        Ok(_) => Err(anyhow!(
                            "unexpected response to PrepareKeyframe from node {}",
                            self.nodes[idx].cfg.name
                        )),
                    };
                    if let Err(e) = reply_res
                        && first_err.is_none()
                    {
                        first_err = Some(e);
                    }
                }
            }
            if let Some(err) = first_err {
                // Workers kept their drained dirty pages in `monitor_dirty_pages`;
                // skipping `CommitPreparedKeyframe` preserves them for retry (#1199).
                return Err(err);
            }
            // All prepared keyframes persisted cleanly: clear retained dirty
            // buffers (and anchor origins for full keyframes) on every worker.
            let mut commit_acks = Vec::with_capacity(prepared_commits.len());
            for (idx, origin) in prepared_commits {
                if let NodeBackend::Worker(w) = &self.nodes[idx].backend {
                    match w.send(WorkerReq::CommitPreparedKeyframe(origin)) {
                        Ok(()) => commit_acks.push(idx),
                        Err(e) => {
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                        }
                    }
                }
            }
            for idx in commit_acks {
                if let NodeBackend::Worker(w) = &self.nodes[idx].backend {
                    let ack_res: Result<()> = match w.recv() {
                        Err(e) => Err(e),
                        Ok(WorkerResp::ResultBool(res)) => match res {
                            Ok(can_restore) => {
                                if let Some(meta) = self.nodes[idx].meta.as_mut() {
                                    meta.can_restore_in_place = can_restore;
                                }
                                Ok(())
                            }
                            Err(e) => Err(e),
                        },
                        Ok(_) => Err(anyhow!(
                            "unexpected response to CommitPreparedKeyframe from node {}",
                            self.nodes[idx].cfg.name
                        )),
                    };
                    if let Err(e) = ack_res
                        && first_err.is_none()
                    {
                        first_err = Some(e);
                    }
                }
            }
            if let Some(err) = first_err {
                return Err(err);
            }
        }

        let mut node_kfs = Vec::with_capacity(self.nodes.len());
        for ((node, kf), disk) in self
            .nodes
            .iter()
            .zip(node_kfs_opt)
            .zip(node_disks_opt)
        {
            node_kfs.push(ClusterNodeKeyframe {
                keyframe: kf,
                idle: node.meta.as_ref().is_some_and(|m| m.is_idle),
                net_rx_pending: node.meta.as_ref().is_some_and(|m| m.net_rx_pending),
                cluster_ns: node.cluster_ns,
                boot_cluster_ns: node.boot_cluster_ns,
                local_base_ns: node.local_base_ns,
                boot_count: node.boot_count,
                step_base: node.step_base,
                exited: node.exited,
                paused: node.paused,
                clock_drift_ppm: Some(node.clock_drift_ppm),
                reset_switches_next: node.reset_switches_next,
                reset_io_next: node.reset_io_next,
                disk,
                pending_rx: node.pending_rx.iter().cloned().collect(),
                pending_vsock_responses: node.pending_vsock_responses.iter().cloned().collect(),
                coverage_carry: node.coverage_carry.clone(),
            });
        }
        Ok(ClusterKeyframe {
            cluster_step: self.cluster_step,
            cluster_ns: self.cluster_ns,
            parent,
            switch: self.switch.snapshot(),
            nodes: node_kfs,
            switch_config: Some(self.switch.config().clone()),
            node_schedules: self
                .nodes
                .iter()
                .map(|n| n.active_schedule.clone())
                .collect(),
            node_base_seeds: self.nodes.iter().map(|n| n.cfg.base_seed).collect(),
            dynamic_faults: self.switch.dynamic_faults().to_vec(),
        })
    }

    pub fn cluster_ns(&self) -> u64 {
        self.cluster_ns
    }

    pub fn cluster_step(&self) -> u64 {
        self.cluster_step
    }

    pub fn node_steps(&self, node: usize) -> u64 {
        self.nodes.get(node).map_or(0, LiveNode::total_steps)
    }

    pub fn node_boot_count(&self, node: usize) -> u32 {
        self.nodes.get(node).map_or(0, |n| n.boot_count)
    }

    pub fn node_disk_stats(&self, node: usize) -> Result<Option<crate::disk::DiskStats>> {
        match self.nodes.get(node) {
            Some(n) => n.disk_stats(),
            None => Ok(None),
        }
    }

    /// Configures deterministic disk latency, jitter, I/O error, partial-flush,
    /// and torn-write fault injection on `node`'s paravirtual block device.
    pub fn set_disk_faults(&mut self, node: usize, faults: DiskFaultConfig) -> Result<()> {
        let Some(live) = self.nodes.get_mut(node) else {
            bail!("unknown node index {node}");
        };
        live.set_disk_faults(faults)
    }

    pub fn switch_snapshot(&self) -> NetSwitchState {
        self.switch.snapshot()
    }

    pub fn switch_stats(&self) -> NetStats {
        self.switch.stats()
    }

    /// Enables opt-in black-box switch coverage tracking on the virtual switch.
    pub fn enable_switch_coverage(&mut self) {
        self.switch.enable_coverage();
    }

    /// Returns black-box switch coverage recorded so far, if enabled.
    pub fn switch_coverage(&self) -> Option<&crate::net::NetSwitchCoverage> {
        self.switch.coverage()
    }

    pub fn active_partitions(&self) -> Vec<(usize, usize)> {
        self.switch.active_partitions()
    }

    pub fn node_exited(&self, node: usize) -> bool {
        self.nodes.get(node).is_some_and(|n| n.exited)
    }

    pub fn node_is_crashed(&self, node: usize) -> bool {
        self.switch.is_crashed(node)
    }

    pub fn node_is_paused(&self, node: usize) -> bool {
        self.nodes.get(node).is_some_and(|n| n.paused)
    }

    pub fn nemesis_enabled(&self) -> bool {
        self.switch.nemesis_enabled()
    }

    pub fn buggify_enabled(&self) -> bool {
        self.switch.buggify_enabled()
    }

    /// Every node's coverage over all its boots, read straight from guest
    /// memory: no exit, nothing asked of a guest. None for a node without a
    /// coverage region, or whose region holds nothing yet.
    pub fn coverage(&self) -> Result<Vec<Option<Coverage>>> {
        self.nodes.iter().map(LiveNode::coverage).collect()
    }

    /// Every node's coverage for its current live boot only (excluding carried
    /// coverage from earlier crashed boots).
    pub fn live_coverage(&self) -> Result<Vec<Option<Coverage>>> {
        self.nodes.iter().map(LiveNode::live_coverage).collect()
    }

    /// Returns `true` if any node carries pre-crash coverage from an earlier
    /// boot (so `coverage()` and `live_coverage()` may differ).
    pub fn has_crashed_coverage(&self) -> bool {
        self.nodes.iter().any(|n| n.coverage_carry.is_some())
    }

    /// Visits every node's live coverage region slice, live syscall coverage
    /// slice, [`NodeCoverageMeta`], and optional pre-crash carried [`Coverage`]
    /// without allocating or cloning guest RAM for local-backed nodes.
    pub fn visit_node_coverage_raw(
        &self,
        mut f: impl FnMut(NodeCoverageMeta, Option<&[u8]>, Option<&[u8]>, Option<&Coverage>),
    ) -> Result<()> {
        for (idx, node) in self.nodes.iter().enumerate() {
            let meta = NodeCoverageMeta {
                node_idx: idx,
                vm_gen: node.vm_gen,
                carry_gen: node.carry_gen,
                syscall_clear_gen: node.syscall_clear_gen,
            };
            let carry = node.coverage_carry.as_deref();
            match &node.backend {
                NodeBackend::Local(Some(m)) => {
                    m.with_coverage_slices(|region, syscalls| {
                        f(meta, region, syscalls, carry);
                    })?;
                }
                NodeBackend::Local(None) => {
                    f(meta, None, None, carry);
                }
                NodeBackend::Worker(_) => {
                    let region = node.read_coverage_region()?;
                    let syscalls = node.read_syscall_coverage_raw()?;
                    f(meta, region.as_deref(), syscalls.as_deref(), carry);
                }
            }
        }
        Ok(())
    }

    /// The BUGGIFY sites the nodes drew, by name, with whether each is
    /// active (on any node), including sites drawn via legacy HTTP `/buggify/`.
    pub fn buggify_sites(&self) -> Result<BTreeMap<String, bool>> {
        let mut sites = BTreeMap::new();
        for cov in self.coverage()?.into_iter().flatten() {
            for (name, active) in cov.buggify_sites() {
                *sites.entry(name).or_insert(false) |= active;
            }
        }
        for (name, &active) in self.switch.legacy_buggify_sites() {
            *sites.entry(name.clone()).or_insert(false) |= active;
        }
        Ok(sites)
    }

    /// The probes the nodes hit, by name, with their hits summed over the
    /// nodes, including probes reported via legacy HTTP `/probe/`.
    pub fn probes(&self) -> Result<BTreeMap<String, u64>> {
        let mut probes = BTreeMap::new();
        for cov in self.coverage()?.into_iter().flatten() {
            for (name, hits) in cov.probes() {
                *probes.entry(name).or_insert(0) += hits;
            }
        }
        for (name, &hits) in self.switch.legacy_probes() {
            if hits > 0 {
                *probes.entry(name.clone()).or_insert(0) += hits;
            }
        }
        Ok(probes)
    }

    fn node_live_probe_hits_by_hash(&self, idx: usize, hashes: &[u64]) -> Result<Vec<u64>> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        let node = &self.nodes[idx];
        match &node.backend {
            NodeBackend::Local(Some(m)) => Ok(m.probe_hits_by_hash(hashes)),
            NodeBackend::Local(None) => Ok(vec![0; hashes.len()]),
            NodeBackend::Worker(_) => {
                let Some(region) = node.read_coverage_region()? else {
                    return Ok(vec![0; hashes.len()]);
                };
                Ok(hashes
                    .iter()
                    .map(|&h| crate::coverage::probe_hits_in_region_by_hash(&region, h))
                    .collect())
            }
        }
    }

    /// Reads current hit counts for `names` across `nodes` (or all nodes when
    /// `None`), returning `(per_node, legacy)` where `per_node[probe_i]` holds
    /// `(node_idx, total_hits)` for each watched node (combining live coverage
    /// region and carried pre-crash coverage) and `legacy[probe_i]` holds the
    /// cluster-wide legacy HTTP `/probe/` count.
    pub fn probe_hits_by_node(
        &self,
        names: &[String],
        nodes: Option<&[usize]>,
    ) -> Result<ProbeHitsByNode> {
        let hashes: Vec<u64> = names
            .iter()
            .map(|n| crate::coverage::name_hash(n.as_bytes()))
            .collect();
        let watched: Vec<usize> = match nodes {
            Some(list) => list.to_vec(),
            None => (0..self.nodes.len()).collect(),
        };
        let mut per_node = vec![Vec::with_capacity(watched.len()); names.len()];
        for idx in watched {
            let live = self.node_live_probe_hits_by_hash(idx, &hashes)?;
            let carry = self.nodes[idx].coverage_carry.as_deref();
            for (p, &h) in hashes.iter().enumerate() {
                let carry_hits = carry.map_or(0, |c| c.probe_hits_by_hash(h));
                per_node[p].push((idx, live[p].saturating_add(carry_hits)));
            }
        }
        let legacy: Vec<u64> = names
            .iter()
            .map(|name| self.switch.legacy_probes().get(name).copied().unwrap_or(0))
            .collect();
        Ok((per_node, legacy))
    }

    /// Resets every drawn BUGGIFY site back to `STATE_UNDRAWN` so a new branch
    /// draws fresh active/inactive states under its own seed.
    fn reset_buggify_sites(&mut self) -> Result<()> {
        for node in &mut self.nodes {
            let Some(region) = node.read_coverage_region()? else {
                continue;
            };
            for off in crate::coverage::drawn_buggify_state_offsets(&region) {
                node.write_coverage_region(off, &[crate::coverage::STATE_UNDRAWN])?;
            }
        }
        Ok(())
    }

    /// Resets every live node's guest kernel syscall coverage table and clears
    /// carried pre-crash syscalls so subsequent runs (e.g. exploration branches
    /// after a warm root checkpoint) observe only post-reset syscalls. Stages
    /// validated ranges for every node before clearing any node.
    pub fn clear_syscall_coverage(&mut self) -> Result<()> {
        self.ensure_not_poisoned()?;
        let mut plan: Vec<bool> = Vec::with_capacity(self.nodes.len());
        for node in &self.nodes {
            let valid = node
                .read_syscall_coverage_raw()?
                .is_some_and(|raw| crate::coverage::validate_syscall_cov_bytes(&raw));
            plan.push(valid);
        }
        for (node, clear) in self.nodes.iter_mut().zip(plan) {
            if !clear {
                continue;
            }
            if let Err(err) = node.clear_syscall_coverage() {
                self.poisoned = Some(format!(
                    "mid-commit clear_syscall_coverage failure: {err:#}"
                ));
                return Err(err);
            }
        }
        for node in &mut self.nodes {
            if let Some(carry) = node.coverage_carry.as_deref_mut() {
                carry.syscalls.entries.clear();
                carry.syscalls.l1_dropped = 0;
                carry.syscalls.l2_dropped = 0;
            }
        }
        Ok(())
    }

    /// Zeroes active sanitizer edge counters in every live node's coverage
    /// region and clears carried pre-fork edges so a post-fork divergence trace
    /// detects every subsequent hit even on wrapping 8-bit or already-set
    /// Boolean counters (#1573). Stages all reads before writing and poisons
    /// fail-closed if a write fails mid-commit (#1588).
    pub fn clear_edge_counters_for_trace(&mut self) -> Result<()> {
        self.ensure_not_poisoned()?;
        let mut plan: Vec<(usize, bool)> = Vec::with_capacity(self.nodes.len());
        for node in &self.nodes {
            let len = match node.read_coverage_region()? {
                Some(region) => crate::coverage::active_counters_len(&region),
                None => 0,
            };
            let clear_sc = node
                .read_syscall_coverage_raw()?
                .is_some_and(|raw| crate::coverage::validate_syscall_cov_bytes(&raw));
            plan.push((len, clear_sc));
        }
        for (node, (len, clear_sc)) in self.nodes.iter_mut().zip(plan) {
            if len > 0 {
                let zeros = vec![0u8; len];
                if let Err(err) =
                    node.write_coverage_region(crate::coverage::COUNTERS_OFFSET, &zeros)
                {
                    self.poisoned = Some(format!(
                        "mid-commit clear_edge_counters_for_trace failure: {err:#}"
                    ));
                    return Err(err);
                }
            }
            if clear_sc
                && let Err(err) = node.clear_syscall_coverage()
            {
                self.poisoned = Some(format!(
                    "mid-commit clear_edge_counters_for_trace syscall clear failure: {err:#}"
                ));
                return Err(err);
            }
        }
        for node in &mut self.nodes {
            if let Some(carry) = node.coverage_carry.as_deref_mut() {
                carry.edges.clear();
                carry.syscalls.entries.clear();
                carry.syscalls.l1_dropped = 0;
                carry.syscalls.l2_dropped = 0;
                node.carry_gen = node.carry_gen.wrapping_add(1);
            }
        }
        Ok(())
    }

    /// Writes the switch's BUGGIFY settings into every live node's coverage
    /// region, which the guests' BUGGIFY calls read.
    fn push_buggify(&mut self) -> Result<()> {
        let cfg = self.switch.buggify();
        for node in &mut self.nodes {
            node.set_buggify(&cfg)?;
        }
        Ok(())
    }

    /// Forces the BUGGIFY site of name hash `hash` on or off on every node
    /// whose guests have already called it, as an exploration's mutation
    /// does. Returns how many nodes had the site.
    pub fn force_buggify_site(&mut self, hash: u64, active: bool) -> Result<usize> {
        let state = if active {
            crate::coverage::STATE_ACTIVE
        } else {
            crate::coverage::STATE_INACTIVE
        };
        let mut forced = 0;
        for node in &mut self.nodes {
            let Some(region) = node.read_coverage_region()? else {
                continue;
            };
            if let Some(off) = crate::coverage::site_offset(&region, hash) {
                node.write_coverage_region(off + crate::coverage::SITE_STATE, &[state])?;
                forced += 1;
            }
        }
        Ok(forced)
    }

    pub fn node_outcomes(&self) -> Vec<ClusterNodeOutcome> {
        self.outcome(ClusterStop::Paused).nodes
    }

    pub fn current_outcome(&self, stop: ClusterStop) -> ClusterOutcome {
        self.outcome(stop)
    }

    pub fn node_machine_mut(&mut self, node: usize) -> Option<&mut Machine> {
        let dirty_log = self.dirty_log;
        let has_cluster_checkpoints = !self.checkpoints.is_empty();
        let live = self.nodes.get_mut(node)?;
        if matches!(live.backend, NodeBackend::Worker(_)) && has_cluster_checkpoints {
            return None;
        }
        live.ensure_local_machine_mut(dirty_log)
    }

    /// Writes `bytes` at `offset` inside node `node`'s coverage region without
    /// migrating or tearing down worker processes or checkpoints.
    pub fn write_node_coverage_region(
        &mut self,
        node: usize,
        offset: usize,
        bytes: &[u8],
    ) -> Result<()> {
        self.ensure_not_poisoned()?;
        let live = self
            .nodes
            .get_mut(node)
            .with_context(|| format!("node index {node} out of range"))?;
        live.write_coverage_region(offset, bytes)
    }

    /// Clones each live node's in-memory trace encoders (including unflushed
    /// switch batches) for interactive session snapshots.
    pub fn node_encoders(&self) -> Vec<NodeEncoders> {
        self.nodes.iter().map(LiveNode::encoders).collect()
    }

    /// Restores each live node's in-memory trace encoders after
    /// [`Cluster::restore`] on an in-progress interactive snapshot.
    pub fn set_node_encoders(&mut self, encoders: &[NodeEncoders]) {
        for (node, enc) in self.nodes.iter_mut().zip(encoders.iter()) {
            if let Some((io, switches)) = enc {
                node.set_encoders(io.clone(), switches.clone());
            }
        }
    }

    /// Deterministically sorted `(node_idx, barrier_name)` pairs currently
    /// parked on `http://rewind/barrier/<name>`.
    pub fn waiting_barriers(&self) -> Vec<(usize, String)> {
        self.switch.waiting_barriers()
    }

    /// Whether node `idx` is currently idle (`WFI`/`HLT`) and alive.
    pub fn node_is_idle(&self, idx: usize) -> bool {
        self.nodes
            .get(idx)
            .is_some_and(|n| n.is_alive() && n.meta.as_ref().is_some_and(|m| m.is_idle))
    }

    /// Whether node `idx` has exited.
    pub fn node_is_exited(&self, idx: usize) -> bool {
        self.nodes.get(idx).is_some_and(|n| n.exited)
    }

    /// Whether any node has buffered/pending RX frames or the switch has
    /// in-flight frames.
    pub fn has_in_flight_network(&self) -> bool {
        self.switch.has_in_flight_frames()
            || self.nodes.iter().any(|n| {
                !n.paused
                    && (!n.pending_rx.is_empty()
                        || n.meta.as_ref().is_some_and(|m| m.net_rx_pending))
            })
    }

    /// Whether any timed fault, nemesis tick, or ready pinned fault is pending.
    pub fn has_pending_faults(&self) -> bool {
        self.switch.has_pending_faults(self.cluster_step)
    }

    /// Builds a [`QuiescentState`] snapshot of the cluster right now.
    pub fn quiescent_state(&self, next_timer_ns: Option<u64>) -> QuiescentState {
        let mut live_nodes = Vec::new();
        let mut paused_nodes = Vec::new();
        let mut exited_nodes = Vec::new();
        let mut crashed_nodes = Vec::new();
        for (i, n) in self.nodes.iter().enumerate() {
            if n.exited {
                exited_nodes.push(i);
            } else if n.paused {
                paused_nodes.push(i);
            } else if n.is_alive() {
                live_nodes.push(i);
            } else {
                crashed_nodes.push(i);
            }
        }
        QuiescentState {
            waiting_barriers: self.switch.waiting_barriers(),
            live_nodes,
            paused_nodes,
            exited_nodes,
            crashed_nodes,
            has_pending_faults: self.switch.has_pending_faults(self.cluster_step),
            next_timer_ns,
        }
    }

    /// Immediately applies an interactive fault (partition, heal, set_link,
    /// crash, restart) at the cluster's current `(cluster_ns, cluster_step)`
    /// and bumps `cluster_step` so each fault has a unique deterministic point.
    pub fn apply_fault_now(
        &mut self,
        kind: &FaultKind,
        obs: &mut dyn ClusterObserver,
    ) -> Result<()> {
        self.ensure_not_poisoned()?;
        if let FaultKind::ApplyBranch { branch } = kind {
            return self.branch_in_place_observed(branch, obs);
        }
        let mut net_events = Vec::new();
        let at_ns = self.cluster_ns;
        let mut hooks = ClusterFaultHooks {
            nodes: &mut self.nodes,
            cluster_ns: self.cluster_ns,
            min_skew_ns: self.min_skew_ns,
            dirty_log: self.dirty_log,
        };
        let actions =
            self.switch
                .apply_immediate_fault_with(at_ns, kind, &mut net_events, &mut hooks)?;
        self.flush_net_events(&mut net_events, obs);
        for action in actions {
            self.apply_fault_action(action, at_ns, &mut net_events)?;
        }
        self.flush_net_events(&mut net_events, obs);
        self.cluster_step += 1;
        Ok(())
    }

    /// Reads a node's paravirtual framebuffer (`XRGB8888`, `bgr0` byte order)
    /// directly from guest RAM without perturbing execution.
    pub fn read_node_framebuffer(
        &mut self,
        node: usize,
    ) -> Result<Option<(crate::FramebufferInfo, Vec<u8>)>> {
        let live = self
            .nodes
            .get_mut(node)
            .with_context(|| format!("node index {node} out of range"))?;
        match &mut live.backend {
            NodeBackend::Local(opt) => match opt.as_ref() {
                Some(m) => m.read_framebuffer(),
                None => Ok(None),
            },
            NodeBackend::Worker(w) => {
                if live.meta.is_none() {
                    return Ok(None);
                }
                w.send(WorkerReq::ReadFramebuffer)?;
                match w.recv()? {
                    WorkerResp::Framebuffer(res) => *res,
                    _ => bail!(
                        "unexpected response to ReadFramebuffer from node {}",
                        live.cfg.name
                    ),
                }
            }
        }
    }

    /// Clones a live node's [`Machine`] via a non-destructive in-memory
    /// snapshot so callers can run `cat`/`files` mid-simulation without
    /// perturbing the live VM's state or dirty-page log.
    pub fn clone_node_machine(
        &mut self,
        node: usize,
        node_trace: &[(u64, Vec<u8>)],
    ) -> Result<(Machine, u64)> {
        let live = self
            .nodes
            .get_mut(node)
            .with_context(|| format!("node index {node} out of range"))?;
        let ((kf, mem_pages, enc), cloned_disk) = match &mut live.backend {
            NodeBackend::Local(opt) => {
                let m = opt
                    .as_mut()
                    .with_context(|| format!("node {} is currently crashed", live.cfg.name))?;
                let enc = m.encoders();
                let mut mem_pages = MemPages::default();
                let kf = m.snapshot_non_destructive(&mut mem_pages)?;
                let cloned_disk = match &live.disk {
                    Some(d) => {
                        let g = d.lock().map_err(|_| {
                            anyhow!("virtual disk lock poisoned on {}", live.cfg.name)
                        })?;
                        Some(Arc::new(Mutex::new(
                            g.clone_isolated(live.cfg.config.disk_dir.as_deref())?,
                        )))
                    }
                    None => None,
                };
                ((kf, mem_pages, Some(enc)), cloned_disk)
            }
            NodeBackend::Worker(w) => {
                if live.meta.is_none() {
                    bail!("node {} is currently crashed", live.cfg.name);
                }
                // Only touch the spill directory if this worker actually owns a
                // disk (#1017), then stream the compacted overlay via a private
                // host transfer file (#865, #1015, #1016, #1025).
                w.send(WorkerReq::DiskStats)?;
                let worker_has_disk = match w.recv()? {
                    WorkerResp::DiskStats(opt) => opt.is_some(),
                    _ => bail!(
                        "unexpected response to DiskStats from node {}",
                        live.cfg.name
                    ),
                };
                let cloned_disk = if worker_has_disk {
                    let xfer = TempDiskTransferFile::new(live.cfg.config.disk_dir.as_deref())?;
                    w.send(WorkerReq::ExportDisk {
                        path: xfer.0.clone(),
                    })?;
                    let has_disk = match w.recv()? {
                        WorkerResp::ResultBool(res) => res?,
                        _ => bail!(
                            "unexpected response to ExportDisk from node {}",
                            live.cfg.name
                        ),
                    };
                    let d = if has_disk {
                        Some(Arc::new(Mutex::new(
                            crate::disk::VirtualDisk::import_transfer_file(
                                &xfer.0,
                                live.cfg.config.disk_dir.as_deref(),
                            )?,
                        )))
                    } else {
                        None
                    };
                    drop(xfer);
                    d
                } else {
                    None
                };

                w.send(WorkerReq::SnapshotNonDestructive)?;
                let snap = match w.recv()? {
                    WorkerResp::NonDestructive(res) => (*res)?,
                    _ => bail!(
                        "unexpected response to SnapshotNonDestructive from node {}",
                        live.cfg.name
                    ),
                };
                (snap, cloned_disk)
            }
        };
        let step = kf.step;
        let mut cfg = strip_disk_config(&live.cfg.config);
        cfg.schedule = live.active_schedule.clone();
        if live.boot_count > 1 {
            cfg.seed = reboot_seed(live.cfg.base_seed, live.boot_count);
        }
        let local_trace = boot_local_trace(node_trace, live.step_base);
        let mut cloned = Machine::restore(&cfg, &[kf], &mem_pages, &local_trace, DirtyLog::Off)?;
        if let Some(d) = cloned_disk {
            cloned.set_disk(d);
        }
        if let Some((io, switches)) = enc {
            cloned.set_encoders(io, switches);
        }
        Ok((cloned, step))
    }

    /// Takes ownership of one node's live [`Machine`] (for `rewind cat`,
    /// `files`, `shell`, or `gdb` after seeking the cluster to a step).
    pub fn take_node_machine(&mut self, node: usize) -> Result<Machine> {
        let live = self
            .nodes
            .get_mut(node)
            .with_context(|| format!("node index {node} out of range"))?;
        let mut m = live.take_machine(DirtyLog::Off)?;
        m.set_cluster_mode(false);
        Ok(m)
    }

    /// Runs the cluster forward until its stop condition, `until_ns`,
    /// `deadline`, or `obs.stop()` triggers.
    pub fn run(
        &mut self,
        obs: &mut dyn ClusterObserver,
        until_ns: Option<u64>,
        deadline: Option<Instant>,
    ) -> Result<ClusterOutcome> {
        self.ensure_not_poisoned()?;
        let mut net_events = Vec::new();
        let n = self.nodes.len();
        let wants_trace_records = obs.wants_trace_records();

        struct ProbeWatchState {
            names: Vec<String>,
            hashes: Vec<u64>,
            watched_nodes: Vec<usize>,
            is_watched: Vec<bool>,
            live_hits: Vec<Vec<u64>>,
            vm_gens: Vec<u64>,
        }
        let mut probe_watch = if let Some((names, nodes)) = obs.watched_probes()
            && !names.is_empty()
        {
            let names = names.to_vec();
            let hashes: Vec<u64> = names
                .iter()
                .map(|name| crate::coverage::name_hash(name.as_bytes()))
                .collect();
            let watched_nodes: Vec<usize> = match nodes {
                Some(list) => list.to_vec(),
                None => (0..n).collect(),
            };
            let mut is_watched = vec![false; n];
            for &idx in &watched_nodes {
                if idx < n {
                    is_watched[idx] = true;
                }
            }
            let mut live_hits = vec![Vec::new(); n];
            let mut vm_gens = vec![0u64; n];
            for &idx in &watched_nodes {
                if idx < n {
                    live_hits[idx] = self.node_live_probe_hits_by_hash(idx, &hashes)?;
                    vm_gens[idx] = self.nodes[idx].vm_gen;
                }
            }
            Some(ProbeWatchState {
                names,
                hashes,
                watched_nodes,
                is_watched,
                live_hits,
                vm_gens,
            })
        } else {
            None
        };

        // Start a single watchdog thread for the entire `Cluster::run()` call
        // instead of spawning and joining a new OS thread on every local node
        // slice (#100k+ thread spawns/branch in `explore`).
        struct RunWatchdogGuard {
            watchdog: Option<crate::watchdog::Watchdog>,
            interrupters: Arc<Mutex<Vec<Interrupter>>>,
            expired: Arc<std::sync::atomic::AtomicBool>,
            vm_gens: Vec<u64>,
        }
        impl Drop for RunWatchdogGuard {
            fn drop(&mut self) {
                drop(self.watchdog.take());
                if let Ok(list) = self.interrupters.lock() {
                    for intr in list.iter() {
                        intr.clear();
                    }
                }
            }
        }
        let collect_local_interrupters = |nodes: &[LiveNode]| -> Vec<Interrupter> {
            nodes
                .iter()
                .filter_map(|node| match &node.backend {
                    NodeBackend::Local(Some(m)) => Some(m.interrupter()),
                    _ => None,
                })
                .collect()
        };
        let mut run_watchdog = deadline.map(|d| {
            let vm_gens: Vec<u64> = self.nodes.iter().map(|node| node.vm_gen).collect();
            let interrupters = Arc::new(Mutex::new(collect_local_interrupters(&self.nodes)));
            let watchdog = crate::watchdog::Watchdog::start_with_interrupters(
                crate::Deadline::At(d),
                interrupters.clone(),
            );
            let expired = watchdog.expired();
            RunWatchdogGuard {
                watchdog: Some(watchdog),
                interrupters,
                expired,
                vm_gens,
            }
        });

        loop {
            if obs.stop()
                || obs
                    .cluster_step_limit()
                    .is_some_and(|limit| self.cluster_step >= limit)
                || (0..n).any(|i| {
                    obs.node_step_limit(i)
                        .is_some_and(|limit| self.nodes[i].total_steps() >= limit)
                })
            {
                return Ok(self.outcome(ClusterStop::Paused));
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(self.outcome(ClusterStop::TimedOut));
            }
            if self.stop_condition_met() {
                return Ok(self.outcome(ClusterStop::Completed));
            }
            if let Some(stop_step) = self.config.stop_at_step
                && self.cluster_step >= stop_step
                && self
                    .config
                    .max_virtual_ns
                    .is_none_or(|cap| self.cluster_ns >= cap)
            {
                return Ok(self.outcome(ClusterStop::Completed));
            }
            if let Some(cap) = self.config.max_virtual_ns
                && self.cluster_ns >= cap
                && self.config.stop_at_step.is_none()
            {
                return Ok(self.outcome(ClusterStop::MaxVirtualTime));
            }
            if let Some(target) = until_ns
                && self.cluster_ns >= target
            {
                return Ok(self.outcome(ClusterStop::Paused));
            }

            // 1. Fire at most one due step-pinned interactive fault at
            //    `(cluster_ns, cluster_step)` so each pinned fault bumps
            //    `cluster_step` identically to `apply_fault_now`.
            if let Some(branch) = self
                .switch
                .peek_next_due_pinned_fault(self.cluster_ns, self.cluster_step)
                .and_then(|f| match &f.kind {
                    FaultKind::ApplyBranch { branch } => Some(branch.clone()),
                    _ => None,
                })
            {
                self.branch_in_place_inner(&branch, Some(obs))?;
                self.switch.consume_next_pinned_fault();
                continue;
            }
            let pinned_fired = {
                let mut hooks = ClusterFaultHooks {
                    nodes: &mut self.nodes,
                    cluster_ns: self.cluster_ns,
                    min_skew_ns: self.min_skew_ns,
                    dirty_log: self.dirty_log,
                };
                self.switch.fire_next_pinned_fault_with(
                    self.cluster_ns,
                    self.cluster_step,
                    &mut net_events,
                    &mut hooks,
                )?
            };
            if let Some((fault_ns, actions)) = pinned_fired {
                self.flush_net_events(&mut net_events, obs);
                for action in actions {
                    self.apply_fault_action(action, fault_ns, &mut net_events)?;
                }
                self.flush_net_events(&mut net_events, obs);
                self.cluster_step += 1;
                continue;
            }

            // 2. Check whether any node is currently runnable.
            let min_runnable = self
                .nodes
                .iter()
                .filter(|node| node.is_runnable())
                .map(|node| node.cluster_ns)
                .min();

            let Some(min_r) = min_runnable else {
                // No node is runnable: jump directly to the earliest upcoming
                // timer, in-flight packet, timed fault, or ready pinned fault.
                let next_timer = self
                    .nodes
                    .iter()
                    .filter(|node| node.is_alive())
                    .filter_map(LiveNode::next_timer_cluster_ns)
                    .min();
                let next_rx = self.switch.next_delivery_ns();
                let next_timed_fault = self.switch.next_timed_fault_ns();
                let next_pinned_fault = self.switch.next_ready_pinned_fault_ns(self.cluster_step);

                if next_rx.is_none()
                    && !self.nodes.iter().any(|n| {
                        !n.paused
                            && (!n.pending_rx.is_empty()
                                || n.meta.as_ref().is_some_and(|m| m.net_rx_pending))
                    })
                {
                    let q = self.quiescent_state(next_timer);
                    if obs.on_quiescent(self.cluster_ns, &q) {
                        return Ok(self.outcome(ClusterStop::Paused));
                    }
                }

                let next_wake = [next_timer, next_rx, next_timed_fault, next_pinned_fault]
                    .into_iter()
                    .flatten()
                    .min();

                let Some(wake_ns) = next_wake else {
                    let stop = if self.nodes.iter().all(|node| node.exited) {
                        ClusterStop::Completed
                    } else {
                        ClusterStop::Stalled
                    };
                    return Ok(self.outcome(stop));
                };

                let cap_applies = self.config.max_virtual_ns.filter(|&cap| {
                    wake_ns > cap
                        && self
                            .config
                            .stop_at_step
                            .is_none_or(|s| self.cluster_step >= s)
                });
                let pause_applies = until_ns.filter(|&target| wake_ns > target);
                match (pause_applies, cap_applies) {
                    (Some(target), Some(cap)) if target < cap => {
                        self.cluster_ns = self.cluster_ns.max(target);
                        return Ok(self.outcome(ClusterStop::Paused));
                    }
                    (Some(target), None) => {
                        self.cluster_ns = self.cluster_ns.max(target);
                        return Ok(self.outcome(ClusterStop::Paused));
                    }
                    (_, Some(cap)) => {
                        self.cluster_ns = self.cluster_ns.max(cap);
                        let stop = if self.config.stop_at_step.is_some() {
                            ClusterStop::Completed
                        } else {
                            ClusterStop::MaxVirtualTime
                        };
                        return Ok(self.outcome(stop));
                    }
                    (None, None) => {}
                }

                let jump_to = wake_ns.max(self.cluster_ns);
                self.cluster_ns = jump_to;

                // If a pinned interactive fault is now due, let step 1 fire it
                // before waking timers or delivering frames.
                if self
                    .switch
                    .has_due_pinned_fault(self.cluster_ns, self.cluster_step)
                {
                    continue;
                }

                // Fire timed faults / nemesis ticks due at <= jump_to.
                if self.fire_due_timed_faults_and_apply(jump_to, &mut net_events, obs)? {
                    continue;
                }

                // Wake any alive idle nodes whose timer is due at <= jump_to.
                for idx in 0..n {
                    if self.nodes[idx].is_alive()
                        && !self.nodes[idx].is_runnable()
                        && let Some(timer_ns) = self.nodes[idx].next_timer_cluster_ns()
                        && timer_ns <= jump_to
                    {
                        let wake = timer_ns.max(self.nodes[idx].cluster_ns);
                        self.advance_idle_node_to(idx, wake)?;
                    }
                }

                // Deliver (or drop for dead/partitioned nodes) all in-flight
                // frames due at <= jump_to.
                self.deliver_due_frames_all(jump_to, &mut net_events)?;
                self.flush_net_events(&mut net_events, obs);
                continue;
            };

            // 3. At least one node is runnable. Compute GVT across runnable
            //    nodes, alive idle timers, and in-flight frames.
            let min_idle_timer = self
                .nodes
                .iter()
                .filter(|node| node.is_alive() && !node.is_runnable())
                .filter_map(LiveNode::next_timer_cluster_ns)
                .min();
            let min_rx = self.switch.next_delivery_ns();
            let gvt = [Some(min_r), min_idle_timer, min_rx]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(min_r);

            if self.config.stop_at_step.is_none()
                && let Some(cap) = self.config.max_virtual_ns
                && gvt >= cap
            {
                self.cluster_ns = self.cluster_ns.max(cap);
                return Ok(self.outcome(ClusterStop::MaxVirtualTime));
            }
            self.cluster_ns = self.cluster_ns.max(gvt);
            if let Some(target) = until_ns
                && self.cluster_ns >= target
            {
                return Ok(self.outcome(ClusterStop::Paused));
            }
            if self
                .switch
                .has_due_pinned_fault(self.cluster_ns, self.cluster_step)
            {
                continue;
            }

            // 3a. Fire timed/nemesis faults due at <= gvt.
            if self
                .switch
                .next_timed_fault_ns()
                .is_some_and(|t| t <= gvt)
            {
                let _ = self.fire_due_timed_faults_and_apply(gvt, &mut net_events, obs)?;
                continue;
            }

            // 3b. Purge in-flight frames addressed to dead (!is_alive) nodes
            //     whose delivery timestamp <= gvt so they cannot pin GVT, and
            //     move due frames for paused nodes into their `pending_rx` queue.
            let mut pre_progress = false;
            for idx in 0..n {
                if !self.nodes[idx].is_alive() {
                    let due = self.switch.pop_due_frames_for(idx, gvt);
                    if !due.is_empty() {
                        pre_progress = true;
                    }
                    for frame in due {
                        self.switch.note_dropped(
                            frame.deliver_at_ns,
                            &frame,
                            DropReason::NodeCrashed,
                            &mut net_events,
                        );
                    }
                } else if self.nodes[idx].paused
                    && self.deliver_due_frames_for(idx, gvt, &mut net_events)? > 0
                {
                    pre_progress = true;
                }
            }
            self.flush_net_events(&mut net_events, obs);

            let cap = if self.config.stop_at_step.is_none() {
                self.config.max_virtual_ns.unwrap_or(u64::MAX)
            } else {
                u64::MAX
            };
            let unconstrained_window = self
                .switch
                .max_link_latency_ns()
                .max(self.config.slice_ns)
                .max(UNCONSTRAINED_WINDOW_NS);
            let max_frontier = gvt.saturating_add(unconstrained_window);

            // 3c. Perform causally-safe local wakes and deliveries (decoupled
            //     across partitions within `max_frontier`) until fixed point.
            loop {
                let (_earliest_tx, incoming_bound) = self.compute_lookahead();
                let next_fault = self.switch.next_timed_fault_ns().unwrap_or(u64::MAX);
                let mut woke_any = false;

                for (idx, &bound) in incoming_bound.iter().enumerate() {
                    if !self.nodes[idx].is_alive() || self.nodes[idx].paused {
                        continue;
                    }
                    let local_safe = bound.min(next_fault).min(max_frontier);
                    if self.nodes[idx].is_runnable() {
                        let deliver_up_to = self.nodes[idx].cluster_ns.min(local_safe);
                        if self.deliver_due_frames_for(idx, deliver_up_to, &mut net_events)? > 0 {
                            pre_progress = true;
                        }
                        self.drain_pending_rx(idx, &mut net_events)?;
                    } else {
                        let t_timer = self.nodes[idx].next_timer_cluster_ns();
                        let t_rx = self.switch.next_delivery_for(idx);
                        let wake_ev = [t_timer, t_rx].into_iter().flatten().min();
                        if let Some(w) = wake_ev
                            && w <= local_safe
                            && w <= cap
                        {
                            if t_timer.is_some_and(|t| t <= w) {
                                let wake = w.max(self.nodes[idx].cluster_ns);
                                self.advance_idle_node_to(idx, wake)?;
                            }
                            if self.deliver_due_frames_for(idx, w, &mut net_events)? > 0 {
                                pre_progress = true;
                            }
                            self.drain_pending_rx(idx, &mut net_events)?;
                            if self.nodes[idx].is_runnable() {
                                woke_any = true;
                                pre_progress = true;
                            }
                        }
                    }
                }
                self.flush_net_events(&mut net_events, obs);
                if !woke_any {
                    break;
                }
            }

            // 3d. Compute final safe lookahead horizons for all runnable nodes.
            let (_earliest_tx, incoming_bound) = self.compute_lookahead();
            let next_fault = self.switch.next_timed_fault_ns().unwrap_or(u64::MAX);

            let mut batch: Vec<(usize, u64, u64, u64, bool)> = Vec::new();
            for (idx, &bound) in incoming_bound.iter().enumerate() {
                if !self.nodes[idx].is_runnable() {
                    continue;
                }
                let horizon_cns = bound
                    .min(self.switch.next_delivery_for(idx).unwrap_or(u64::MAX))
                    .min(next_fault)
                    .min(cap)
                    .min(max_frontier);
                if horizon_cns <= self.nodes[idx].cluster_ns {
                    continue;
                }
                let mut max_steps = MAX_STEPS_PER_SLICE;
                if let Some(limit) = obs.node_step_limit(idx) {
                    let rem = limit.saturating_sub(self.nodes[idx].total_steps());
                    if rem == 0 {
                        continue;
                    }
                    max_steps = max_steps.min(rem);
                }

                let before_local = self.nodes[idx].local_now();
                let target_local = self.nodes[idx].cluster_to_local_ns(horizon_cns);
                // Guarantee at least 1 ns local advance so negative drift never
                // creates a zero-progress slice.
                let horizon_local = target_local.max(before_local.saturating_add(1));
                let allow_idle_skip = self.nodes[idx].pending_rx.is_empty();
                batch.push((idx, horizon_local, horizon_cns, max_steps, allow_idle_skip));
            }

            if batch.is_empty() {
                if pre_progress {
                    // Step 3b/3c purged or dropped in-flight frames (e.g. for a
                    // partitioned idle node) that were pinning GVT below
                    // `next_fault`; loop to recompute GVT and fire due faults.
                    continue;
                }
                if obs.stop() {
                    return Ok(self.outcome(ClusterStop::Paused));
                }
                if self.config.stop_at_step.is_none()
                    && self.config.max_virtual_ns.is_some_and(|c| {
                        self.nodes
                            .iter()
                            .filter(|node| node.is_runnable())
                            .all(|node| node.cluster_ns >= c)
                    })
                {
                    return Ok(self.outcome(ClusterStop::MaxVirtualTime));
                }
                bail!(
                    "cluster scheduler made no progress at cluster_ns={} step={}",
                    self.cluster_ns,
                    self.cluster_step
                );
            }

            // 4. Execute all eligible nodes in `batch` (in parallel on their
            //    dedicated worker threads when workers are enabled).
            if let Some(wd) = run_watchdog.as_mut() {
                let changed = self
                    .nodes
                    .iter()
                    .zip(wd.vm_gens.iter())
                    .any(|(node, &g)| node.vm_gen != g);
                if changed {
                    for (node, slot) in self.nodes.iter().zip(wd.vm_gens.iter_mut()) {
                        *slot = node.vm_gen;
                    }
                    if let Ok(mut list) = wd.interrupters.lock() {
                        *list = collect_local_interrupters(&self.nodes);
                    }
                }
            }
            let deadline_expired = run_watchdog.as_ref().map(|wd| wd.expired.as_ref());
            let watch_ref = probe_watch
                .as_ref()
                .map(|pw| (pw.hashes.as_slice(), pw.is_watched.as_slice()));
            let replies = self.execute_batch(
                &batch,
                deadline,
                deadline_expired,
                wants_trace_records,
                watch_ref,
            )?;

            // Record whether any node hit a wall-clock deadline or external
            // SIGTERM interrupt. Commit every worker reply first so no drained
            // vsock requests, TX frames, or trace records are lost on resume.
            let any_interrupted = replies
                .iter()
                .any(|(_, r)| r.outcome == SliceOutcome::Interrupted);

            // 5. Commit round outputs in strict deterministic order.
            let mut all_tx: Vec<(u64, usize, usize, Vec<u8>)> = Vec::new();
            let mut all_vsock: Vec<(u64, usize, usize, u64, Vec<u8>)> = Vec::new();
            let mut made_progress = false;

            for (idx, reply) in replies {
                let prev_steps = self.nodes[idx].total_steps();
                let prev_local = self.nodes[idx].local_now();
                let prev_idle = self.nodes[idx].meta.as_ref().is_some_and(|m| m.is_idle);
                let slice_cns = self.nodes[idx]
                    .cluster_ns
                    .max(self.nodes[idx].local_to_cluster_ns(reply.meta.now));
                obs.node_slice_time(idx, slice_cns);

                for (step, mut rec) in reply.events.records {
                    if self.nodes[idx].reset_switches_next
                        && rewind_trace::switches::is_batch(&rec)
                    {
                        rewind_trace::switches::mark_reset(&mut rec, self.nodes[idx].step_base);
                        self.nodes[idx].reset_switches_next = false;
                    } else if self.nodes[idx].reset_io_next && rewind_trace::io_records::is_io(&rec)
                    {
                        rewind_trace::io_records::mark_reset(&mut rec);
                        self.nodes[idx].reset_io_next = false;
                    }
                    obs.node_record(idx, step, &rec);
                }
                for (step, byte) in &reply.events.serial {
                    obs.node_serial(idx, *step, *byte);
                }

                let after_local = reply.meta.now;
                let after_idle = reply.meta.is_idle;
                self.nodes[idx].meta = Some(reply.meta);
                let new_cns = self.nodes[idx].local_to_cluster_ns(after_local);
                self.nodes[idx].cluster_ns = self.nodes[idx].cluster_ns.max(new_cns);

                if self.nodes[idx].total_steps() > prev_steps
                    || after_local > prev_local
                    || after_idle != prev_idle
                    || matches!(reply.outcome, SliceOutcome::Stopped(_))
                {
                    made_progress = true;
                }

                for (seq, (tx_local_ns, frame)) in reply.tx_frames.into_iter().enumerate() {
                    let tx_cns = self.nodes[idx].local_to_cluster_ns(tx_local_ns);
                    all_tx.push((tx_cns, idx, seq, frame));
                }
                if !reply.vsock_closed.is_empty() {
                    self.switch.on_vsock_closed(idx, &reply.vsock_closed);
                }
                for (seq, (vs_local_ns, conn_id, req)) in
                    reply.vsock_requests.into_iter().enumerate()
                {
                    let vs_cns = self.nodes[idx].local_to_cluster_ns(vs_local_ns);
                    all_vsock.push((vs_cns, idx, seq, conn_id, req));
                }

                // Drain queued RX frames for EVERY node that ran, including
                // nodes that freed ring slots and went idle in the same slice.
                self.drain_pending_rx(idx, &mut net_events)?;

                if let SliceOutcome::Stopped(stop) = reply.outcome {
                    self.nodes[idx].exited = true;
                    self.nodes[idx].last_stop = Some(stop);
                }

                if let Some(pw) = probe_watch.as_mut()
                    && pw.is_watched[idx]
                    && reply.probe_hits.len() == pw.hashes.len()
                {
                    pw.live_hits[idx] = reply.probe_hits;
                    pw.vm_gens[idx] = self.nodes[idx].vm_gen;
                }
            }

            // Sort collected TX frames canonically by `(tx_cluster_ns, src, seq)`
            // before touching switch state or emitting `NetEvent`s.
            all_tx.sort_by_key(|&(tx_cns, src, seq, _)| (tx_cns, src, seq));
            for (tx_cns, src, _seq, frame) in all_tx {
                obs.net_tx_frame(tx_cns, src, &frame);
                let signals = self.switch.on_tx(tx_cns, src, frame, &mut net_events);
                for sig in &signals {
                    obs.control_signal(sig);
                }
            }
            all_vsock.sort_by_key(|&(vs_cns, src, seq, conn_id, _)| (vs_cns, src, seq, conn_id));
            for (vs_cns, src, _seq, conn_id, req) in all_vsock {
                let (signals, resps) = self.switch.on_vsock_http(vs_cns, src, conn_id, &req);
                for sig in &signals {
                    obs.control_signal(sig);
                }
                for (dst, cid, resp) in resps {
                    self.deliver_or_defer_vsock_response(dst, vs_cns, cid, resp)?;
                }
            }
            self.flush_net_events(&mut net_events, obs);

            // Advance monotone cluster_ns to the post-round GVT floor.
            self.advance_cluster_ns_after_round();
            if made_progress {
                self.cluster_step += 1;
            }

            if let Some(pw) = probe_watch.as_mut() {
                let mut per_node = vec![Vec::with_capacity(pw.watched_nodes.len()); pw.names.len()];
                for &idx in &pw.watched_nodes {
                    if idx >= n {
                        continue;
                    }
                    if self.nodes[idx].vm_gen != pw.vm_gens[idx] {
                        pw.live_hits[idx].fill(0);
                        pw.vm_gens[idx] = self.nodes[idx].vm_gen;
                    }
                    let carry = self.nodes[idx].coverage_carry.as_deref();
                    for (p, &h) in pw.hashes.iter().enumerate() {
                        let live = pw.live_hits[idx].get(p).copied().unwrap_or(0);
                        let carry_hits = carry.map_or(0, |c| c.probe_hits_by_hash(h));
                        per_node[p].push((idx, live.saturating_add(carry_hits)));
                    }
                }
                let legacy: Vec<u64> = pw
                    .names
                    .iter()
                    .map(|name| self.switch.legacy_probes().get(name).copied().unwrap_or(0))
                    .collect();
                if obs.on_probe_hits(self.cluster_ns, self.cluster_step, &per_node, &legacy) {
                    return Ok(self.outcome(ClusterStop::Paused));
                }
            }

            if any_interrupted {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    return Ok(self.outcome(ClusterStop::TimedOut));
                }
                return Ok(self.outcome(ClusterStop::Paused));
            }

            if !made_progress {
                bail!(
                    "cluster round made no progress at cluster_ns={} step={}",
                    self.cluster_ns,
                    self.cluster_step
                );
            }
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "local cluster slice execution parameters"
    )]
    fn run_local_node_slice(
        m: &mut Machine,
        horizon_local: u64,
        horizon_cluster_ns: u64,
        max_steps: u64,
        step_base: u64,
        allow_idle_skip: bool,
        deadline_expired: Option<&std::sync::atomic::AtomicBool>,
        wants_trace_records: bool,
        watch_probe_hashes: &[u64],
    ) -> Result<SliceReply> {
        let mut buf = BufferingObserver {
            step_base,
            wants_trace_records,
            events: SliceEvents::default(),
        };
        let outcome = if deadline_expired
            .is_some_and(|e| e.load(std::sync::atomic::Ordering::Acquire))
        {
            SliceOutcome::Interrupted
        } else {
            m.set_coverage_now(horizon_cluster_ns)?;
            let res = m.run_cluster_slice(horizon_local, max_steps, allow_idle_skip, &mut buf);
            SliceOutcome::from_outcome(res?)?
        };
        let tx_frames = m.take_tx_frames();
        let vsock_requests = m.take_vsock_requests();
        let vsock_closed = m.take_vsock_closed_conns();
        let meta = NodeMeta::from_machine(m);
        let probe_hits = m.probe_hits_by_hash(watch_probe_hashes);
        Ok(SliceReply {
            outcome,
            meta,
            events: buf.events,
            tx_frames,
            vsock_requests,
            vsock_closed,
            probe_hits,
        })
    }

    fn execute_batch(
        &mut self,
        batch: &[(usize, u64, u64, u64, bool)],
        deadline: Option<Instant>,
        deadline_expired: Option<&std::sync::atomic::AtomicBool>,
        wants_trace_records: bool,
        probe_watch: Option<(&[u64], &[bool])>,
    ) -> Result<Vec<(usize, SliceReply)>> {
        let mut results: HashMap<usize, SliceReply> = HashMap::with_capacity(batch.len());
        let hashes_for = |idx: usize| -> &[u64] {
            match probe_watch {
                Some((hashes, is_watched)) if is_watched.get(idx).copied().unwrap_or(false) => {
                    hashes
                }
                _ => &[],
            }
        };

        if self.config.parallel {
            // Dispatch all worker-backed nodes concurrently first.
            let mut dispatched_workers: Vec<(usize, u64)> = Vec::new();
            for &(idx, horizon_local, horizon_cluster_ns, max_steps, allow_idle_skip) in batch {
                let step_base = self.nodes[idx].step_base;
                if let NodeBackend::Worker(w) = &self.nodes[idx].backend {
                    let slice_id = w.next_slice_id();
                    w.send(WorkerReq::RunSlice {
                        slice_id,
                        horizon_local,
                        horizon_cluster_ns,
                        max_steps,
                        step_base,
                        allow_idle_skip,
                        wants_trace_records,
                        watch_probe_hashes: hashes_for(idx).to_vec(),
                    })?;
                    dispatched_workers.push((idx, slice_id));
                }
            }

            // Run any local-backed nodes inline (sharing the run-scoped
            // watchdog so 1-node Linux clusters respect wall deadlines without
            // spawning an OS thread per slice).
            for &(idx, horizon_local, horizon_cluster_ns, max_steps, allow_idle_skip) in batch {
                let step_base = self.nodes[idx].step_base;
                if let NodeBackend::Local(opt) = &mut self.nodes[idx].backend {
                    let m = opt.as_mut().expect("runnable node has a live Machine");
                    let reply = Self::run_local_node_slice(
                        m,
                        horizon_local,
                        horizon_cluster_ns,
                        max_steps,
                        step_base,
                        allow_idle_skip,
                        deadline_expired,
                        wants_trace_records,
                        hashes_for(idx),
                    )?;
                    results.insert(idx, reply);
                }
            }

            // Collect all worker replies, re-interrupting active workers every
            // 50ms once `deadline` expires so a one-shot HVF `hv_vcpus_exit` or
            // KVM signal that lands right before vCPU entry cannot wedge a
            // spinning guest forever. Each kick is scoped to the worker's
            // current `slice_id` and skipped when a reply is already queued.
            const INTERRUPT_RETRY: Duration = Duration::from_millis(50);
            let mut timed_out = false;
            for (pos, &(idx, _slice_id)) in dispatched_workers.iter().enumerate() {
                let w = match &self.nodes[idx].backend {
                    NodeBackend::Worker(w) => w,
                    NodeBackend::Local(_) => unreachable!(),
                };
                let resp = if let Some(d) = deadline
                    && !timed_out
                {
                    let rem = d.saturating_duration_since(Instant::now());
                    match w.recv_timeout(rem) {
                        Ok(r) => r,
                        Err(RecvTimeoutError::Timeout) => {
                            timed_out = true;
                            loop {
                                for &(widx, w_slice_id) in &dispatched_workers[pos..] {
                                    if let NodeBackend::Worker(worker) = &self.nodes[widx].backend {
                                        worker.interrupt(w_slice_id);
                                    }
                                }
                                match w.recv_timeout(INTERRUPT_RETRY) {
                                    Ok(r) => break r,
                                    Err(RecvTimeoutError::Timeout) => continue,
                                    Err(RecvTimeoutError::Disconnected) => {
                                        bail!(
                                            "cluster worker for node {} panicked or disconnected",
                                            self.nodes[idx].cfg.name
                                        );
                                    }
                                }
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => {
                            bail!(
                                "cluster worker for node {} panicked or disconnected",
                                self.nodes[idx].cfg.name
                            );
                        }
                    }
                } else if timed_out {
                    match w.try_recv() {
                        Ok(r) => r,
                        Err(TryRecvError::Disconnected) => {
                            bail!(
                                "cluster worker for node {} panicked or disconnected",
                                self.nodes[idx].cfg.name
                            );
                        }
                        Err(TryRecvError::Empty) => loop {
                            for &(widx, w_slice_id) in &dispatched_workers[pos..] {
                                if let NodeBackend::Worker(worker) = &self.nodes[widx].backend {
                                    worker.interrupt(w_slice_id);
                                }
                            }
                            match w.recv_timeout(INTERRUPT_RETRY) {
                                Ok(r) => break r,
                                Err(RecvTimeoutError::Timeout) => continue,
                                Err(RecvTimeoutError::Disconnected) => {
                                    bail!(
                                        "cluster worker for node {} panicked or disconnected",
                                        self.nodes[idx].cfg.name
                                    );
                                }
                            }
                        },
                    }
                } else {
                    w.recv()?
                };
                let reply = match resp {
                    WorkerResp::Slice(res) => (*res)?,
                    _ => bail!(
                        "unexpected response to RunSlice from node {}",
                        self.nodes[idx].cfg.name
                    ),
                };
                results.insert(idx, reply);
            }
        } else {
            // Sequential execution: run one node at a time even when nodes are
            // isolated in worker processes (macOS HVF).
            const INTERRUPT_RETRY: Duration = Duration::from_millis(50);
            for &(idx, horizon_local, horizon_cluster_ns, max_steps, allow_idle_skip) in batch {
                let step_base = self.nodes[idx].step_base;
                let reply = match &mut self.nodes[idx].backend {
                    NodeBackend::Local(opt) => {
                        let m = opt.as_mut().expect("runnable node has a live Machine");
                        Self::run_local_node_slice(
                            m,
                            horizon_local,
                            horizon_cluster_ns,
                            max_steps,
                            step_base,
                            allow_idle_skip,
                            deadline_expired,
                            wants_trace_records,
                            hashes_for(idx),
                        )?
                    }
                    NodeBackend::Worker(w) => {
                        let slice_id = w.next_slice_id();
                        w.send(WorkerReq::RunSlice {
                            slice_id,
                            horizon_local,
                            horizon_cluster_ns,
                            max_steps,
                            step_base,
                            allow_idle_skip,
                            wants_trace_records,
                            watch_probe_hashes: hashes_for(idx).to_vec(),
                        })?;
                        let resp = if let Some(d) = deadline {
                            let rem = d.saturating_duration_since(Instant::now());
                            match w.recv_timeout(rem) {
                                Ok(r) => r,
                                Err(RecvTimeoutError::Timeout) => loop {
                                    w.interrupt(slice_id);
                                    match w.recv_timeout(INTERRUPT_RETRY) {
                                        Ok(r) => break r,
                                        Err(RecvTimeoutError::Timeout) => continue,
                                        Err(RecvTimeoutError::Disconnected) => {
                                            bail!(
                                                "cluster worker for node {} panicked or disconnected",
                                                self.nodes[idx].cfg.name
                                            );
                                        }
                                    }
                                },
                                Err(RecvTimeoutError::Disconnected) => {
                                    bail!(
                                        "cluster worker for node {} panicked or disconnected",
                                        self.nodes[idx].cfg.name
                                    );
                                }
                            }
                        } else {
                            w.recv()?
                        };
                        match resp {
                            WorkerResp::Slice(res) => (*res)?,
                            _ => bail!(
                                "unexpected response to RunSlice from node {}",
                                self.nodes[idx].cfg.name
                            ),
                        }
                    }
                };
                let interrupted = reply.outcome == SliceOutcome::Interrupted;
                results.insert(idx, reply);
                if interrupted {
                    break;
                }
            }
        }

        // Return replies in strict `batch` (ascending node index) order.
        let mut ordered = Vec::with_capacity(results.len());
        for &(idx, _, _, _, _) in batch {
            if let Some(reply) = results.remove(&idx) {
                ordered.push((idx, reply));
            }
        }
        Ok(ordered)
    }

    fn compute_lookahead(&self) -> (Vec<u64>, Vec<u64>) {
        let states: Vec<NodeExecState> = self
            .nodes
            .iter()
            .map(|node| {
                if node.is_runnable() {
                    NodeExecState::Runnable {
                        cluster_ns: node.cluster_ns,
                    }
                } else if node.is_alive() && !node.paused {
                    NodeExecState::Idle {
                        next_timer_ns: node.next_timer_cluster_ns(),
                    }
                } else {
                    NodeExecState::Dead
                }
            })
            .collect();
        let next_rx: Vec<Option<u64>> = (0..self.nodes.len())
            .map(|i| self.switch.next_delivery_for(i))
            .collect();
        let (earliest_tx, mut incoming_bound) = compute_lookahead_from(
            &states,
            &next_rx,
            |a, b| self.switch.is_blocked(a, b),
            |a, b| self.switch.link_min_latency_ns(a, b),
        );
        if self.switch.control_enabled() {
            let cl = self.switch.control_latency_ns();
            for (i, bound) in incoming_bound.iter_mut().enumerate() {
                let et = earliest_tx[i];
                if et != u64::MAX {
                    *bound = (*bound).min(et.saturating_add(cl));
                }
            }
        }
        (earliest_tx, incoming_bound)
    }

    /// Number of waiting barrier connections released by the most recent
    /// [`FaultKind::ControlRelease`].
    pub fn last_control_released(&self) -> usize {
        self.switch.last_control_released()
    }

    /// Virtual IPv4 address of the switch-resident coordinator / host gateway.
    pub fn control_ip(&self) -> Option<[u8; 4]> {
        self.switch.control_ip()
    }

    /// Enables live host-to-guest TCP bridging on non-80 ports of `CONTROL_MAC`
    /// for interactive read-only fork inspection (`rewind cluster forward`).
    pub fn enable_host_bridge(&mut self, fallback_ip: [u8; 4]) {
        self.switch.enable_host_bridge(fallback_ip);
    }

    /// Injects a raw Ethernet frame from the host TCP bridge toward `dst_node`.
    pub fn inject_host_frame(&mut self, dst_node: usize, frame: Vec<u8>) {
        self.switch
            .inject_host_frame(self.cluster_ns, dst_node, frame);
    }

    /// Drains all guest Ethernet frames received on the host TCP bridge.
    pub fn drain_host_rx(&mut self) -> Vec<(u64, usize, Vec<u8>)> {
        self.switch.drain_host_rx()
    }

    /// Disarms all remaining future scheduled faults and nemesis ticks (and
    /// removes the virtual-time cap) so an interactive read-only fork stays
    /// alive indefinitely while being inspected.
    pub fn disarm_future_faults(&mut self) {
        self.switch.disarm_future_faults();
        self.config.max_virtual_ns = None;
        self.config.stop_at_step = None;
    }

    fn advance_cluster_ns_after_round(&mut self) {
        let min_runnable = self
            .nodes
            .iter()
            .filter(|node| node.is_runnable())
            .map(|node| node.cluster_ns)
            .min();
        let min_idle_timer = self
            .nodes
            .iter()
            .filter(|node| node.is_alive() && !node.is_runnable())
            .filter_map(LiveNode::next_timer_cluster_ns)
            .min();
        let min_rx = self.switch.next_delivery_ns();

        let next_ns = if let Some(min_r) = min_runnable {
            [Some(min_r), min_idle_timer, min_rx]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(min_r)
        } else {
            let max_node = self
                .nodes
                .iter()
                .map(|node| node.cluster_ns)
                .max()
                .unwrap_or(0);
            let floor = [min_idle_timer, min_rx]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(u64::MAX);
            max_node.min(floor)
        };
        self.cluster_ns = self.cluster_ns.max(next_ns);
    }

    fn advance_idle_node_to(&mut self, idx: usize, wake_cluster_ns: u64) -> Result<()> {
        let wake = wake_cluster_ns.max(self.nodes[idx].cluster_ns);
        let mut target_local = self.nodes[idx].cluster_to_local_ns(wake);
        if let Some(deadline_local) = self.nodes[idx].timer_deadline()
            && self.nodes[idx].local_deadline_to_cluster_ns(deadline_local) <= wake
        {
            target_local = target_local.max(deadline_local);
        }
        self.nodes[idx].cluster_ns = wake;
        self.nodes[idx].advance_idle_to(target_local)?;
        Ok(())
    }

    fn fire_due_timed_faults_and_apply(
        &mut self,
        up_to_ns: u64,
        net_events: &mut Vec<NetEvent>,
        obs: &mut dyn ClusterObserver,
    ) -> Result<bool> {
        let mut any_fired = false;
        loop {
            let mut fault_actions = Vec::new();
            let fire_res = {
                let mut hooks = ClusterFaultHooks {
                    nodes: &mut self.nodes,
                    cluster_ns: self.cluster_ns,
                    min_skew_ns: self.min_skew_ns,
                    dirty_log: self.dirty_log,
                };
                self.switch.fire_due_timed_faults_with(
                    up_to_ns,
                    net_events,
                    &mut fault_actions,
                    &mut hooks,
                )
            };
            let batch_fired = !net_events.is_empty() || !fault_actions.is_empty();
            self.flush_net_events(net_events, obs);
            for (at_ns, action) in fault_actions {
                self.apply_fault_action(action, at_ns, net_events)?;
            }
            self.flush_net_events(net_events, obs);
            if batch_fired {
                any_fired = true;
                self.cluster_step += 1;
            }
            fire_res?;
            if let Some(branch) = self.switch.peek_next_due_timed_apply_branch(up_to_ns) {
                self.branch_in_place_inner(&branch, Some(obs))?;
                self.switch.consume_next_timed_fault();
                any_fired = true;
                continue;
            }
            break;
        }
        Ok(any_fired)
    }

    fn apply_fault_action(
        &mut self,
        action: FaultAction,
        at_ns: u64,
        events: &mut Vec<NetEvent>,
    ) -> Result<()> {
        match action {
            FaultAction::Pause(idx) => {
                if let Some(node) = self.nodes.get_mut(idx)
                    && node.is_alive()
                {
                    node.paused = true;
                }
            }
            FaultAction::Resume(idx) => {
                if idx < self.nodes.len() && self.nodes[idx].is_alive() && self.nodes[idx].paused {
                    self.nodes[idx].paused = false;
                    let wake_ns = at_ns.max(self.cluster_ns).max(self.nodes[idx].cluster_ns);
                    let target_local = self.nodes[idx].cluster_to_local_ns(wake_ns);
                    self.nodes[idx].cluster_ns = wake_ns;
                    self.nodes[idx].advance_idle_to(target_local)?;
                    self.drain_pending_rx(idx, events)?;
                    self.drain_pending_vsock_responses(idx)?;
                }
            }
            FaultAction::StepClock(idx, delta_ns) => {
                if idx < self.nodes.len() && self.nodes[idx].is_alive() && delta_ns > 0 {
                    let anchor_cns = at_ns.max(self.cluster_ns).max(self.nodes[idx].cluster_ns);
                    let cur_local = self.nodes[idx]
                        .cluster_to_local_ns(anchor_cns)
                        .max(self.nodes[idx].local_now());
                    let new_local = cur_local.saturating_add(delta_ns);
                    self.nodes[idx].boot_cluster_ns = anchor_cns;
                    self.nodes[idx].local_base_ns = new_local;
                    if !self.nodes[idx].paused {
                        self.nodes[idx].cluster_ns = anchor_cns;
                        self.nodes[idx].advance_idle_to(new_local)?;
                    }
                }
            }
            FaultAction::SetClockDrift(idx, drift_ppm) => {
                if idx < self.nodes.len() && self.nodes[idx].is_alive() {
                    let anchor_cns = at_ns.max(self.cluster_ns).max(self.nodes[idx].cluster_ns);
                    let cur_local = self.nodes[idx]
                        .cluster_to_local_ns(anchor_cns)
                        .max(self.nodes[idx].local_now());
                    self.nodes[idx].boot_cluster_ns = anchor_cns;
                    self.nodes[idx].local_base_ns = cur_local;
                    self.nodes[idx].clock_drift_ppm = drift_ppm;
                }
            }
            FaultAction::SendInput(idx, data) => {
                if idx < self.nodes.len() {
                    if self.nodes[idx].is_alive() && !self.nodes[idx].is_runnable() {
                        let wake_ns = at_ns.max(self.cluster_ns);
                        self.advance_idle_node_to(idx, wake_ns)?;
                    }
                    self.nodes[idx].send_input(data)?;
                }
            }
            FaultAction::HidEvents(idx, events) => {
                if idx < self.nodes.len() {
                    if self.nodes[idx].is_alive() && !self.nodes[idx].is_runnable() {
                        let wake_ns = at_ns.max(self.cluster_ns);
                        self.advance_idle_node_to(idx, wake_ns)?;
                    }
                    self.nodes[idx].send_hid(events)?;
                }
            }
            FaultAction::Buggify => self.push_buggify()?,
            FaultAction::VsockResponse(idx, conn_id, resp) => {
                self.deliver_or_defer_vsock_response(idx, at_ns, conn_id, resp)?;
            }
        }
        Ok(())
    }

    fn deliver_or_defer_vsock_response(
        &mut self,
        idx: usize,
        at_ns: u64,
        conn_id: u64,
        resp: Vec<u8>,
    ) -> Result<()> {
        if idx >= self.nodes.len() || !self.nodes[idx].is_alive() {
            return Ok(());
        }
        if self.nodes[idx].paused {
            if self.nodes[idx].pending_vsock_responses.len() < 512 {
                self.nodes[idx]
                    .pending_vsock_responses
                    .push_back((conn_id, resp));
            }
            return Ok(());
        }
        if !self.nodes[idx].is_runnable() {
            let wake_ns = at_ns.max(self.cluster_ns);
            self.advance_idle_node_to(idx, wake_ns)?;
        }
        self.nodes[idx].deliver_vsock_response(conn_id, resp)?;
        Ok(())
    }

    fn drain_pending_vsock_responses(&mut self, idx: usize) -> Result<()> {
        while let Some((conn_id, resp)) = self.nodes[idx].pending_vsock_responses.pop_front() {
            self.nodes[idx].deliver_vsock_response(conn_id, resp)?;
        }
        Ok(())
    }

    fn deliver_due_frames_all(&mut self, up_to_ns: u64, events: &mut Vec<NetEvent>) -> Result<()> {
        let due = self.switch.pop_due_frames(up_to_ns);
        for frame in due {
            self.deliver_single_frame(frame, events)?;
        }
        Ok(())
    }

    fn deliver_due_frames_for(
        &mut self,
        dst: usize,
        up_to_ns: u64,
        events: &mut Vec<NetEvent>,
    ) -> Result<usize> {
        let due = self.switch.pop_due_frames_for(dst, up_to_ns);
        let count = due.len();
        for frame in due {
            self.deliver_single_frame(frame, events)?;
        }
        Ok(count)
    }

    fn deliver_single_frame(
        &mut self,
        frame: InFlightFrame,
        events: &mut Vec<NetEvent>,
    ) -> Result<()> {
        let dst = frame.dst;
        if self.switch.is_crashed(dst) || !self.nodes[dst].is_alive() {
            self.switch
                .note_dropped(frame.deliver_at_ns, &frame, DropReason::NodeCrashed, events);
            return Ok(());
        }
        if self.switch.is_blocked(frame.src, dst) {
            self.switch
                .note_dropped(frame.deliver_at_ns, &frame, DropReason::Partitioned, events);
            return Ok(());
        }
        // Paused nodes freeze their vCPU and queue arriving packets until resumed.
        if self.nodes[dst].paused {
            if self.nodes[dst].pending_rx.len() < 512 {
                self.nodes[dst].pending_rx.push_back(frame);
            } else {
                self.switch
                    .note_dropped(frame.deliver_at_ns, &frame, DropReason::RxOverflow, events);
            }
            return Ok(());
        }
        // Bring idle destination node's clock up to the packet arrival time
        // before delivering the RX interrupt.
        if !self.nodes[dst].is_runnable() && self.nodes[dst].cluster_ns < frame.deliver_at_ns {
            self.advance_idle_node_to(dst, frame.deliver_at_ns)?;
        }

        // Preserve strict FIFO ordering when older frames are queued in pending_rx.
        self.drain_pending_rx(dst, events)?;
        let delivered_at = frame.deliver_at_ns.max(self.nodes[dst].cluster_ns);
        if !self.nodes[dst].pending_rx.is_empty() {
            if self.nodes[dst].pending_rx.len() < 512 {
                self.nodes[dst].pending_rx.push_back(frame);
            } else {
                self.switch
                    .note_dropped(delivered_at, &frame, DropReason::RxOverflow, events);
            }
            return Ok(());
        }

        let delivered = self.nodes[dst].deliver_rx_frame(&frame.frame)?;
        if delivered {
            self.switch.note_delivered_at(delivered_at, &frame, events);
        } else if self.nodes[dst].pending_rx.len() < 512 {
            self.nodes[dst].pending_rx.push_back(frame);
        } else {
            self.switch
                .note_dropped(delivered_at, &frame, DropReason::RxOverflow, events);
        }
        Ok(())
    }

    fn drain_pending_rx(&mut self, idx: usize, events: &mut Vec<NetEvent>) -> Result<()> {
        while let Some(front) = self.nodes[idx].pending_rx.front().cloned() {
            let delivered_at = front.deliver_at_ns.max(self.nodes[idx].cluster_ns);
            let delivered = self.nodes[idx].deliver_rx_frame(&front.frame)?;
            if delivered {
                self.nodes[idx].pending_rx.pop_front();
                self.switch.note_delivered_at(delivered_at, &front, events);
            } else {
                break;
            }
        }
        Ok(())
    }

    fn flush_net_events(&self, events: &mut Vec<NetEvent>, obs: &mut dyn ClusterObserver) {
        for ev in events.drain(..) {
            obs.net_event(&ev);
        }
    }

    fn stop_condition_met(&self) -> bool {
        match self.config.stop_when {
            StopWhen::All => self.nodes.iter().all(|n| n.exited),
            StopWhen::Any => self.nodes.iter().any(|n| n.exited),
            StopWhen::Driver => {
                let has_driver = self.nodes.iter().any(|n| n.cfg.role == NodeRole::Driver);
                if has_driver {
                    self.nodes
                        .iter()
                        .filter(|n| n.cfg.role == NodeRole::Driver)
                        .all(|n| n.exited)
                } else {
                    self.nodes.iter().all(|n| n.exited)
                }
            }
        }
    }

    fn outcome(&self, stop: ClusterStop) -> ClusterOutcome {
        let nodes = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| ClusterNodeOutcome {
                name: n.cfg.name.clone(),
                role: n.cfg.role,
                steps: n.total_steps(),
                local_ns: n.local_now(),
                boot_count: n.boot_count,
                crashed: self.switch.is_crashed(i),
                stop: n.last_stop.map(|s| format!("{s:?}")),
            })
            .collect();
        ClusterOutcome {
            stop,
            cluster_ns: self.cluster_ns,
            cluster_step: self.cluster_step,
            nodes,
            net_stats: self.switch.stats(),
        }
    }
}

/// Ephemeral in-memory page map used by [`Cluster::clone_node_machine`] for
/// zero-perturbation live file inspection. Uses monotonic non-zero page IDs
/// to avoid hashing overhead while keeping zero pages distinct.
#[derive(Debug, Default, Serialize, Deserialize)]
struct MemPages {
    next_id: u64,
    pages: HashMap<[u8; 32], Vec<u8>>,
}

impl Pages for MemPages {
    fn put_all(&mut self, pages: &[&[u8]]) -> Result<Vec<[u8; 32]>> {
        let mut hashes = Vec::with_capacity(pages.len());
        for p in pages {
            self.next_id += 1;
            let mut key = [0u8; 32];
            key[..8].copy_from_slice(&self.next_id.to_le_bytes());
            self.pages.insert(key, p.to_vec());
            hashes.push(key);
        }
        Ok(hashes)
    }

    fn get(&self, hash: &[u8; 32], out: &mut [u8]) -> Result<()> {
        let data = self
            .pages
            .get(hash)
            .context("missing page in ephemeral snapshot")?;
        out.copy_from_slice(data);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::NemesisConfig;

    #[test]
    fn lookahead_respects_per_link_latencies_and_partitions() {
        // Node 0 & 1 connected with 2ms latency; Node 2 symmetrically
        // partitioned from both.
        let states = [
            NodeExecState::Runnable {
                cluster_ns: 10_000_000,
            },
            NodeExecState::Runnable {
                cluster_ns: 11_000_000,
            },
            NodeExecState::Runnable {
                cluster_ns: 1_000_000,
            },
        ];
        let next_rx = [None, None, None];
        let is_blocked = |a: usize, b: usize| (a == 2) != (b == 2);
        let lat = |a: usize, b: usize| {
            if a == 0 && b == 1 {
                2_000_000
            } else {
                3_000_000
            }
        };

        let (et, bound) = compute_lookahead_from(&states, &next_rx, is_blocked, lat);
        assert_eq!(et, [10_000_000, 11_000_000, 1_000_000]);
        // Node 0 constrained only by Node 1 (11ms + 3ms = 14ms), NOT Node 2.
        assert_eq!(bound[0], 14_000_000);
        // Node 1 constrained only by Node 0 (10ms + 2ms = 12ms), NOT Node 2.
        assert_eq!(bound[1], 12_000_000);
        // Node 2 is partitioned from all peers -> completely unconstrained!
        assert_eq!(bound[2], u64::MAX);
    }

    #[test]
    fn lookahead_propagates_idle_timers_and_multihop_null_messages() {
        // Node 0 runnable at 0, Node 1 idle with timer at 100ms, Node 2 runnable at 0.
        // Link 0 -> 2 is blocked, so 0 can only reach 2 via idle Node 1 (0 -> 1 -> 2).
        let states = [
            NodeExecState::Runnable { cluster_ns: 0 },
            NodeExecState::Idle {
                next_timer_ns: Some(100_000_000),
            },
            NodeExecState::Runnable { cluster_ns: 0 },
        ];
        let next_rx = [None, None, None];
        let is_blocked = |a: usize, b: usize| (a == 0 && b == 2) || (a == 2 && b == 0);
        let lat = |_: usize, _: usize| 2_000_000;

        let (et, bound) = compute_lookahead_from(&states, &next_rx, is_blocked, lat);
        // Node 1 could be woken by Node 0 or Node 2 at 0 + 2ms = 2ms!
        assert_eq!(et[1], 2_000_000);
        // Therefore Node 0 and Node 2 can safely advance up to 2ms + 2ms = 4ms!
        assert_eq!(bound[0], 4_000_000);
        assert_eq!(bound[2], 4_000_000);

        // If Node 0 is idle with a timer at 50ms and Node 1 is runnable at 0 (no 1->0 link),
        // Node 1 does not block on idle Node 0 until 50ms + 2ms = 52ms!
        let states2 = [
            NodeExecState::Idle {
                next_timer_ns: Some(50_000_000),
            },
            NodeExecState::Runnable { cluster_ns: 0 },
        ];
        let is_blocked2 = |a: usize, b: usize| a == 1 && b == 0;
        let (et2, bound2) = compute_lookahead_from(&states2, &[None, None], is_blocked2, lat);
        assert_eq!(et2[0], 50_000_000);
        assert_eq!(bound2[1], 52_000_000);
    }

    #[test]
    fn anchor_clock_drift_is_path_independent() {
        for drift_ppm in [-15_000, -500, -1, 0, 1, 500, 15_000] {
            let boot_c = 1_234_567;
            let local_base = 25_000_000;
            // Converting directly to `t` matches regardless of any intermediate pauses.
            let t1 = boot_c + 100_001;
            let t2 = boot_c + 500_003;
            let l1 = anchor_cluster_to_local_ns(boot_c, local_base, drift_ppm, t1);
            let l2 = anchor_cluster_to_local_ns(boot_c, local_base, drift_ppm, t2);
            assert!(l2 > l1);
            // Deadline rounding up ensures cluster_to_local(deadline_to_cluster(d)) >= d.
            for delta in [1u64, 7, 13, 1_000, 999_999, 10_000_001] {
                let d_local = local_base + delta;
                let d_cluster =
                    anchor_local_deadline_to_cluster_ns(boot_c, local_base, drift_ppm, d_local);
                let back = anchor_cluster_to_local_ns(boot_c, local_base, drift_ppm, d_cluster);
                assert!(
                    back >= d_local,
                    "drift={drift_ppm} delta={delta}: back={back} < d_local={d_local}"
                );
            }
        }
    }

    fn dummy_node_cfg(name: &str) -> ClusterNodeConfig {
        ClusterNodeConfig {
            name: name.into(),
            role: NodeRole::Service,
            config: Config {
                kernel: PathBuf::new(),
                initrd: Vec::new(),
                image: None,
                layers: Vec::new(),
                mem_bytes: 0,
                cmdline: String::new(),
                seed: [0u8; 32],
                epoch: 0,
                quantum: 1,
                schedule: rewind_trace::schedule::Schedule::default(),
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
                disk_attached: false,
                nested_kvm: false,
                coverage: true,
                virtio_devices: true,
                virtio_devices_v2: true,
                fast_cluster_exits: false,
            },
            base_seed: 1,
            clock_skew_ns: 0,
            clock_drift_ppm: 0,
        }
    }

    fn dummy_local_cluster(disk: Option<Arc<Mutex<crate::disk::VirtualDisk>>>) -> Cluster {
        let node_cfg = dummy_node_cfg("n0");
        let net_cfg = NetSwitchConfig {
            node_count: 1,
            latency_ns: 2_000_000,
            jitter_ns: 0,
            seed: 11,
            ..NetSwitchConfig::default()
        };
        let cluster_cfg = ClusterConfig {
            nodes: vec![node_cfg.clone()],
            network: net_cfg.clone(),
            stop_when: StopWhen::All,
            max_virtual_ns: None,
            stop_at_step: None,
            slice_ns: 1_000_000,
            parallel: false,
        };
        let node = LiveNode {
            #[cfg(target_os = "macos")]
            node_idx: 0,
            cfg: node_cfg,
            backend: NodeBackend::Local(None),
            vm_gen: 1,
            next_vm_gen: 2,
            parked_machines: BTreeMap::new(),
            #[cfg(target_os = "macos")]
            parked_workers: BTreeMap::new(),
            disk,
            disk_checkpoints: BTreeMap::new(),
            meta: None,
            cluster_ns: 500,
            boot_cluster_ns: 0,
            local_base_ns: 0,
            clock_drift_ppm: 0,
            boot_count: 1,
            step_base: 42,
            exited: false,
            paused: true,
            reset_switches_next: false,
            reset_io_next: false,
            last_stop: None,
            pending_rx: VecDeque::new(),
            pending_vsock_responses: VecDeque::new(),
            coverage_carry: None,
            carry_gen: 0,
            syscall_clear_gen: 0,
            active_schedule: rewind_trace::schedule::Schedule::default(),
        };
        Cluster {
            config: cluster_cfg,
            dirty_log: DirtyLog::On,
            nodes: vec![node],
            switch: NetSwitch::new(net_cfg),
            cluster_ns: 500,
            cluster_step: 7,
            min_skew_ns: 0,
            checkpoints: BTreeMap::new(),
            next_checkpoint_id: 0,
            poisoned: None,
        }
    }

    /// Findings #1290 and #1352: if `on_power_loss()` fails during a cluster
    /// crash fault, neither `NetSwitch` (crashed set, stats, events) nor
    /// `LiveNode` (`coverage_carry`, `step_base`, `paused`) nor `cluster_step`
    /// may be mutated.
    #[test]
    fn failed_crash_is_transactional_across_cluster_and_switch() {
        struct RecordingObs(Vec<NetEvent>);
        impl ClusterObserver for RecordingObs {
            fn net_event(&mut self, event: &NetEvent) {
                self.0.push(event.clone());
            }
        }

        let disk = Arc::new(Mutex::new(crate::disk::VirtualDisk::new(1)));
        let disk_poison = Arc::clone(&disk);
        let _ = std::thread::spawn(move || {
            let _guard = disk_poison.lock().unwrap();
            panic!("poison virtual disk mutex for adversarial crash test");
        })
        .join();
        assert!(disk.is_poisoned());

        let mut initial_carry = Coverage::default();
        initial_carry.edges.insert(0x99, vec![3]);
        let mut cluster = dummy_local_cluster(Some(disk));
        cluster.nodes[0].coverage_carry = Some(Box::new(initial_carry.clone()));

        let mut obs = RecordingObs(Vec::new());
        assert!(
            cluster
                .apply_fault_now(&FaultKind::Crash { node: 0 }, &mut obs)
                .is_err(),
            "poisoned disk must fail cluster crash"
        );
        assert!(
            !cluster.switch.is_crashed(0),
            "switch must not mark node crashed after failed crash"
        );
        assert_eq!(cluster.switch.stats().crashes, 0);
        assert!(
            obs.0.is_empty(),
            "switch must not emit NodeCrash after failed crash: {:?}",
            obs.0
        );
        assert_eq!(cluster.cluster_step, 7);
        assert_eq!(cluster.nodes[0].step_base, 42);
        assert!(cluster.nodes[0].paused);
        assert_eq!(
            cluster.nodes[0].coverage_carry.as_deref(),
            Some(&initial_carry)
        );
    }

    /// Finding #1572: when a branch applies a reversible fault (Pause) and a
    /// subsequent fault (Crash) fails, the entire branch must roll back cleanly
    /// with zero events emitted to the observer and no unobserved paused state.
    #[test]
    fn failed_observed_branch_rolls_back_prior_fault_and_emits_no_events() {
        struct RecordingObs(Vec<NetEvent>);
        impl ClusterObserver for RecordingObs {
            fn net_event(&mut self, event: &NetEvent) {
                self.0.push(event.clone());
            }
        }

        let disk = Arc::new(Mutex::new(crate::disk::VirtualDisk::new(1)));
        let disk_poison = Arc::clone(&disk);
        let _ = std::thread::spawn(move || {
            let _guard = disk_poison.lock().unwrap();
            panic!("poison virtual disk mutex for adversarial branch test");
        })
        .join();
        assert!(disk.is_poisoned());

        let mut cluster = dummy_local_cluster(Some(disk));
        cluster.nodes[0].paused = false;
        let orig_seed = cluster.nodes[0].cfg.base_seed;
        let orig_step = cluster.cluster_step;

        let branch = BranchConfig {
            seed: 99,
            schedule: 7,
            faults: vec![
                FaultKind::Pause { node: 0 },
                FaultKind::Crash { node: 0 },
            ],
            ..BranchConfig::default()
        };
        let mut obs = RecordingObs(Vec::new());
        assert!(
            cluster.branch_in_place_observed(&branch, &mut obs).is_err(),
            "poisoned disk crash must fail observed branch"
        );
        assert!(
            !cluster.switch.is_paused(0),
            "prior Pause must be rolled back in switch"
        );
        assert!(
            !cluster.nodes[0].paused,
            "prior Pause must be rolled back on node"
        );
        assert!(!cluster.switch.is_crashed(0));
        assert_eq!(cluster.nodes[0].cfg.base_seed, orig_seed);
        assert_eq!(cluster.cluster_step, orig_step);
        assert!(
            obs.0.is_empty(),
            "failed branch must not emit partial events: {:?}",
            obs.0
        );
    }

    /// Finding #1355: checkpointing after branching must capture and restore
    /// the mutated `NetSwitchConfig` (seed, fault_window, jitter_ns, nemesis,
    /// buggify_enabled) rather than reverting to `self.config.network`.
    #[test]
    fn branched_checkpoint_preserves_switch_config_across_rewind() {
        let mut cluster = dummy_local_cluster(None);
        let root_cp = cluster.checkpoint().expect("root checkpoint");
        let nem = NemesisConfig {
            tick_ns: 25_000_000,
            partition_prob_ppm: 123_456,
            heal_prob_ppm: 200_000,
            crash_prob_ppm: 50_000,
            restart_prob_ppm: 300_000,
            max_crashed: 1,
            eligible_nodes: vec![0],
            clog_prob_ppm: 10_000,
            pause_prob_ppm: 20_000,
            ..NemesisConfig::default()
        };
        let branch_a = BranchConfig {
            seed: 0xdead_beef,
            schedule: 77,
            fault_window: 10_000..999_000_000,
            jitter_ns: Some(420_000),
            nemesis: Some(nem.clone()),
            buggify_enabled: true,
            ..BranchConfig::default()
        };
        cluster.branch_in_place(&branch_a).expect("branch A");
        let expected_seed = cluster.switch_config().seed;
        let branch_a_cp = cluster.checkpoint().expect("branch A checkpoint");

        // Mutate the switch again on a different branch, then rewind to branch_a_cp.
        let branch_b = BranchConfig {
            seed: 0x1234,
            schedule: 99,
            fault_window: 0..500,
            jitter_ns: Some(9_999_999),
            nemesis: None,
            buggify_enabled: false,
            ..BranchConfig::default()
        };
        cluster.branch_in_place(&branch_b).expect("branch B");
        assert_ne!(cluster.switch_config().seed, expected_seed);
        assert_eq!(cluster.switch_config().jitter_ns, 9_999_999);
        assert!(cluster.switch_config().nemesis.is_none());

        cluster.rewind(branch_a_cp).expect("rewind to branch A");
        let cfg = cluster.switch_config();
        assert_eq!(cfg.seed, expected_seed);
        assert_eq!(cfg.jitter_ns, 420_000);
        assert_eq!(cfg.fault_window, 10_000..999_000_000);
        assert!(cfg.buggify_enabled);
        assert_eq!(cfg.nemesis.as_ref().map(|n| n.tick_ns), Some(nem.tick_ns));
        assert_eq!(
            cfg.nemesis.as_ref().map(|n| n.partition_prob_ppm),
            Some(nem.partition_prob_ppm)
        );

        // Rewinding to the root checkpoint restores the original root switch config.
        cluster.rewind(root_cp).expect("rewind to root");
        assert_eq!(cluster.switch_config().seed, 11);
        assert_eq!(cluster.switch_config().jitter_ns, 0);
        assert!(!cluster.switch_config().buggify_enabled);
        assert!(cluster.switch_config().nemesis.is_none());
    }

    /// Finding #1354: taking and releasing many cluster checkpoints keeps the
    /// sparse table bounded and rejects released IDs forever.
    #[test]
    fn sparse_cluster_checkpoints_stay_bounded_and_reject_released_ids() {
        let mut cluster = dummy_local_cluster(None);
        let root = cluster.checkpoint().expect("root");
        let mut released = Vec::new();
        for _ in 0..500 {
            let cp = cluster.checkpoint().expect("fork");
            cluster.release_checkpoint(cp).expect("release fork");
            released.push(cp);
        }
        assert_eq!(cluster.live_checkpoint_count(), 1);
        for old in released {
            assert!(cluster.rewind(old).is_err());
            assert!(cluster.release_checkpoint(old).is_err());
        }
        cluster.rewind(root).expect("root remains rewindable");
    }

    /// Finding #1350: a failed rewind (e.g. missing checkpointed VM) must NOT
    /// mutate the node's virtual disk before returning the error.
    #[test]
    fn failed_rewind_does_not_mutate_disk_state() {
        let disk = Arc::new(Mutex::new(crate::disk::VirtualDisk::new(1)));
        {
            let mut g = disk.lock().unwrap();
            assert!(g.write_sectors(0, &[0xAA; 512], true));
            g.flush().unwrap();
        }
        let mut cluster = dummy_local_cluster(Some(Arc::clone(&disk)));
        let cp = cluster.checkpoint().expect("checkpoint with disk");

        // Write new post-checkpoint bytes to sector 0.
        {
            let mut g = disk.lock().unwrap();
            assert!(g.write_sectors(0, &[0xBB; 512], true));
            g.flush().unwrap();
        }

        // Simulate a checkpoint that references a missing VM (machine_cp = Some
        // for a vm_gen whose Machine is absent).
        let bogus_cp = CheckpointId::from_raw_for_test(0);
        cluster.checkpoints.get_mut(&cp).unwrap().nodes[0].machine_cp = Some(bogus_cp);
        cluster.checkpoints.get_mut(&cp).unwrap().nodes[0].vm_gen = 999;

        assert!(
            cluster.rewind(cp).is_err(),
            "rewind targeting missing VM must fail"
        );
        let mut buf = [0u8; 512];
        assert!(disk.lock().unwrap().read_sectors(0, &mut buf));
        assert_eq!(
            buf, [0xBB; 512],
            "failed rewind must not have rewound disk sector 0 back to 0xAA"
        );
    }

    /// Finding #1360: legacy HTTP `/probe/<name>` and `/buggify/<name>` calls
    /// handled by `ControlPlane` must appear in `Cluster::probes()` and
    /// `Cluster::buggify_sites()`, merged with region coverage. Also verifies
    /// `Cluster::live_coverage()` excludes carried coverage from dead boots
    /// (#1359).
    #[test]
    fn legacy_http_probes_and_buggify_appear_in_cluster_queries() {
        let ctrl_ip = [10, 0, 0, 254];
        let guest_ip = [10, 0, 0, 1];
        let guest_mac = crate::net::mac_for_node(0);
        let mut cluster = dummy_local_cluster(None);
        let net_cfg = NetSwitchConfig {
            node_count: 1,
            latency_ns: 1_000_000,
            jitter_ns: 0,
            seed: 12345,
            control_ip: Some(ctrl_ip),
            control_nodes: vec![crate::control::ControlNodeMeta {
                name: "n0".into(),
                ip: "10.0.0.1".into(),
                zone: None,
                rack: None,
                dc: None,
            }],
            buggify_enabled: true,
            ..NetSwitchConfig::default()
        };
        cluster.switch = NetSwitch::new(net_cfg);

        // Also seed carried coverage on node 0 (dead boot) to confirm
        // `probes()` / `buggify_sites()` merge region + legacy while
        // `live_coverage()` returns None for a node with no live VM.
        let mut carry = Coverage::default();
        let h_foo = crate::coverage::name_hash(b"foo");
        carry.sites.insert(
            h_foo,
            crate::coverage::Site {
                hash: h_foo,
                name: Some("foo".into()),
                kind: crate::coverage::KIND_PROBE,
                state: crate::coverage::STATE_UNDRAWN,
                calls: 0,
                hits: 2,
            },
        );
        let h_dead_b = crate::coverage::name_hash(b"dead-boot-site");
        carry.sites.insert(
            h_dead_b,
            crate::coverage::Site {
                hash: h_dead_b,
                name: Some("dead-boot-site".into()),
                kind: crate::coverage::KIND_BUGGIFY,
                state: crate::coverage::STATE_ACTIVE,
                calls: 1,
                hits: 0,
            },
        );
        cluster.nodes[0].coverage_carry = Some(Box::new(carry));

        let resp_probe = crate::control::tests::http_roundtrip(
            cluster.switch.control_mut(),
            ctrl_ip,
            guest_mac,
            guest_ip,
            42000,
            10_000,
            b"POST /probe/foo HTTP/1.1\r\nHost: rewind\r\nContent-Length: 0\r\n\r\n",
        );
        assert!(resp_probe.contains(r#""count":1"#), "{resp_probe}");

        let resp_probe_only_http = crate::control::tests::http_roundtrip(
            cluster.switch.control_mut(),
            ctrl_ip,
            guest_mac,
            guest_ip,
            42001,
            20_000,
            b"GET /probe/http-only HTTP/1.1\r\nHost: rewind\r\n\r\n",
        );
        assert!(
            resp_probe_only_http.contains(r#""count":1"#),
            "{resp_probe_only_http}"
        );

        let resp_buggify = crate::control::tests::http_roundtrip(
            cluster.switch.control_mut(),
            ctrl_ip,
            guest_mac,
            guest_ip,
            42002,
            30_000,
            b"GET /buggify/bar?p=1.0 HTTP/1.1\r\nHost: rewind\r\n\r\n",
        );
        let bar_activated = resp_buggify.contains(r#""activated":true"#);

        let probes = cluster.probes().expect("probes");
        assert_eq!(probes.get("foo"), Some(&3));
        assert_eq!(probes.get("http-only"), Some(&1));

        let buggify = cluster.buggify_sites().expect("buggify_sites");
        assert_eq!(buggify.get("bar"), Some(&bar_activated));
        assert_eq!(buggify.get("dead-boot-site"), Some(&true));

        let live = cluster.live_coverage().expect("live_coverage");
        assert_eq!(
            live,
            vec![None],
            "live_coverage must exclude carried dead-boot coverage"
        );
    }

    fn dummy_two_node_cluster(node0: LiveNode, node1: LiveNode) -> Cluster {
        let net_cfg = NetSwitchConfig {
            node_count: 2,
            latency_ns: 2_000_000,
            jitter_ns: 0,
            seed: 11,
            ..NetSwitchConfig::default()
        };
        let cluster_cfg = ClusterConfig {
            nodes: vec![node0.cfg.clone(), node1.cfg.clone()],
            network: net_cfg.clone(),
            stop_when: StopWhen::All,
            max_virtual_ns: None,
            stop_at_step: None,
            slice_ns: 1_000_000,
            parallel: true,
        };
        Cluster {
            config: cluster_cfg,
            dirty_log: DirtyLog::On,
            nodes: vec![node0, node1],
            switch: NetSwitch::new(net_cfg),
            cluster_ns: 500,
            cluster_step: 7,
            min_skew_ns: 0,
            checkpoints: BTreeMap::new(),
            next_checkpoint_id: 0,
            poisoned: None,
        }
    }

    fn dummy_live_node(idx: usize, name: &str, backend: NodeBackend) -> LiveNode {
        #[cfg(not(target_os = "macos"))]
        let _ = idx;
        LiveNode {
            #[cfg(target_os = "macos")]
            node_idx: idx,
            cfg: dummy_node_cfg(name),
            backend,
            vm_gen: 1,
            next_vm_gen: 2,
            parked_machines: BTreeMap::new(),
            #[cfg(target_os = "macos")]
            parked_workers: BTreeMap::new(),
            disk: None,
            disk_checkpoints: BTreeMap::new(),
            meta: None,
            cluster_ns: 500,
            boot_cluster_ns: 0,
            local_base_ns: 0,
            clock_drift_ppm: 0,
            boot_count: 1,
            step_base: 0,
            exited: false,
            paused: false,
            reset_switches_next: false,
            reset_io_next: false,
            last_stop: None,
            pending_rx: VecDeque::new(),
            pending_vsock_responses: VecDeque::new(),
            coverage_carry: None,
            carry_gen: 0,
            syscall_clear_gen: 0,
            active_schedule: rewind_trace::schedule::Schedule::default(),
        }
    }

    /// Finding #1417: a catastrophic Phase-2 rewind error after a sibling has
    /// already committed poisons the cluster fail-closed so subsequent calls
    /// refuse to execute desynchronized sibling VMs.
    #[test]
    fn mid_commit_rewind_failure_poisons_cluster_fail_closed() {
        let w1 = {
            #[cfg(target_os = "macos")]
            {
                NodeWorker::mock_for_test("n1", |req| match req {
                    proc_worker::WireReq::Checkpoint => Some(WorkerResp::Checkpointed(Ok((
                        Some(CheckpointId::from_raw_for_test(1)),
                        None,
                    )))),
                    proc_worker::WireReq::CanRewind { .. } => Some(WorkerResp::ResultUnit(Ok(()))),
                    proc_worker::WireReq::Rewind { .. } => {
                        Some(WorkerResp::Rewound(Err(anyhow!("injected Phase-2 rewind failure"))))
                    }
                    _ => Some(WorkerResp::Unit),
                })
            }
            #[cfg(not(target_os = "macos"))]
            {
                NodeWorker::mock_for_test("n1", |req| match req {
                    WorkerReq::Checkpoint => Some(WorkerResp::Checkpointed(Ok((
                        Some(CheckpointId::from_raw_for_test(1)),
                        None,
                    )))),
                    WorkerReq::CanRewind { .. } => Some(WorkerResp::ResultUnit(Ok(()))),
                    WorkerReq::Rewind { .. } => {
                        Some(WorkerResp::Rewound(Err(anyhow!("injected Phase-2 rewind failure"))))
                    }
                    _ => Some(WorkerResp::Unit),
                })
            }
        };
        let n0 = dummy_live_node(0, "n0", NodeBackend::Local(None));
        let n1 = dummy_live_node(1, "n1", NodeBackend::Worker(w1));
        let mut cluster = dummy_two_node_cluster(n0, n1);
        let cp = cluster.checkpoint().expect("checkpoint succeeds");
        assert!(!cluster.is_poisoned());

        // Node 0 (Local) commits in Phase 2 while worker node 1 fails Rewind.
        assert!(cluster.rewind(cp).is_err());
        assert!(
            cluster.is_poisoned(),
            "mid-commit sibling rewind failure must poison cluster fail-closed"
        );

        struct NoopObs;
        impl ClusterObserver for NoopObs {}
        let mut pages = MemPages::default();
        assert!(cluster.run(&mut NoopObs, None, None).is_err());
        assert!(cluster.checkpoint().is_err());
        assert!(cluster.rewind(cp).is_err());
        assert!(cluster.keyframe(&mut pages, None, &[]).is_err());
        assert!(
            cluster
                .apply_fault_now(&FaultKind::Heal, &mut NoopObs)
                .is_err()
        );
        assert!(cluster.branch_in_place(&BranchConfig::default()).is_err());
    }

    /// Finding #1418: a failed commit during `release_checkpoint` keeps the
    /// handle in `self.checkpoints` with `releasing = true` (rejecting rewinds),
    /// clears already-released siblings, and lets a retry complete cleanly.
    #[test]
    fn failed_release_commit_keeps_handle_releasing_and_retryable() {
        let fail_once = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let w1_releases = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fail_flag = Arc::clone(&fail_once);
        let rel_count = Arc::clone(&w1_releases);
        let w1 = {
            #[cfg(target_os = "macos")]
            {
                NodeWorker::mock_for_test("n1", move |req| match req {
                    proc_worker::WireReq::Checkpoint => Some(WorkerResp::Checkpointed(Ok((
                        Some(CheckpointId::from_raw_for_test(7)),
                        Some(42),
                    )))),
                    proc_worker::WireReq::CanReleaseCheckpoint { .. } => {
                        Some(WorkerResp::Released(Ok(true)))
                    }
                    proc_worker::WireReq::ReleaseCheckpoint { .. } => {
                        rel_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if fail_flag.swap(false, std::sync::atomic::Ordering::SeqCst) {
                            Some(WorkerResp::Released(Err(anyhow!(
                                "injected release commit failure"
                            ))))
                        } else {
                            Some(WorkerResp::Released(Ok(false)))
                        }
                    }
                    _ => Some(WorkerResp::Unit),
                })
            }
            #[cfg(not(target_os = "macos"))]
            {
                NodeWorker::mock_for_test("n1", move |req| match req {
                    WorkerReq::Checkpoint => Some(WorkerResp::Checkpointed(Ok((
                        Some(CheckpointId::from_raw_for_test(7)),
                        Some(42),
                    )))),
                    WorkerReq::CanReleaseCheckpoint { .. } => Some(WorkerResp::Released(Ok(true))),
                    WorkerReq::ReleaseCheckpoint { .. } => {
                        rel_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if fail_flag.swap(false, std::sync::atomic::Ordering::SeqCst) {
                            Some(WorkerResp::Released(Err(anyhow!(
                                "injected release commit failure"
                            ))))
                        } else {
                            Some(WorkerResp::Released(Ok(false)))
                        }
                    }
                    _ => Some(WorkerResp::Unit),
                })
            }
        };

        let disk0 = Arc::new(Mutex::new(crate::disk::VirtualDisk::new(1)));
        let mut n0 = dummy_live_node(0, "n0", NodeBackend::Local(None));
        n0.disk = Some(disk0);
        let n1 = dummy_live_node(1, "n1", NodeBackend::Worker(w1));
        let mut cluster = dummy_two_node_cluster(n0, n1);

        let cp = cluster.checkpoint().expect("checkpoint succeeds");
        assert_eq!(cluster.live_checkpoint_count(), 1);

        // First release fails on node 1 after clearing node 0.
        assert!(cluster.release_checkpoint(cp).is_err());
        assert_eq!(
            cluster.live_checkpoint_count(),
            1,
            "handle must stay registered until all nodes release"
        );
        let entry = cluster.checkpoints.get(&cp).expect("handle retained");
        assert!(entry.releasing, "handle must be marked releasing");
        assert!(
            entry.nodes[0].local_disk_cp.is_none(),
            "already-released node 0 target must be cleared"
        );
        assert!(
            entry.nodes[1].machine_cp.is_some(),
            "failed node 1 target must remain pending for retry"
        );
        // Rewind to a releasing checkpoint must be rejected.
        assert!(
            cluster.rewind(cp).is_err(),
            "rewind must refuse a checkpoint marked releasing"
        );

        // Retry release succeeds on node 1 and removes the handle.
        cluster
            .release_checkpoint(cp)
            .expect("retry release succeeds");
        assert_eq!(cluster.live_checkpoint_count(), 0);
        assert_eq!(w1_releases.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(cluster.release_checkpoint(cp).is_err());
    }

    /// Finding #1418 (macOS): a disconnected/dead parked worker must be dropped
    /// from `node.parked_workers` on release rather than leaked.
    #[cfg(target_os = "macos")]
    #[test]
    fn dead_parked_worker_is_dropped_on_release() {
        let active_w = NodeWorker::mock_for_test("n0", |req| match req {
            proc_worker::WireReq::Checkpoint => Some(WorkerResp::Checkpointed(Ok((
                Some(CheckpointId::from_raw_for_test(3)),
                None,
            )))),
            _ => Some(WorkerResp::Unit),
        });
        let dead_parked = NodeWorker::mock_dead_for_test("n0-parked");
        let mut n0 = dummy_live_node(0, "n0", NodeBackend::Worker(active_w));
        n0.vm_gen = 2; // active worker is on vm_gen 2
        n0.parked_workers.insert(1, dead_parked);

        let mut cluster = dummy_local_cluster(None);
        cluster.nodes[0] = n0;
        let cp = cluster.checkpoint().expect("checkpoint");
        // Retarget checkpoint to parked vm_gen 1 whose worker is dead.
        cluster.checkpoints.get_mut(&cp).unwrap().nodes[0].vm_gen = 1;

        cluster
            .release_checkpoint(cp)
            .expect("releasing dead parked worker cleans up cleanly");
        assert!(
            cluster.nodes[0].parked_workers.is_empty(),
            "dead parked worker must be dropped from parked_workers"
        );
        assert_eq!(cluster.live_checkpoint_count(), 0);
    }

    /// Finding #1419: if node 1 fails during `Cluster::checkpoint()`, node 0's
    /// newly allocated machine and disk checkpoints must be rolled back instead
    /// of stranded.
    #[test]
    fn failed_checkpoint_creation_rolls_back_sibling_checkpoints() {
        let rolled_back = Arc::new(Mutex::new(Vec::<(Option<CheckpointId>, u64, Option<u64>)>::new()));
        let rb_log = Arc::clone(&rolled_back);
        let cp_id = CheckpointId::from_raw_for_test(55);
        let w0 = {
            #[cfg(target_os = "macos")]
            {
                NodeWorker::mock_for_test("n0", move |req| match req {
                    proc_worker::WireReq::Checkpoint => {
                        Some(WorkerResp::Checkpointed(Ok((Some(cp_id), Some(99)))))
                    }
                    proc_worker::WireReq::RollbackCheckpoint {
                        id,
                        vm_gen,
                        disk_cp,
                    } => {
                        rb_log.lock().unwrap().push((id, vm_gen, disk_cp));
                        Some(WorkerResp::Unit)
                    }
                    _ => Some(WorkerResp::Unit),
                })
            }
            #[cfg(not(target_os = "macos"))]
            {
                NodeWorker::mock_for_test("n0", move |req| match req {
                    WorkerReq::Checkpoint => {
                        Some(WorkerResp::Checkpointed(Ok((Some(cp_id), Some(99)))))
                    }
                    WorkerReq::RollbackCheckpoint {
                        id,
                        vm_gen,
                        disk_cp,
                    } => {
                        rb_log.lock().unwrap().push((id, vm_gen, disk_cp));
                        Some(WorkerResp::Unit)
                    }
                    _ => Some(WorkerResp::Unit),
                })
            }
        };
        let w1 = {
            #[cfg(target_os = "macos")]
            {
                NodeWorker::mock_for_test("n1", |req| match req {
                    proc_worker::WireReq::Checkpoint => Some(WorkerResp::Checkpointed(Err(
                        anyhow!("injected sibling checkpoint failure"),
                    ))),
                    _ => Some(WorkerResp::Unit),
                })
            }
            #[cfg(not(target_os = "macos"))]
            {
                NodeWorker::mock_for_test("n1", |req| match req {
                    WorkerReq::Checkpoint => Some(WorkerResp::Checkpointed(Err(anyhow!(
                        "injected sibling checkpoint failure"
                    )))),
                    _ => Some(WorkerResp::Unit),
                })
            }
        };

        let n0 = dummy_live_node(0, "n0", NodeBackend::Worker(w0));
        let n1 = dummy_live_node(1, "n1", NodeBackend::Worker(w1));
        let mut cluster = dummy_two_node_cluster(n0, n1);

        assert!(
            cluster.checkpoint().is_err(),
            "checkpoint must fail when sibling fails"
        );
        assert_eq!(cluster.live_checkpoint_count(), 0);
        assert_eq!(
            *rolled_back.lock().unwrap(),
            vec![(Some(cp_id), 1, Some(99))],
            "node 0's machine and disk checkpoints must be rolled back"
        );
    }

    /// Finding #1420: `node_machine_mut` must return `None` and preserve
    /// checkpoints on a checkpointed worker-backed node.
    #[test]
    fn node_machine_mut_refuses_checkpointed_worker_node() {
        let w0 = {
            #[cfg(target_os = "macos")]
            {
                NodeWorker::mock_for_test("n0", |req| match req {
                    proc_worker::WireReq::Checkpoint => Some(WorkerResp::Checkpointed(Ok((
                        Some(CheckpointId::from_raw_for_test(1)),
                        None,
                    )))),
                    proc_worker::WireReq::HasCheckpoints => Some(WorkerResp::ResultBool(Ok(true))),
                    _ => Some(WorkerResp::Unit),
                })
            }
            #[cfg(not(target_os = "macos"))]
            {
                NodeWorker::mock_for_test("n0", |req| match req {
                    WorkerReq::Checkpoint => Some(WorkerResp::Checkpointed(Ok((
                        Some(CheckpointId::from_raw_for_test(1)),
                        None,
                    )))),
                    _ => Some(WorkerResp::Unit),
                })
            }
        };
        let mut cluster = dummy_local_cluster(None);
        cluster.nodes[0] = dummy_live_node(0, "n0", NodeBackend::Worker(w0));
        let _cp = cluster.checkpoint().expect("checkpoint");
        assert_eq!(cluster.live_checkpoint_count(), 1);
        assert!(
            cluster.node_machine_mut(0).is_none(),
            "node_machine_mut must refuse worker node with live checkpoints"
        );
        assert_eq!(cluster.live_checkpoint_count(), 1);
    }

    /// Finding #1421: `Cluster::keyframe` captures the active branch's
    /// `NetSwitchConfig` and both `Cluster::restore` and `Cluster::restore_in_place`
    /// reinstate it (including nemesis, seed, jitter, and fault_window).
    #[test]
    fn keyframe_preserves_branch_switch_config_across_restore_and_in_place() {
        let mut cluster = dummy_local_cluster(None);
        let mut pages = MemPages::default();
        let base_kf = cluster.keyframe(&mut pages, None, &[]).expect("base kf");
        assert!(base_kf.switch_config.is_some());

        let nem = NemesisConfig {
            tick_ns: 15_000_000,
            partition_prob_ppm: 250_000,
            heal_prob_ppm: 500_000,
            crash_prob_ppm: 100_000,
            restart_prob_ppm: 400_000,
            max_crashed: 1,
            eligible_nodes: vec![0],
            clog_prob_ppm: 50_000,
            pause_prob_ppm: 25_000,
            ..NemesisConfig::default()
        };
        let branch = BranchConfig {
            seed: 0xcafe_babe,
            schedule: 33,
            fault_window: 5_000..500_000_000,
            jitter_ns: Some(333_000),
            nemesis: Some(nem.clone()),
            buggify_enabled: true,
            ..BranchConfig::default()
        };
        cluster.branch_in_place(&branch).expect("branch in place");
        let expected_cfg = cluster.switch_config().clone();
        assert_eq!(expected_cfg.jitter_ns, 333_000);
        assert_eq!(expected_cfg.nemesis, Some(nem));
        assert!(expected_cfg.buggify_enabled);

        let branched_kf = cluster
            .keyframe(&mut pages, Some(base_kf.cluster_step), &[None])
            .expect("branched kf");
        assert_eq!(branched_kf.switch_config.as_ref(), Some(&expected_cfg));

        // Restore in place back to base keyframe -> reverts switch config.
        cluster
            .restore_in_place(std::slice::from_ref(&base_kf), &pages, &[Vec::new()])
            .expect("restore in place to base");
        assert_eq!(cluster.switch_config().jitter_ns, 0);
        assert!(cluster.switch_config().nemesis.is_none());
        assert!(!cluster.switch_config().buggify_enabled);

        // Restore in place forward to branched keyframe -> reinstates branch config.
        cluster
            .restore_in_place(&[base_kf.clone(), branched_kf.clone()], &pages, &[Vec::new()])
            .expect("restore in place to branched");
        assert_eq!(cluster.switch_config(), &expected_cfg);

        // Fresh Cluster::restore from the base ClusterConfig (which has no
        // nemesis or jitter) also reinstates the branched switch config!
        let mut base_cluster_cfg = cluster.config.clone();
        base_cluster_cfg.network = base_kf.switch_config.clone().unwrap();
        let reopened = Cluster::restore(
            base_cluster_cfg,
            &[base_kf, branched_kf],
            &pages,
            &[Vec::new()],
            DirtyLog::On,
        )
        .expect("fresh restore");
        assert_eq!(reopened.switch_config(), &expected_cfg);
    }

    #[test]
    fn can_release_checkpoint_queries_worker_backends() {
        let next_cp = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let next_cp_c = next_cp.clone();
        #[cfg(target_os = "macos")]
        let worker = NodeWorker::mock_for_test("bucket", move |req| match req {
            proc_worker::WireReq::Checkpoint => {
                let id = next_cp_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some(WorkerResp::Checkpointed(Ok((
                    Some(CheckpointId::from_raw_for_test(id)),
                    None,
                ))))
            }
            proc_worker::WireReq::CanReleaseCheckpoint { id, .. } => {
                // Only CheckpointId(2) is a releasable leaf; CheckpointId(1) is an ancestor.
                if id == CheckpointId::from_raw_for_test(2) {
                    Some(WorkerResp::Released(Ok(true)))
                } else {
                    Some(WorkerResp::Released(Err(anyhow!(
                        "checkpoint {id:?} is released already, the anchor, or under one kept"
                    ))))
                }
            }
            proc_worker::WireReq::ReleaseCheckpoint { id, .. } => {
                assert_eq!(id, Some(CheckpointId::from_raw_for_test(2)));
                Some(WorkerResp::Released(Ok(false)))
            }
            _ => Some(WorkerResp::Unit),
        });
        #[cfg(not(target_os = "macos"))]
        let worker = NodeWorker::mock_for_test("bucket", move |req| match req {
            WorkerReq::Checkpoint => {
                let id = next_cp_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some(WorkerResp::Checkpointed(Ok((
                    Some(CheckpointId::from_raw_for_test(id)),
                    None,
                ))))
            }
            WorkerReq::CanReleaseCheckpoint { id, .. } => {
                if id == CheckpointId::from_raw_for_test(2) {
                    Some(WorkerResp::Released(Ok(true)))
                } else {
                    Some(WorkerResp::Released(Err(anyhow!(
                        "checkpoint {id:?} is released already, the anchor, or under one kept"
                    ))))
                }
            }
            WorkerReq::ReleaseCheckpoint { id, .. } => {
                assert_eq!(id, Some(CheckpointId::from_raw_for_test(2)));
                Some(WorkerResp::Released(Ok(false)))
            }
            _ => Some(WorkerResp::Unit),
        });

        let mut cluster = dummy_local_cluster(None);
        cluster.nodes[0].backend = NodeBackend::Worker(worker);

        let cp1 = cluster.checkpoint().expect("take cp1");
        let cp2 = cluster.checkpoint().expect("take cp2");

        // Regression check: worker backends must NOT unconditionally return true
        // for ancestor/anchor checkpoints.
        assert!(
            !cluster.can_release_checkpoint(cp1),
            "can_release_checkpoint must return false when worker rejects ancestor cp1"
        );
        assert!(
            cluster.can_release_checkpoint(cp2),
            "can_release_checkpoint must return true when worker accepts leaf cp2"
        );
        cluster.release_checkpoint(cp2).expect("release leaf cp2");
        assert!(!cluster.can_release_checkpoint(cp2));
    }

    #[test]
    fn slice_interrupt_state_scopes_kicks_to_target_slice() {
        let mut st = SliceInterruptState::default();

        // Slice 1 runs and completes normally.
        assert!(st.enter_slice(1));
        st.leave_slice(1);

        // A late kick for already-completed slice 1 must NOT cancel slice 2.
        st.request_interrupt(1);
        assert!(
            st.enter_slice(2),
            "late interrupt for slice 1 must not pause slice 2"
        );
        st.leave_slice(2);

        // An early kick for slice 3 cancels slice 3 before entry, without
        // leaking into slice 4.
        st.request_interrupt(3);
        assert!(
            !st.enter_slice(3),
            "early interrupt for slice 3 must cancel slice 3"
        );
        assert!(
            st.enter_slice(4),
            "cancelled slice 3 must not leak into slice 4"
        );
        st.leave_slice(4);
    }

    #[test]
    fn branch_in_place_rejects_nested_apply_branch_and_bumps_step() {
        let mut cluster = dummy_local_cluster(None);
        let initial_step = cluster.cluster_step();

        // Nested ApplyBranch in immediate faults or delayed faults fails closed
        // without mutating cluster_step or poisoning the cluster.
        let nested_immediate = BranchConfig {
            seed: 5,
            schedule: 7,
            faults: vec![FaultKind::ApplyBranch {
                branch: Box::new(BranchConfig::default()),
            }],
            ..Default::default()
        };
        assert!(cluster.branch_in_place(&nested_immediate).is_err());
        assert_eq!(cluster.cluster_step(), initial_step);

        let nested_delayed = BranchConfig {
            seed: 5,
            schedule: 7,
            delayed_faults: vec![(
                100,
                FaultKind::ApplyBranch {
                    branch: Box::new(BranchConfig::default()),
                },
            )],
            ..Default::default()
        };
        assert!(cluster.branch_in_place(&nested_delayed).is_err());
        assert_eq!(cluster.cluster_step(), initial_step);

        // Valid branch_in_place without immediate faults still bumps cluster_step
        // by 1 and updates active_schedule/base_seed so pinned ApplyBranch
        // replay and keyframe next_pinned_fault_idx boundaries stay exact.
        let valid = BranchConfig {
            seed: 42,
            schedule: 9,
            delayed_faults: vec![(50_000, FaultKind::Heal)],
            ..Default::default()
        };
        cluster
            .branch_in_place(&valid)
            .expect("valid branch_in_place succeeds after rejected nested call");
        assert_eq!(cluster.cluster_step(), initial_step + 1);
        assert_eq!(cluster.nodes[0].active_schedule.seed, mix64(9 ^ 0x517c_c1b7_2722_0a95).max(1));
        assert_eq!(cluster.nodes[0].cfg.base_seed, mix64(42 ^ 1));
        assert_eq!(
            cluster.switch.dynamic_faults(),
            &[(cluster.cluster_ns() + 50_000, FaultKind::Heal)]
        );
    }

    #[test]
    fn rewind_with_branch_rejects_nested_apply_branch_without_poisoning_and_updates_schedule() {
        let mut cluster = dummy_local_cluster(None);
        let cp = cluster.checkpoint().expect("capture checkpoint");
        let cp_step = cluster.cluster_step();

        let nested = BranchConfig {
            seed: 5,
            schedule: 7,
            faults: vec![FaultKind::ApplyBranch {
                branch: Box::new(BranchConfig::default()),
            }],
            ..Default::default()
        };
        assert!(
            cluster.rewind_with_branch(cp, &nested).is_err(),
            "nested ApplyBranch must fail before mutating or poisoning rewind"
        );
        assert!(
            cluster.poisoned.is_none(),
            "rejected nested ApplyBranch must not poison the cluster"
        );
        assert_eq!(cluster.cluster_step(), cp_step);

        struct NetCollector(Vec<NetEvent>);
        impl ClusterObserver for NetCollector {
            fn net_event(&mut self, event: &NetEvent) {
                self.0.push(event.clone());
            }
        }
        let valid = BranchConfig {
            seed: 99,
            schedule: 13,
            faults: vec![FaultKind::ClogNode {
                node: 0,
                until_ns: 1_000,
                mode: crate::net::ClogMode::default(),
            }],
            ..Default::default()
        };
        let mut obs = NetCollector(Vec::new());
        cluster
            .rewind_with_branch_observed(cp, &valid, &mut obs)
            .expect("valid rewind_with_branch_observed succeeds after rejected nested call");
        assert_eq!(cluster.cluster_step(), cp_step + 1);
        assert_eq!(
            cluster.nodes[0].active_schedule.seed,
            mix64(13 ^ 0x517c_c1b7_2722_0a95).max(1)
        );
        assert_eq!(cluster.nodes[0].cfg.base_seed, mix64(99 ^ 1));
        assert!(
            obs.0.iter().any(|e| matches!(e, NetEvent::Clog { .. })),
            "rewind_with_branch_observed must deliver immediate branch net events: {:?}",
            obs.0
        );
    }

    #[test]
    fn timed_apply_branch_runs_before_subsequent_same_timestamp_faults() {
        use crate::net::ScheduledFault;

        let mut cluster = dummy_local_cluster(None);
        let mut cluster_n1 = dummy_local_cluster(None);
        let mut n1 = cluster_n1.nodes.pop().expect("dummy node");
        #[cfg(target_os = "macos")]
        {
            n1.node_idx = 1;
        }
        n1.cfg = dummy_node_cfg("n1");
        cluster.config.nodes.push(n1.cfg.clone());
        cluster.nodes.push(n1);

        let mut net_cfg = NetSwitchConfig {
            node_count: 2,
            latency_ns: 2_000_000,
            jitter_ns: 0,
            seed: 11,
            faults: vec![
                ScheduledFault {
                    at_ns: 500,
                    at_step: None,
                    kind: FaultKind::ApplyBranch {
                        branch: Box::new(BranchConfig {
                            seed: 21,
                            schedule: 3,
                            faults: vec![FaultKind::Partition {
                                groups: vec![vec![0], vec![1]],
                            }],
                            ..Default::default()
                        }),
                    },
                },
                ScheduledFault {
                    at_ns: 500,
                    at_step: None,
                    kind: FaultKind::Heal,
                },
            ],
            ..NetSwitchConfig::default()
        };
        cluster.config.network = net_cfg.clone();
        cluster.switch = NetSwitch::new(net_cfg.clone());

        struct NetCollector(Vec<NetEvent>);
        impl ClusterObserver for NetCollector {
            fn net_event(&mut self, event: &NetEvent) {
                self.0.push(event.clone());
            }
        }
        let mut obs = NetCollector(Vec::new());
        let mut net_events = Vec::new();
        let fired = cluster
            .fire_due_timed_faults_and_apply(500, &mut net_events, &mut obs)
            .expect("timed ApplyBranch followed by same-timestamp Heal succeeds");
        assert!(fired);
        assert!(
            cluster.switch.snapshot().blocked.is_empty(),
            "ApplyBranch at t=500 must run BEFORE Heal at t=500 so cluster ends healed"
        );
        let part_pos = obs
            .0
            .iter()
            .position(|e| matches!(e, NetEvent::Partition { .. }))
            .expect("Partition event observed");
        let heal_pos = obs
            .0
            .iter()
            .position(|e| matches!(e, NetEvent::Heal { .. }))
            .expect("Heal event observed");
        assert!(
            part_pos < heal_pos,
            "Partition from ApplyBranch must precede Heal in net event stream: {:?}",
            obs.0
        );

        // A failing timed ApplyBranch (nested ApplyBranch) must fail closed
        // without consuming `next_timed_fault_idx`.
        net_cfg.faults = vec![ScheduledFault {
            at_ns: 500,
            at_step: None,
            kind: FaultKind::ApplyBranch {
                branch: Box::new(BranchConfig {
                    faults: vec![FaultKind::ApplyBranch {
                        branch: Box::new(BranchConfig::default()),
                    }],
                    ..Default::default()
                }),
            },
        }];
        cluster.switch = NetSwitch::new(net_cfg);
        let mut obs2 = NetCollector(Vec::new());
        let mut net_events2 = Vec::new();
        assert!(
            cluster
                .fire_due_timed_faults_and_apply(500, &mut net_events2, &mut obs2)
                .is_err()
        );
        assert_eq!(
            cluster.switch.snapshot().next_timed_fault_idx,
            0,
            "failing timed ApplyBranch must leave next_timed_fault_idx unconsumed"
        );
    }

    #[test]
    fn restore_in_place_preserves_base_network_jitter_and_resets_legacy_base_seed() {
        struct EmptyPages;
        impl Pages for EmptyPages {
            fn put_all(&mut self, pages: &[&[u8]]) -> Result<Vec<[u8; 32]>> {
                Ok(vec![[0u8; 32]; pages.len()])
            }
            fn get(&self, _hash: &[u8; 32], out: &mut [u8]) -> Result<()> {
                out.fill(0);
                Ok(())
            }
        }

        let mut cluster = dummy_local_cluster(None);
        let orig_base_seed = cluster.config.nodes[0].base_seed;
        assert_eq!(cluster.config.network.latency_ns, 2_000_000);
        assert_eq!(cluster.config.network.jitter_ns, 0);

        // Apply a branch with explicit jitter (100_000) and new RNG seed (777),
        // then capture a keyframe whose switch_config records jitter_ns = 100_000.
        cluster
            .branch_in_place(&BranchConfig {
                seed: 777,
                schedule: 4,
                jitter_ns: Some(100_000),
                ..Default::default()
            })
            .expect("apply explicit-jitter branch");
        assert_eq!(cluster.switch.config().jitter_ns, 100_000);
        assert_ne!(cluster.nodes[0].cfg.base_seed, orig_base_seed);

        let mut pages = EmptyPages;
        let mut legacy_kf = cluster
            .keyframe(&mut pages, None, &[None])
            .expect("capture keyframe");
        // Strip v11 node_base_seeds to simulate restoring a pre-v11 legacy snapshot.
        legacy_kf.node_base_seeds.clear();

        cluster
            .restore_in_place(&[legacy_kf], &pages, &[Vec::new()])
            .expect("restore_in_place from legacy keyframe");

        // Regression #2734: legacy snapshot restore must reset node.cfg.base_seed
        // back to the immutable boot-time config seed, not keep the discarded branch's seed.
        assert_eq!(
            cluster.nodes[0].cfg.base_seed, orig_base_seed,
            "legacy restore_in_place must reset discarded branch base_seed to boot-time seed"
        );

        // Regression #2733: restore_in_place must NOT overwrite self.config.network.jitter_ns
        // with the snapshot's branched switch_config (100_000), so a subsequent branch with
        // jitter_ns = None still derives default latency_ns / 4 (500_000).
        assert_eq!(cluster.config.network.jitter_ns, 0);
        cluster
            .branch_in_place(&BranchConfig {
                seed: 888,
                schedule: 5,
                jitter_ns: None,
                ..Default::default()
            })
            .expect("apply default-jitter branch after restore");
        assert_eq!(
            cluster.switch.config().jitter_ns,
            cluster.config.network.latency_ns / 4,
            "subsequent branch with jitter_ns=None must derive default jitter from base config.network"
        );
    }
}
