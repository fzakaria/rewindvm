//! Interactive, reactive multi-node cluster controller (`ClusterSession`).
//!
//! Drives a live deterministic multi-VM [`Cluster`] imperatively: advancing
//! virtual time, waiting for guest output/console/marks, mutating partitions
//! and links, crashing/restarting nodes, inspecting live guest files without
//! perturbing determinism, and branching timelines via named snapshots.
//!
//! Every imperative action is recorded with its exact `(cluster_ns,
//! cluster_step)` so calling [`ClusterSession::finish`] persists a standard
//! [`ClusterRun`] that replays bit-for-bit via `rewind cluster replay` without
//! needing the driving script or SDK.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rewind_init::Listing;
use rewind_store::Store;
use rewind_trace::cluster::{
    CLUSTER_MANIFEST, CLUSTER_NETWORK_LOG, CLUSTER_NODES_DIR, ClusterNodeResult, ClusterRunOutcome,
    ClusterSpecFile, ClusterVerdict,
};
use rewind_trace::manifest::{MANIFEST, MANIFEST_VERSION, Manifest, RunOutcome, Source};
use rewind_trace::stop::Stop as TraceStop;
use rewind_trace::verdict::Verdict;
use rewind_trace::{Event, EventKind, Trace, TraceWriter};
use rewind_vmm::DirtyLog;
use rewind_vmm::cluster::{
    BranchConfig, Cluster, ClusterCheckpointId, ClusterKeyframe, ClusterObserver, ClusterStop,
    NodeEncoders, QuiescentState,
};
use rewind_vmm::control::ControlSignal;
use rewind_vmm::disk::DiskFaultConfig;
use rewind_vmm::net::{
    ClogMode, FaultKind, HidEvent, NetEvent, NetLogWriter, NetStats, NetSwitchConfig,
    ScheduledFault,
};

use crate::cluster::{
    CLUSTER_KEYFRAME_INTERVAL_NS, ClusterRun, ClusterRunOptions, PreparedCluster,
    compute_cluster_id, compute_node_parents, config_from_manifest, format_reason,
    judge_cluster_node, pack_bgr0_frame, parse_role, parse_stop_when, prepare_cluster,
    save_cluster_keyframe, write_bgr0_image,
};
use crate::home::{Guest, Home};
use crate::inspect::{Inspection, cat_on_machine, list_on_machine};
use crate::keyframes::{ReadPages, StorePages};
use crate::run::{Keyframes, SpecExt};

/// Which guest stream `logs` inspects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LogStream {
    /// Job stdout/stderr captured from trace `Output` events.
    #[default]
    Output,
    /// Kernel & init serial console output.
    Console,
    /// Guest `Mark` events.
    Mark,
    /// Combines output, console, and marks.
    Any,
}

impl LogStream {
    pub fn parse(s: &str) -> Result<LogStream> {
        match s {
            "output" | "stdout" => Ok(LogStream::Output),
            "console" | "serial" => Ok(LogStream::Console),
            "mark" | "marks" => Ok(LogStream::Mark),
            "any" => Ok(LogStream::Any),
            other => bail!("unknown stream {other:?} (expected output, console, mark, or any)"),
        }
    }
}

/// Live per-node line buffers (snapshot/restore-friendly).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct NodeBuffers {
    output_lines: Vec<String>,
    output_partial: String,
    console_lines: Vec<String>,
    console_partial: String,
    mark_lines: Vec<String>,
}

impl NodeBuffers {
    fn push_output(&mut self, bytes: &[u8]) {
        push_bytes_as_lines(bytes, &mut self.output_partial, &mut self.output_lines);
    }

    fn push_console(&mut self, bytes: &[u8]) {
        push_bytes_as_lines(bytes, &mut self.console_partial, &mut self.console_lines);
    }

    fn push_mark(&mut self, text: &str) {
        self.mark_lines.push(text.to_string());
    }

    fn lines(&self, stream: LogStream) -> Vec<String> {
        match stream {
            LogStream::Output => {
                let mut v = self.output_lines.clone();
                if !self.output_partial.is_empty() {
                    v.push(self.output_partial.clone());
                }
                v
            }
            LogStream::Console => {
                let mut v = self.console_lines.clone();
                if !self.console_partial.is_empty() {
                    v.push(self.console_partial.clone());
                }
                v
            }
            LogStream::Mark => self.mark_lines.clone(),
            LogStream::Any => {
                let mut v = self.lines(LogStream::Output);
                v.extend(self.lines(LogStream::Console));
                v.extend(self.mark_lines.iter().cloned());
                v
            }
        }
    }
}

fn push_bytes_as_lines(bytes: &[u8], partial: &mut String, lines: &mut Vec<String>) {
    let text = String::from_utf8_lossy(bytes);
    for ch in text.chars() {
        if ch == '\n' {
            let line = partial.trim_end_matches('\r').to_string();
            partial.clear();
            lines.push(line);
        } else {
            partial.push(ch);
        }
    }
}

/// In-memory session recorder that captures all node trace records, network
/// events, exit statuses, and live line buffers so snapshots/restores can
/// rewind cleanly without corrupting files on disk.
#[derive(Clone, Debug)]
struct SessionRecorder {
    node_names: Vec<String>,
    node_records: Vec<Vec<(u64, Vec<u8>)>>,
    net_events: Vec<NetEvent>,
    statuses: Vec<Option<i32>>,
    init_marks: Vec<rewind_trace::InitMarks>,
    buffers: Vec<NodeBuffers>,
    signals: Vec<ControlSignal>,
    consumed_signals: BTreeSet<u64>,
    echo: bool,
}

impl SessionRecorder {
    fn new(node_names: Vec<String>, echo: bool) -> SessionRecorder {
        let n = node_names.len();
        SessionRecorder {
            node_names,
            node_records: vec![Vec::new(); n],
            net_events: Vec::new(),
            statuses: vec![None; n],
            init_marks: vec![rewind_trace::InitMarks::default(); n],
            buffers: vec![NodeBuffers::default(); n],
            signals: Vec::new(),
            consumed_signals: BTreeSet::new(),
            echo,
        }
    }

    fn rebuild_init_marks(
        node_records: &[Vec<(u64, Vec<u8>)>],
    ) -> Vec<rewind_trace::InitMarks> {
        node_records
            .iter()
            .map(|recs| {
                let mut marks = rewind_trace::InitMarks::default();
                for (step, raw) in recs {
                    if let Ok(event) = Event::decode(*step, raw) {
                        let _ = marks.mark(&event);
                    }
                }
                marks
            })
            .collect()
    }

    fn record_event(&mut self, node: usize, step: u64, record: &[u8]) {
        self.node_records[node].push((step, record.to_vec()));
        let Ok(event) = Event::decode(step, record) else {
            return;
        };
        match &event.kind {
            EventKind::Output { bytes, .. } => {
                self.buffers[node].push_output(bytes);
                if self.echo {
                    let text = String::from_utf8_lossy(bytes);
                    let name = &self.node_names[node];
                    for line in text.lines() {
                        eprintln!("[{name}] {line}");
                    }
                }
            }
            EventKind::Console { text } => {
                self.buffers[node].push_console(text.as_bytes());
            }
            EventKind::Mark { text } => {
                self.buffers[node].push_mark(text);
                if let Some(rewind_init::Mark::Exit { status }) =
                    self.init_marks[node].mark(&event)
                {
                    self.statuses[node] = Some(status);
                }
            }
            _ => {}
        }
    }

    fn record_serial(&mut self, node: usize, byte: u8) {
        self.buffers[node].push_console(&[byte]);
    }

    fn record_net(&mut self, event: &NetEvent) {
        if let NetEvent::NodeRestart { node, .. } = event
            && let Some(marks) = self.init_marks.get_mut(*node)
        {
            *marks = rewind_trace::InitMarks::default();
        }
        self.net_events.push(event.clone());
    }

    fn record_signal(&mut self, signal: &ControlSignal) {
        self.signals.push(signal.clone());
    }

    fn try_match_signal(
        &mut self,
        names: Option<&[String]>,
        nodes: Option<&[usize]>,
        barrier: Option<bool>,
        from_start: bool,
    ) -> Option<ControlSignal> {
        let found = self.signals.iter().find(|sig| {
            if !from_start && self.consumed_signals.contains(&sig.seq) {
                return false;
            }
            if let Some(allowed_names) = names
                && !allowed_names.iter().any(|n| n == &sig.name)
            {
                return false;
            }
            if let Some(allowed_nodes) = nodes
                && !allowed_nodes.contains(&sig.node)
            {
                return false;
            }
            if let Some(b) = barrier
                && sig.barrier != b
            {
                return false;
            }
            true
        })?;
        let out = found.clone();
        if !from_start {
            self.consumed_signals.insert(out.seq);
        }
        Some(out)
    }
}

impl ClusterObserver for SessionRecorder {
    fn node_record(&mut self, node: usize, step: u64, record: &[u8]) {
        self.record_event(node, step, record);
    }

    fn node_serial(&mut self, node: usize, _step: u64, byte: u8) {
        self.record_serial(node, byte);
    }

    fn net_event(&mut self, event: &NetEvent) {
        self.record_net(event);
    }

    fn control_signal(&mut self, signal: &ControlSignal) {
        self.record_signal(signal);
    }
}

/// Default virtual-time window of zero userspace/IPv4 progress while nodes are
/// parked on barriers before declaring a quiescent deadlock (2 s virtual time).
const DEFAULT_QUIESCENT_DEADLOCK_NS: u64 = 2_000_000_000;

fn is_meaningful_net_progress(event: &NetEvent) -> bool {
    match event {
        // Linux sends periodic IPv6 MLD / Router Solicitation multicast frames
        // even when every process in the guest is completely idle/deadlocked.
        NetEvent::Tx { dst_mac, .. } => !dst_mac.starts_with("33:33:"),
        NetEvent::Deliver { .. } => false,
        NetEvent::Drop { .. }
        | NetEvent::Duplicate { .. }
        | NetEvent::Partition { .. }
        | NetEvent::Heal { .. }
        | NetEvent::NodeCrash { .. }
        | NetEvent::NodeRestart { .. }
        | NetEvent::LinkUpdated { .. }
        | NetEvent::Clog { .. }
        | NetEvent::Unclog { .. }
        | NetEvent::NodePause { .. }
        | NetEvent::NodeResume { .. }
        | NetEvent::ClockStep { .. }
        | NetEvent::ClockDrift { .. }
        | NetEvent::NemesisToggled { .. }
        | NetEvent::BuggifyToggled { .. }
        | NetEvent::DiskPowerLoss { .. } => true,
    }
}

/// Deterministic deadlock detector embedded in `wait_signal` and `wait_exit`.
struct DeadlockTracker {
    enabled: bool,
    target_nodes: Vec<usize>,
    driver_nodes: Vec<usize>,
    last_progress_ns: u64,
    quiescent_window_ns: u64,
    waiting_desc: String,
    detected: Option<(&'static str, String)>,
}

impl DeadlockTracker {
    fn note_progress(&mut self, cluster_ns: u64) {
        self.last_progress_ns = self.last_progress_ns.max(cluster_ns);
    }

    fn check_quiescent(&mut self, cluster_ns: u64, q: &QuiescentState) -> bool {
        if !self.enabled || self.detected.is_some() || q.has_pending_faults {
            return false;
        }
        let live_targets: Vec<usize> = self
            .target_nodes
            .iter()
            .copied()
            .filter(|i| q.live_nodes.contains(i))
            .collect();

        // Tier 2: every awaited node has exited or crashed with no pending restart.
        if live_targets.is_empty() && !self.target_nodes.is_empty() {
            self.detected = Some((
                "targets_dead",
                format!(
                    "deadlock {}: all awaited nodes have exited or crashed",
                    self.waiting_desc
                ),
            ));
            return true;
        }

        // Tier 3: every live awaited node is currently parked on a barrier.
        if !live_targets.is_empty()
            && live_targets
                .iter()
                .all(|i| q.waiting_barriers.iter().any(|(n, _)| n == i))
        {
            self.detected = Some((
                "barriers_parked",
                format!(
                    "deadlock {}: all live awaited nodes are parked on barriers waiting for host release()",
                    self.waiting_desc
                ),
            ));
            return true;
        }

        // Tier 4: cluster has parked barriers, all live drivers (if any) are
        // parked on barriers, and the remaining service nodes made zero
        // userspace/IPv4 progress for `quiescent_window_ns`.
        if !q.waiting_barriers.is_empty() {
            let live_drivers_parked = self
                .driver_nodes
                .iter()
                .filter(|i| q.live_nodes.contains(i))
                .all(|i| q.waiting_barriers.iter().any(|(n, _)| n == i));
            if live_drivers_parked
                && cluster_ns.saturating_sub(self.last_progress_ns) >= self.quiescent_window_ns
            {
                self.detected = Some((
                    "quiescent_deadlock",
                    format!(
                        "deadlock {}: cluster made zero progress for {}ms virtual time while nodes are parked on barriers",
                        self.waiting_desc,
                        self.quiescent_window_ns / 1_000_000,
                    ),
                ));
                return true;
            }
        }

        false
    }
}

/// Observer wrapper that stops as soon as a matching `http://rewind` signal or
/// barrier arrives from any allowed node, or a deadlock is detected.
struct WaitSignalObserver<'a> {
    rec: &'a mut SessionRecorder,
    names: Option<&'a [String]>,
    nodes: Option<&'a [usize]>,
    barrier: Option<bool>,
    matched: Option<ControlSignal>,
    deadlock: &'a mut DeadlockTracker,
    last_ns: u64,
}

impl ClusterObserver for WaitSignalObserver<'_> {
    fn node_record(&mut self, node: usize, step: u64, record: &[u8]) {
        self.rec.record_event(node, step, record);
        self.deadlock.note_progress(self.last_ns);
    }

    fn node_serial(&mut self, node: usize, _step: u64, byte: u8) {
        self.rec.record_serial(node, byte);
    }

    fn net_event(&mut self, event: &NetEvent) {
        self.rec.record_net(event);
        if is_meaningful_net_progress(event) {
            self.deadlock.note_progress(self.last_ns);
        }
    }

    fn control_signal(&mut self, signal: &ControlSignal) {
        self.last_ns = self.last_ns.max(signal.ns);
        self.rec.record_signal(signal);
        self.deadlock.note_progress(signal.ns);
        if self.matched.is_none()
            && let Some(found) =
                self.rec
                    .try_match_signal(self.names, self.nodes, self.barrier, false)
        {
            self.matched = Some(found);
        }
    }

    fn on_quiescent(&mut self, cluster_ns: u64, state: &QuiescentState) -> bool {
        self.last_ns = self.last_ns.max(cluster_ns);
        if self.matched.is_some() {
            return true;
        }
        self.deadlock.check_quiescent(cluster_ns, state)
    }

    fn stop(&self) -> bool {
        self.matched.is_some() || self.deadlock.detected.is_some()
    }
}

/// Evaluates whether any watched probe has reached its hit threshold and
/// constructs a canonical [`ProbeHit`] when matched.
#[allow(
    clippy::too_many_arguments,
    reason = "probe match evaluation takes watch configuration and round hit counts"
)]
fn evaluate_probe_match(
    node_names: &[String],
    names: &[String],
    targets: &[u64],
    baseline_per_node: &[Vec<(usize, u64)>],
    include_legacy: bool,
    cluster_ns: u64,
    cluster_step: u64,
    per_node: &[Vec<(usize, u64)>],
    legacy: &[u64],
) -> Option<ProbeHit> {
    for p in 0..names.len() {
        let node_sum: u64 = per_node[p]
            .iter()
            .fold(0u64, |acc, &(_, h)| acc.saturating_add(h));
        let total = if include_legacy {
            node_sum.saturating_add(legacy.get(p).copied().unwrap_or(0))
        } else {
            node_sum
        };
        if total < targets[p] {
            continue;
        }
        let mut node_hits = BTreeMap::new();
        let mut increased_node: Option<usize> = None;
        let mut first_nonzero_node: Option<usize> = None;
        for (slot, &(idx, hits)) in per_node[p].iter().enumerate() {
            if hits > 0 {
                let name = node_names
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| format!("node-{idx}"));
                node_hits.insert(name, hits);
                if first_nonzero_node.is_none() {
                    first_nonzero_node = Some(idx);
                }
            }
            let prev = baseline_per_node
                .get(p)
                .and_then(|v| v.get(slot))
                .map_or(0, |&(_, h)| h);
            if hits > prev && increased_node.is_none() {
                increased_node = Some(idx);
            }
        }
        let node = increased_node.or(first_nonzero_node).map(|idx| {
            node_names
                .get(idx)
                .cloned()
                .unwrap_or_else(|| format!("node-{idx}"))
        });
        return Some(ProbeHit {
            name: names[p].clone(),
            node,
            hits: total,
            node_hits,
            cluster_ns,
            cluster_step,
        });
    }
    None
}

/// Observer wrapper that stops on the exact slice boundary where a watched
/// `/dev/rewind-cov` (or legacy HTTP `/probe/`) probe reaches its hit threshold.
struct WaitProbeObserver<'a> {
    rec: &'a mut SessionRecorder,
    node_names: &'a [String],
    names: &'a [String],
    nodes: Option<&'a [usize]>,
    include_legacy: bool,
    targets: &'a [u64],
    baseline_per_node: &'a [Vec<(usize, u64)>],
    last_totals: Vec<u64>,
    matched: Option<ProbeHit>,
    deadlock: &'a mut DeadlockTracker,
    last_ns: u64,
}

impl ClusterObserver for WaitProbeObserver<'_> {
    fn node_record(&mut self, node: usize, step: u64, record: &[u8]) {
        self.rec.record_event(node, step, record);
        self.deadlock.note_progress(self.last_ns);
    }

    fn node_serial(&mut self, node: usize, _step: u64, byte: u8) {
        self.rec.record_serial(node, byte);
    }

    fn net_event(&mut self, event: &NetEvent) {
        self.rec.record_net(event);
        if is_meaningful_net_progress(event) {
            self.deadlock.note_progress(self.last_ns);
        }
    }

    fn control_signal(&mut self, signal: &ControlSignal) {
        self.last_ns = self.last_ns.max(signal.ns);
        self.rec.record_signal(signal);
        self.deadlock.note_progress(signal.ns);
    }

    fn on_quiescent(&mut self, cluster_ns: u64, state: &QuiescentState) -> bool {
        self.last_ns = self.last_ns.max(cluster_ns);
        if self.matched.is_some() {
            return true;
        }
        self.deadlock.check_quiescent(cluster_ns, state)
    }

    fn watched_probes(&self) -> Option<(&[String], Option<&[usize]>)> {
        Some((self.names, self.nodes))
    }

    fn on_probe_hits(
        &mut self,
        cluster_ns: u64,
        cluster_step: u64,
        per_node: &[Vec<(usize, u64)>],
        legacy: &[u64],
    ) -> bool {
        self.last_ns = self.last_ns.max(cluster_ns);
        for p in 0..self.names.len() {
            let node_sum: u64 = per_node[p]
                .iter()
                .fold(0u64, |acc, &(_, h)| acc.saturating_add(h));
            let total = if self.include_legacy {
                node_sum.saturating_add(legacy.get(p).copied().unwrap_or(0))
            } else {
                node_sum
            };
            if total > self.last_totals[p] {
                self.last_totals[p] = total;
                self.deadlock.note_progress(cluster_ns);
            }
        }
        if self.matched.is_none()
            && let Some(hit) = evaluate_probe_match(
                self.node_names,
                self.names,
                self.targets,
                self.baseline_per_node,
                self.include_legacy,
                cluster_ns,
                cluster_step,
                per_node,
                legacy,
            )
        {
            self.matched = Some(hit);
            return true;
        }
        false
    }

    fn stop(&self) -> bool {
        self.matched.is_some() || self.deadlock.detected.is_some()
    }
}

/// Observer wrapper that stops as soon as `target_node` exits or deadlocks.
struct WaitExitObserver<'a> {
    rec: &'a mut SessionRecorder,
    target_node: Option<usize>,
    deadlock: &'a mut DeadlockTracker,
    last_ns: u64,
}

impl ClusterObserver for WaitExitObserver<'_> {
    fn node_record(&mut self, node: usize, step: u64, record: &[u8]) {
        self.rec.record_event(node, step, record);
        self.deadlock.note_progress(self.last_ns);
    }

    fn node_serial(&mut self, node: usize, _step: u64, byte: u8) {
        self.rec.record_serial(node, byte);
    }

    fn net_event(&mut self, event: &NetEvent) {
        self.rec.record_net(event);
        if is_meaningful_net_progress(event) {
            self.deadlock.note_progress(self.last_ns);
        }
    }

    fn control_signal(&mut self, signal: &ControlSignal) {
        self.last_ns = self.last_ns.max(signal.ns);
        self.rec.record_signal(signal);
        self.deadlock.note_progress(signal.ns);
    }

    fn on_quiescent(&mut self, cluster_ns: u64, state: &QuiescentState) -> bool {
        self.last_ns = self.last_ns.max(cluster_ns);
        if let Some(idx) = self.target_node
            && self.rec.statuses[idx].is_some()
        {
            return true;
        }
        self.deadlock.check_quiescent(cluster_ns, state)
    }

    fn stop(&self) -> bool {
        self.target_node
            .is_some_and(|idx| self.rec.statuses[idx].is_some())
            || self.deadlock.detected.is_some()
    }
}

/// Branch-specific session metadata captured at a snapshot or checkpoint so
/// rewinding across sibling branches restores the target branch's exact trace
/// records, network log, keyframes, and recorder state instead of truncating
/// whichever branch ran last (#1427).
#[derive(Clone, Debug)]
struct SessionBranchState {
    keyframes: Vec<ClusterKeyframe>,
    node_encoders: Vec<NodeEncoders>,
    node_kf_parents: Vec<Option<u64>>,
    node_kf_boots: Vec<u32>,
    next_kf_ns: u64,
    recorded_faults: Vec<ScheduledFault>,
    node_records: Vec<Vec<(u64, Vec<u8>)>>,
    net_events: Vec<NetEvent>,
    statuses: Vec<Option<i32>>,
    buffers: Vec<NodeBuffers>,
    signals: Vec<ControlSignal>,
    consumed_signals: BTreeSet<u64>,
    last_stop: ClusterStop,
    cluster_ns: u64,
    cluster_step: u64,
}

/// Saved point-in-time snapshot of an interactive session, supporting
/// multi-branch timeline exploration (`snapshot` -> branch A -> `restore` -> branch B).
#[derive(Clone, Debug)]
struct SessionSnapshot {
    branch: SessionBranchState,
}

/// Fast in-RAM whole-cluster checkpoint for sub-millisecond in-place
/// rewinding and branch reseeding without touching the on-disk page store.
#[derive(Clone, Debug)]
struct SessionCheckpoint {
    id: ClusterCheckpointId,
    branch: SessionBranchState,
}

pub(crate) const SAVED_SNAP_MAGIC: &[u8; 8] = b"rwcsnap\0";
const SAVED_SNAP_VERSION_V3: u32 = 3;
pub(crate) const SAVED_SNAP_VERSION_V4: u32 = 4;
const SAVED_SNAP_VERSION_V7: u32 = 7;
const SAVED_SNAP_VERSION_V8: u32 = 8;
const SAVED_SNAP_VERSION_V9: u32 = 9;
const SAVED_SNAP_VERSION_V10: u32 = 10;
const SAVED_SNAP_VERSION_V11: u32 = 11;
const SAVED_SNAP_VERSION_V12: u32 = 12;
/// 3: pre-CoW-disk snapshot bincode. 4: CoW-disk snapshot bincode, before
/// coverage. 7: CoW-disk snapshot bincode followed by each keyframe's nodes'
/// coverage carried from earlier boots in the v3 coverage layout. 8: v7
/// followed by per-keyframe optional JSON-encoded `NetSwitchConfig` so active
/// branch network settings survive snapshot export/reopen. 9: v8 followed by
/// per-keyframe [`crate::cluster::ClusterVirtioExtensionV9`] carrying 6-device
/// VirtIO state and pending vsock barrier waiters. 10: v8 followed by
/// per-keyframe [`crate::cluster::ClusterVirtioExtension`] adding `virtio-blk`,
/// `virtio-console`, and `virtio-rng`. 11: v10 followed by per-keyframe
/// [`crate::cluster::ClusterBranchExtension`] preserving active per-node
/// schedules, reboot base seeds, and pending delayed branch faults. 12: v11
/// with [`rewind_vmm::coverage::Coverage`] carries including guest syscall
/// coverage (`syscalls`); v7..v11 decode pre-syscall
/// [`rewind_vmm::coverage::LegacyCoverageV11`] carries explicitly. 13: v12
/// followed by per-keyframe [`crate::cluster::ClusterNestedStateExtension`]
/// carrying optional x86_64 `kvm_nested_state` blobs. Unshipped dev versions 5
/// and 6 are rejected fail-closed.
const SAVED_SNAP_VERSION: u32 = 13;

/// Portable on-disk cluster snapshot metadata referencing content-addressed
/// guest RAM pages in `home.store()`. Multiple independent worker processes can
/// call [`ClusterSession::start_from_snapshot`] concurrently on the same file
/// to fan out parallel branches (e.g. parallel E2E tests) from one warm setup.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct SavedClusterSnapshot {
    /// JSON-encoded `ClusterManifest` (`ClusterManifest` contains `serde_json::Value`,
    /// which requires a self-describing format rather than bincode).
    pub(crate) manifest_json: String,
    pub(crate) keyframes: Vec<ClusterKeyframe>,
    pub(crate) node_encoders: Vec<NodeEncoders>,
    pub(crate) node_kf_parents: Vec<Option<u64>>,
    pub(crate) node_kf_boots: Vec<u32>,
    pub(crate) next_kf_ns: u64,
    /// JSON-encoded `Vec<ScheduledFault>` (`FaultKind` uses tagged serde).
    pub(crate) recorded_faults_json: String,
    pub(crate) node_records: Vec<Vec<(u64, Vec<u8>)>>,
    /// JSON-encoded `Vec<NetEvent>` (`NetEvent` uses tagged serde).
    pub(crate) net_events_json: String,
    pub(crate) statuses: Vec<Option<i32>>,
    pub(crate) buffers: Vec<NodeBuffers>,
    pub(crate) signals: Vec<ControlSignal>,
    pub(crate) consumed_signals: BTreeSet<u64>,
    pub(crate) cluster_ns: u64,
    pub(crate) cluster_step: u64,
}

fn encode_saved_snapshot(snap: &SavedClusterSnapshot) -> Result<Vec<u8>> {
    let mut out = SAVED_SNAP_MAGIC.to_vec();
    out.extend_from_slice(&SAVED_SNAP_VERSION.to_le_bytes());
    out.extend_from_slice(&bincode::serialize(snap)?);
    let carries: Vec<_> = snap
        .keyframes
        .iter()
        .map(crate::cluster::keyframe_carries)
        .collect();
    out.extend_from_slice(&bincode::serialize(&carries)?);
    let switch_configs_json: Vec<Option<String>> = snap
        .keyframes
        .iter()
        .map(|kf| {
            kf.switch_config
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
        })
        .collect::<std::result::Result<_, _>>()?;
    out.extend_from_slice(&bincode::serialize(&switch_configs_json)?);
    let virtio_exts: Vec<_> = snap
        .keyframes
        .iter()
        .map(crate::cluster::extract_virtio_ext)
        .collect();
    out.extend_from_slice(&bincode::serialize(&virtio_exts)?);
    let branch_exts: Vec<_> = snap
        .keyframes
        .iter()
        .map(crate::cluster::extract_branch_ext)
        .collect::<Result<_>>()?;
    out.extend_from_slice(&bincode::serialize(&branch_exts)?);
    let nested_exts: Vec<_> = snap
        .keyframes
        .iter()
        .map(crate::cluster::extract_nested_state_ext)
        .collect();
    out.extend_from_slice(&bincode::serialize(&nested_exts)?);
    Ok(out)
}

#[derive(serde::Deserialize)]
#[cfg_attr(test, derive(Clone, serde::Serialize))]
struct LegacySavedClusterSnapshotV3 {
    manifest_json: String,
    keyframes: Vec<crate::cluster::LegacyClusterKeyframeV3>,
    node_encoders: Vec<NodeEncoders>,
    node_kf_parents: Vec<Option<u64>>,
    node_kf_boots: Vec<u32>,
    next_kf_ns: u64,
    recorded_faults_json: String,
    node_records: Vec<Vec<(u64, Vec<u8>)>>,
    net_events_json: String,
    statuses: Vec<Option<i32>>,
    buffers: Vec<NodeBuffers>,
    signals: Vec<ControlSignal>,
    consumed_signals: BTreeSet<u64>,
    #[allow(dead_code, reason = "wire field in legacy v3 bincode layout")]
    cluster_ns: u64,
    #[allow(dead_code, reason = "wire field in legacy v3 bincode layout")]
    cluster_step: u64,
}

enum DecodedSavedKeyframes {
    Current(Vec<ClusterKeyframe>),
    LegacyV3(Vec<crate::cluster::LegacyClusterKeyframeV3>),
}

/// Single authoritative parsed-and-validated saved cluster snapshot shared by
/// [`ClusterSession::start_from_snapshot`] and
/// [`decode_saved_snapshot_live_assets`] (`rewind gc`) (#1356, #1357).
struct ValidatedSavedSnapshot {
    manifest: rewind_trace::cluster::ClusterManifest,
    manifest_images: Vec<PathBuf>,
    keyframes: DecodedSavedKeyframes,
    node_encoders: Vec<NodeEncoders>,
    node_kf_parents: Vec<Option<u64>>,
    node_kf_boots: Vec<u32>,
    next_kf_ns: u64,
    recorded_faults: Vec<ScheduledFault>,
    node_records: Vec<Vec<(u64, Vec<u8>)>>,
    net_events: Vec<NetEvent>,
    statuses: Vec<Option<i32>>,
    buffers: Vec<NodeBuffers>,
    signals: Vec<ControlSignal>,
    consumed_signals: BTreeSet<u64>,
}

/// Ready-to-restore saved snapshot with any legacy v3 inline disk blocks
/// already migrated into the content-addressed page store.
struct DecodedSavedSnapshot {
    manifest: rewind_trace::cluster::ClusterManifest,
    keyframes: Vec<ClusterKeyframe>,
    node_encoders: Vec<NodeEncoders>,
    node_kf_parents: Vec<Option<u64>>,
    node_kf_boots: Vec<u32>,
    next_kf_ns: u64,
    recorded_faults: Vec<ScheduledFault>,
    node_records: Vec<Vec<(u64, Vec<u8>)>>,
    net_events: Vec<NetEvent>,
    statuses: Vec<Option<i32>>,
    buffers: Vec<NodeBuffers>,
    signals: Vec<ControlSignal>,
    consumed_signals: BTreeSet<u64>,
}

fn check_node_vec_len(field: &str, actual: usize, expected: usize) -> Result<()> {
    if actual != expected {
        bail!(
            "saved cluster snapshot `{field}` has {actual} entries, manifest has {expected} nodes"
        );
    }
    Ok(())
}

struct RawSavedSnapshot {
    manifest_json: String,
    keyframes: DecodedSavedKeyframes,
    node_encoders: Vec<NodeEncoders>,
    node_kf_parents: Vec<Option<u64>>,
    node_kf_boots: Vec<u32>,
    next_kf_ns: u64,
    recorded_faults_json: String,
    node_records: Vec<Vec<(u64, Vec<u8>)>>,
    net_events_json: String,
    statuses: Vec<Option<i32>>,
    buffers: Vec<NodeBuffers>,
    signals: Vec<ControlSignal>,
    consumed_signals: BTreeSet<u64>,
}

fn validate_saved_snapshot_fields(raw: RawSavedSnapshot) -> Result<ValidatedSavedSnapshot> {
    let manifest: rewind_trace::cluster::ClusterManifest =
        crate::cluster::parse_cluster_manifest(raw.manifest_json.as_bytes())
            .context("decoding cluster manifest from saved snapshot")?;
    let manifest_images = crate::cluster::validate_manifest_and_collect_images(&manifest)
        .context("validating cluster manifest from saved snapshot")?;
    let recorded_faults: Vec<ScheduledFault> = serde_json::from_str(&raw.recorded_faults_json)
        .context("decoding recorded faults from saved snapshot")?;
    for f in &recorded_faults {
        if let FaultKind::ApplyBranch { branch } = &f.kind {
            branch
                .validate_no_nested_apply_branch()
                .map_err(|msg| anyhow::anyhow!("saved cluster snapshot recorded_faults: {msg}"))?;
        }
    }
    let net_events: Vec<NetEvent> = serde_json::from_str(&raw.net_events_json)
        .context("decoding network events from saved snapshot")?;

    let node_count = manifest.nodes.len();
    match &raw.keyframes {
        DecodedSavedKeyframes::Current(kfs) => {
            if kfs.is_empty() {
                bail!("saved cluster snapshot contains no keyframes");
            }
            for (idx, kf) in kfs.iter().enumerate() {
                if kf.nodes.len() != node_count {
                    bail!(
                        "saved cluster snapshot keyframe {idx} has {} nodes, manifest has {node_count}",
                        kf.nodes.len()
                    );
                }
                crate::cluster::validate_keyframe(kf)?;
            }
            crate::cluster::validate_cluster_keyframe_ram(kfs, &manifest)?;
        }
        DecodedSavedKeyframes::LegacyV3(kfs) => {
            if kfs.is_empty() {
                bail!("saved cluster snapshot contains no keyframes");
            }
            for (idx, kf) in kfs.iter().enumerate() {
                if kf.nodes.len() != node_count {
                    bail!(
                        "saved cluster snapshot keyframe {idx} has {} nodes, manifest has {node_count}",
                        kf.nodes.len()
                    );
                }
                crate::cluster::validate_v3_keyframe(kf)?;
            }
            crate::cluster::validate_v3_cluster_keyframe_ram(kfs, &manifest)?;
        }
    }

    check_node_vec_len("node_encoders", raw.node_encoders.len(), node_count)?;
    check_node_vec_len("node_kf_parents", raw.node_kf_parents.len(), node_count)?;
    check_node_vec_len("node_kf_boots", raw.node_kf_boots.len(), node_count)?;
    check_node_vec_len("node_records", raw.node_records.len(), node_count)?;
    check_node_vec_len("statuses", raw.statuses.len(), node_count)?;
    check_node_vec_len("buffers", raw.buffers.len(), node_count)?;

    Ok(ValidatedSavedSnapshot {
        manifest,
        manifest_images,
        keyframes: raw.keyframes,
        node_encoders: raw.node_encoders,
        node_kf_parents: raw.node_kf_parents,
        node_kf_boots: raw.node_kf_boots,
        next_kf_ns: raw.next_kf_ns,
        recorded_faults,
        node_records: raw.node_records,
        net_events,
        statuses: raw.statuses,
        buffers: raw.buffers,
        signals: raw.signals,
        consumed_signals: raw.consumed_signals,
    })
}

/// Single authoritative decoder/validator shared by both snapshot restore and
/// `rewind gc` live-asset scanning.
fn parse_and_validate_saved_snapshot(bytes: &[u8]) -> Result<ValidatedSavedSnapshot> {
    let hdr = SAVED_SNAP_MAGIC.len() + 4;
    if bytes.len() < hdr || &bytes[..SAVED_SNAP_MAGIC.len()] != SAVED_SNAP_MAGIC {
        bail!("not a valid rewind cluster snapshot file");
    }
    let version = u32::from_le_bytes(
        bytes[SAVED_SNAP_MAGIC.len()..hdr]
            .try_into()
            .expect("four bytes"),
    );
    let raw = match version {
        SAVED_SNAP_VERSION | SAVED_SNAP_VERSION_V12 | SAVED_SNAP_VERSION_V11 => {
            let mut rest = &bytes[hdr..];
            let mut snap: SavedClusterSnapshot = bincode::deserialize_from(&mut rest)?;
            let carries: Vec<Vec<Option<Box<rewind_vmm::coverage::Coverage>>>> =
                if version >= SAVED_SNAP_VERSION_V12 {
                    bincode::deserialize_from(&mut rest)?
                } else {
                    let legacy: Vec<Vec<Option<Box<rewind_vmm::coverage::LegacyCoverageV11>>>> =
                        bincode::deserialize_from(&mut rest)?;
                    legacy
                        .into_iter()
                        .map(crate::cluster::convert_legacy_carries)
                        .collect()
                };
            let switch_configs_json: Vec<Option<String>> =
                bincode::deserialize_from(&mut rest)?;
            let virtio_exts: Vec<crate::cluster::ClusterVirtioExtension> =
                bincode::deserialize_from(&mut rest)?;
            let (branch_exts, nested_exts) = if version == SAVED_SNAP_VERSION {
                let branch_exts: Vec<crate::cluster::ClusterBranchExtension> =
                    bincode::deserialize_from(&mut rest)?;
                let nested_exts: Vec<crate::cluster::ClusterNestedStateExtension> =
                    crate::cluster::bincode_deserialize_exact(rest)?;
                (branch_exts, Some(nested_exts))
            } else {
                let branch_exts: Vec<crate::cluster::ClusterBranchExtension> =
                    crate::cluster::bincode_deserialize_exact(rest)?;
                (branch_exts, None)
            };
            if carries.len() != snap.keyframes.len() {
                bail!(
                    "cluster snapshot carries coverage for {} keyframes, has {}",
                    carries.len(),
                    snap.keyframes.len()
                );
            }
            if switch_configs_json.len() != snap.keyframes.len() {
                bail!(
                    "cluster snapshot carries switch_config for {} keyframes, has {}",
                    switch_configs_json.len(),
                    snap.keyframes.len()
                );
            }
            if virtio_exts.len() != snap.keyframes.len() {
                bail!(
                    "cluster snapshot carries VirtIO extensions for {} keyframes, has {}",
                    virtio_exts.len(),
                    snap.keyframes.len()
                );
            }
            if branch_exts.len() != snap.keyframes.len() {
                bail!(
                    "cluster snapshot carries branch extensions for {} keyframes, has {}",
                    branch_exts.len(),
                    snap.keyframes.len()
                );
            }
            if let Some(nested_exts) = nested_exts.as_ref()
                && nested_exts.len() != snap.keyframes.len()
            {
                bail!(
                    "cluster snapshot carries nested-state extensions for {} keyframes, has {}",
                    nested_exts.len(),
                    snap.keyframes.len()
                );
            }
            for (idx, ((((kf, c), sc_json), vext), bext)) in snap
                .keyframes
                .iter_mut()
                .zip(carries)
                .zip(switch_configs_json)
                .zip(virtio_exts)
                .zip(branch_exts)
                .enumerate()
            {
                crate::cluster::restore_carries(kf, c)?;
                kf.switch_config = sc_json
                    .map(|json| {
                        serde_json::from_str(&json)
                            .context("decoding switch_config from saved cluster snapshot")
                    })
                    .transpose()?;
                crate::cluster::restore_virtio_ext(kf, vext)?;
                crate::cluster::restore_branch_ext(kf, bext)?;
                if let Some(nested_exts) = nested_exts.as_ref() {
                    crate::cluster::restore_nested_state_ext(kf, nested_exts[idx].clone())?;
                }
            }
            RawSavedSnapshot {
                manifest_json: snap.manifest_json,
                keyframes: DecodedSavedKeyframes::Current(snap.keyframes),
                node_encoders: snap.node_encoders,
                node_kf_parents: snap.node_kf_parents,
                node_kf_boots: snap.node_kf_boots,
                next_kf_ns: snap.next_kf_ns,
                recorded_faults_json: snap.recorded_faults_json,
                node_records: snap.node_records,
                net_events_json: snap.net_events_json,
                statuses: snap.statuses,
                buffers: snap.buffers,
                signals: snap.signals,
                consumed_signals: snap.consumed_signals,
            }
        }
        SAVED_SNAP_VERSION_V10 | SAVED_SNAP_VERSION_V9 => {
            let mut rest = &bytes[hdr..];
            let mut snap: SavedClusterSnapshot = bincode::deserialize_from(&mut rest)?;
            let legacy_carries: Vec<Vec<Option<Box<rewind_vmm::coverage::LegacyCoverageV11>>>> =
                bincode::deserialize_from(&mut rest)?;
            let carries: Vec<Vec<Option<Box<rewind_vmm::coverage::Coverage>>>> = legacy_carries
                .into_iter()
                .map(crate::cluster::convert_legacy_carries)
                .collect();
            let switch_configs_json: Vec<Option<String>> =
                bincode::deserialize_from(&mut rest)?;
            let virtio_exts: Vec<crate::cluster::ClusterVirtioExtension> =
                if version == SAVED_SNAP_VERSION_V9 {
                    let v9: Vec<crate::cluster::ClusterVirtioExtensionV9> =
                        crate::cluster::bincode_deserialize_exact(rest)?;
                    v9.into_iter().map(Into::into).collect()
                } else {
                    crate::cluster::bincode_deserialize_exact(rest)?
                };
            if carries.len() != snap.keyframes.len() {
                bail!(
                    "cluster snapshot carries coverage for {} keyframes, has {}",
                    carries.len(),
                    snap.keyframes.len()
                );
            }
            if switch_configs_json.len() != snap.keyframes.len() {
                bail!(
                    "cluster snapshot carries switch_config for {} keyframes, has {}",
                    switch_configs_json.len(),
                    snap.keyframes.len()
                );
            }
            if virtio_exts.len() != snap.keyframes.len() {
                bail!(
                    "cluster snapshot carries VirtIO extensions for {} keyframes, has {}",
                    virtio_exts.len(),
                    snap.keyframes.len()
                );
            }
            for (((kf, c), sc_json), vext) in snap
                .keyframes
                .iter_mut()
                .zip(carries)
                .zip(switch_configs_json)
                .zip(virtio_exts)
            {
                crate::cluster::restore_carries(kf, c)?;
                kf.switch_config = sc_json
                    .map(|json| {
                        serde_json::from_str(&json)
                            .context("decoding switch_config from saved cluster snapshot")
                    })
                    .transpose()?;
                crate::cluster::restore_virtio_ext(kf, vext)?;
            }
            RawSavedSnapshot {
                manifest_json: snap.manifest_json,
                keyframes: DecodedSavedKeyframes::Current(snap.keyframes),
                node_encoders: snap.node_encoders,
                node_kf_parents: snap.node_kf_parents,
                node_kf_boots: snap.node_kf_boots,
                next_kf_ns: snap.next_kf_ns,
                recorded_faults_json: snap.recorded_faults_json,
                node_records: snap.node_records,
                net_events_json: snap.net_events_json,
                statuses: snap.statuses,
                buffers: snap.buffers,
                signals: snap.signals,
                consumed_signals: snap.consumed_signals,
            }
        }
        SAVED_SNAP_VERSION_V8 => {
            let mut rest = &bytes[hdr..];
            let mut snap: SavedClusterSnapshot = bincode::deserialize_from(&mut rest)?;
            let legacy_carries: Vec<Vec<Option<Box<rewind_vmm::coverage::LegacyCoverageV11>>>> =
                bincode::deserialize_from(&mut rest)?;
            let carries: Vec<Vec<Option<Box<rewind_vmm::coverage::Coverage>>>> = legacy_carries
                .into_iter()
                .map(crate::cluster::convert_legacy_carries)
                .collect();
            let switch_configs_json: Vec<Option<String>> =
                crate::cluster::bincode_deserialize_exact(rest)?;
            if carries.len() != snap.keyframes.len() {
                bail!(
                    "cluster snapshot carries coverage for {} keyframes, has {}",
                    carries.len(),
                    snap.keyframes.len()
                );
            }
            if switch_configs_json.len() != snap.keyframes.len() {
                bail!(
                    "cluster snapshot carries switch_config for {} keyframes, has {}",
                    switch_configs_json.len(),
                    snap.keyframes.len()
                );
            }
            for ((kf, c), sc_json) in snap
                .keyframes
                .iter_mut()
                .zip(carries)
                .zip(switch_configs_json)
            {
                crate::cluster::restore_carries(kf, c)?;
                kf.switch_config = sc_json
                    .map(|json| {
                        serde_json::from_str(&json)
                            .context("decoding switch_config from saved cluster snapshot")
                    })
                    .transpose()?;
            }
            RawSavedSnapshot {
                manifest_json: snap.manifest_json,
                keyframes: DecodedSavedKeyframes::Current(snap.keyframes),
                node_encoders: snap.node_encoders,
                node_kf_parents: snap.node_kf_parents,
                node_kf_boots: snap.node_kf_boots,
                next_kf_ns: snap.next_kf_ns,
                recorded_faults_json: snap.recorded_faults_json,
                node_records: snap.node_records,
                net_events_json: snap.net_events_json,
                statuses: snap.statuses,
                buffers: snap.buffers,
                signals: snap.signals,
                consumed_signals: snap.consumed_signals,
            }
        }
        SAVED_SNAP_VERSION_V7 => {
            let mut rest = &bytes[hdr..];
            let mut snap: SavedClusterSnapshot = bincode::deserialize_from(&mut rest)?;
            let legacy_carries: Vec<Vec<Option<Box<rewind_vmm::coverage::LegacyCoverageV11>>>> =
                crate::cluster::bincode_deserialize_exact(rest)?;
            let carries: Vec<Vec<Option<Box<rewind_vmm::coverage::Coverage>>>> = legacy_carries
                .into_iter()
                .map(crate::cluster::convert_legacy_carries)
                .collect();
            if carries.len() != snap.keyframes.len() {
                bail!(
                    "cluster snapshot carries coverage for {} keyframes, has {}",
                    carries.len(),
                    snap.keyframes.len()
                );
            }
            for (kf, c) in snap.keyframes.iter_mut().zip(carries) {
                crate::cluster::restore_carries(kf, c)?;
            }
            RawSavedSnapshot {
                manifest_json: snap.manifest_json,
                keyframes: DecodedSavedKeyframes::Current(snap.keyframes),
                node_encoders: snap.node_encoders,
                node_kf_parents: snap.node_kf_parents,
                node_kf_boots: snap.node_kf_boots,
                next_kf_ns: snap.next_kf_ns,
                recorded_faults_json: snap.recorded_faults_json,
                node_records: snap.node_records,
                net_events_json: snap.net_events_json,
                statuses: snap.statuses,
                buffers: snap.buffers,
                signals: snap.signals,
                consumed_signals: snap.consumed_signals,
            }
        }
        SAVED_SNAP_VERSION_V4 => {
            let snap: SavedClusterSnapshot =
                crate::cluster::bincode_deserialize_exact(&bytes[hdr..])?;
            RawSavedSnapshot {
                manifest_json: snap.manifest_json,
                keyframes: DecodedSavedKeyframes::Current(snap.keyframes),
                node_encoders: snap.node_encoders,
                node_kf_parents: snap.node_kf_parents,
                node_kf_boots: snap.node_kf_boots,
                next_kf_ns: snap.next_kf_ns,
                recorded_faults_json: snap.recorded_faults_json,
                node_records: snap.node_records,
                net_events_json: snap.net_events_json,
                statuses: snap.statuses,
                buffers: snap.buffers,
                signals: snap.signals,
                consumed_signals: snap.consumed_signals,
            }
        }
        SAVED_SNAP_VERSION_V3 => {
            let legacy: LegacySavedClusterSnapshotV3 =
                crate::cluster::bincode_deserialize_exact(&bytes[hdr..])?;
            RawSavedSnapshot {
                manifest_json: legacy.manifest_json,
                keyframes: DecodedSavedKeyframes::LegacyV3(legacy.keyframes),
                node_encoders: legacy.node_encoders,
                node_kf_parents: legacy.node_kf_parents,
                node_kf_boots: legacy.node_kf_boots,
                next_kf_ns: legacy.next_kf_ns,
                recorded_faults_json: legacy.recorded_faults_json,
                node_records: legacy.node_records,
                net_events_json: legacy.net_events_json,
                statuses: legacy.statuses,
                buffers: legacy.buffers,
                signals: legacy.signals,
                consumed_signals: legacy.consumed_signals,
            }
        }
        v if v > SAVED_SNAP_VERSION => {
            return Err(crate::cluster::NewerFormatVersionError {
                kind: "cluster snapshot",
                found: v,
                max_supported: SAVED_SNAP_VERSION,
            }
            .into());
        }
        _ => bail!(
            "unsupported cluster snapshot version {version} (expected {SAVED_SNAP_VERSION})"
        ),
    };
    validate_saved_snapshot_fields(raw)
}

fn decode_saved_snapshot(bytes: &[u8], store: &mut Store) -> Result<DecodedSavedSnapshot> {
    let validated = parse_and_validate_saved_snapshot(bytes)?;
    let mut keyframes = match validated.keyframes {
        DecodedSavedKeyframes::Current(kfs) => kfs,
        DecodedSavedKeyframes::LegacyV3(legacy) => {
            let mut kfs = Vec::with_capacity(legacy.len());
            for lckf in legacy {
                kfs.push(crate::cluster::convert_v3_keyframe(lckf, Some(store))?);
            }
            kfs
        }
    };
    for ckf in &mut keyframes {
        crate::cluster::hydrate_node_monitor_idle(ckf);
    }
    Ok(DecodedSavedSnapshot {
        manifest: validated.manifest,
        keyframes,
        node_encoders: validated.node_encoders,
        node_kf_parents: validated.node_kf_parents,
        node_kf_boots: validated.node_kf_boots,
        next_kf_ns: validated.next_kf_ns,
        recorded_faults: validated.recorded_faults,
        node_records: validated.node_records,
        net_events: validated.net_events,
        statuses: validated.statuses,
        buffers: validated.buffers,
        signals: validated.signals,
        consumed_signals: validated.consumed_signals,
    })
}

/// Extracts all live store page hashes (guest RAM + disk blocks) and referenced
/// image paths (`spec.image` + `disk_image` + `disk.base_image`) from a saved
/// cluster snapshot file, sharing [`parse_and_validate_saved_snapshot`] with
/// restore so `rewind gc` validates identically and fails closed on corrupt or
/// unsupported snapshots.
pub(crate) fn decode_saved_snapshot_live_assets(
    bytes: &[u8],
) -> Result<(Vec<[u8; 32]>, Vec<PathBuf>)> {
    let validated = parse_and_validate_saved_snapshot(bytes)?;
    let mut hashes = Vec::new();
    let mut images = validated.manifest_images;
    match &validated.keyframes {
        DecodedSavedKeyframes::Current(kfs) => {
            for ckf in kfs {
                crate::cluster::collect_keyframe_live_assets(ckf, &mut hashes, &mut images)?;
            }
        }
        DecodedSavedKeyframes::LegacyV3(kfs) => {
            for ckf in kfs {
                crate::cluster::collect_v3_keyframe_live_assets(ckf, &mut hashes);
            }
        }
    }
    Ok((hashes, images))
}

/// Per-node live snapshot returned by `status` / `advance`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct NodeStatus {
    pub name: String,
    pub ip: String,
    pub mac: String,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rack: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dc: Option<String>,
    pub step: u64,
    pub local_ns: u64,
    pub boot_count: u32,
    pub crashed: bool,
    pub paused: bool,
    pub exited: bool,
    pub exit_code: Option<i32>,
}

/// One guest connection currently parked on `http://rewind/barrier/<name>`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ParkedBarrier {
    pub node: String,
    pub name: String,
}

/// Per-node state summary included in [`DeadlockInfo`].
#[derive(Clone, Debug, serde::Serialize)]
pub struct DeadlockNodeState {
    pub name: String,
    pub state: String,
}

/// Structured deadlock diagnostic returned when `wait_signal` or `wait_exit`
/// detects that the awaited condition can never be satisfied.
#[derive(Clone, Debug, serde::Serialize)]
pub struct DeadlockInfo {
    pub kind: String,
    pub message: String,
    pub cluster_ns: u64,
    pub cluster_step: u64,
    pub waiting_barriers: Vec<ParkedBarrier>,
    pub unconsumed_signals: Vec<SessionSignal>,
    pub node_states: Vec<DeadlockNodeState>,
}

/// Overall live cluster status.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ClusterStatus {
    pub id: String,
    pub name: String,
    pub seed: u64,
    pub schedule: u64,
    pub cluster_ns: u64,
    pub cluster_step: u64,
    pub nemesis_enabled: bool,
    pub buggify_enabled: bool,
    pub stats: NetStats,
    pub active_partitions: Vec<(String, String)>,
    pub waiting_barriers: Vec<ParkedBarrier>,
    pub probes: BTreeMap<String, u64>,
    pub nodes: Vec<NodeStatus>,
}

/// Result of `ClusterSession::advance`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct AdvanceResult {
    pub cluster_ns: u64,
    pub cluster_step: u64,
    pub stop: String,
    pub nodes: Vec<NodeStatus>,
}

/// One guest signal/barrier event surfaced with its resolved node name.
#[derive(Clone, Debug, serde::Serialize)]
pub struct SessionSignal {
    pub seq: u64,
    pub ns: u64,
    pub node: String,
    pub name: String,
    pub payload: String,
    pub barrier: bool,
    pub conn_id: Option<u64>,
}

/// Result of `ClusterSession::wait_signal`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct WaitSignalResult {
    pub matched: bool,
    pub signal: Option<SessionSignal>,
    pub cluster_ns: u64,
    pub cluster_step: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadlock: Option<DeadlockInfo>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waiting_barriers: Vec<ParkedBarrier>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unconsumed_signals: Vec<SessionSignal>,
}

/// Matched probe hit returned by [`ClusterSession::wait_probe`].
#[derive(Clone, Debug, serde::Serialize)]
pub struct ProbeHit {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    pub hits: u64,
    pub node_hits: BTreeMap<String, u64>,
    pub cluster_ns: u64,
    pub cluster_step: u64,
}

/// Result of [`ClusterSession::wait_probe`].
#[derive(Clone, Debug, serde::Serialize)]
pub struct WaitProbeResult {
    pub matched: bool,
    pub probe: Option<ProbeHit>,
    pub cluster_ns: u64,
    pub cluster_step: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadlock: Option<DeadlockInfo>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waiting_barriers: Vec<ParkedBarrier>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unconsumed_signals: Vec<SessionSignal>,
}

/// Result of `ClusterSession::wait_exit`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct WaitExitResult {
    pub exited: bool,
    pub exit_code: Option<i32>,
    pub cluster_ns: u64,
    pub cluster_step: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadlock: Option<DeadlockInfo>,
}

/// Result of `ClusterSession::screenshot`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ScreenshotResult {
    pub path: String,
    pub width: u32,
    pub height: u32,
    pub cluster_ns: u64,
    pub cluster_step: u64,
    pub non_blank: bool,
}

/// Result of `ClusterSession::cat`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct CatResult {
    pub found: bool,
    pub content: Option<String>,
    pub content_base64: Option<String>,
    pub error: Option<String>,
}

/// One directory entry returned by `ClusterSession::files`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct FileEntry {
    pub path: String,
    pub kind: String,
    pub mode: u32,
    pub size: u64,
    pub target: Option<String>,
}

/// Result of `ClusterSession::files`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct FilesResult {
    pub found: bool,
    pub entries: Vec<FileEntry>,
    pub error: Option<String>,
}

/// Interactive multi-node deterministic simulation session.
pub struct ClusterSession {
    home: Home,
    prepared: PreparedCluster,
    cluster: Cluster,
    store: Option<Store>,
    keyframes_mode: Keyframes,
    started: Instant,
    node_names: Vec<String>,
    name_to_idx: HashMap<String, usize>,
    recorder: SessionRecorder,
    recorded_faults: Vec<ScheduledFault>,
    keyframes: Vec<ClusterKeyframe>,
    node_kf_parents: Vec<Option<u64>>,
    node_kf_boots: Vec<u32>,
    next_kf_ns: u64,
    snapshots: HashMap<String, SessionSnapshot>,
    next_snap_id: u64,
    checkpoints: HashMap<String, SessionCheckpoint>,
    next_cp_id: u64,
    last_stop: ClusterStop,
    finished: bool,
}

impl std::fmt::Debug for ClusterSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClusterSession")
            .field("name", &self.prepared.manifest.name)
            .field("cluster_ns", &self.cluster.cluster_ns())
            .field("cluster_step", &self.cluster.cluster_step())
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl ClusterSession {
    /// Boots a new interactive multi-node cluster from `spec_file` and `opts`.
    pub fn start(
        home: Home,
        guest: &Guest,
        spec_file: &ClusterSpecFile,
        spec_dir: &Path,
        opts: &ClusterRunOptions,
    ) -> Result<ClusterSession> {
        let spec_source = serde_json::to_string(spec_file)?;
        let prepared = prepare_cluster(&home, guest, spec_file, spec_dir, &spec_source, opts)?;
        Self::start_prepared(home, prepared, opts.keyframes, opts.echo)
    }

    /// Boots a new interactive multi-node cluster directly from an already
    /// prepared [`PreparedCluster`].
    pub(crate) fn start_prepared(
        home: Home,
        prepared: PreparedCluster,
        keyframes_mode: Keyframes,
        echo: bool,
    ) -> Result<ClusterSession> {
        // Always enable KVM dirty logging in interactive sessions so `snapshot()`
        // and periodic keyframes work seamlessly on demand.
        let dirty_log = DirtyLog::On;
        let cluster = Cluster::boot(prepared.cluster_config.clone(), dirty_log)?;

        let node_names: Vec<String> = prepared
            .manifest
            .nodes
            .iter()
            .map(|n| n.name.clone())
            .collect();
        let name_to_idx: HashMap<String, usize> = node_names
            .iter()
            .enumerate()
            .map(|(i, n)| (n.clone(), i))
            .collect();
        let n_count = node_names.len();

        let store = if keyframes_mode == Keyframes::Take {
            Some(Store::open(&home.store())?)
        } else {
            None
        };

        let recorder = SessionRecorder::new(node_names.clone(), echo);

        Ok(ClusterSession {
            home,
            prepared,
            cluster,
            store,
            keyframes_mode,
            started: Instant::now(),
            node_names,
            name_to_idx,
            recorder,
            recorded_faults: Vec::new(),
            keyframes: Vec::new(),
            node_kf_parents: vec![None; n_count],
            node_kf_boots: vec![1; n_count],
            next_kf_ns: CLUSTER_KEYFRAME_INTERVAL_NS,
            snapshots: HashMap::new(),
            next_snap_id: 1,
            checkpoints: HashMap::new(),
            next_cp_id: 1,
            last_stop: ClusterStop::Paused,
            finished: false,
        })
    }

    /// Current cluster virtual clock in nanoseconds.
    pub(crate) fn cluster_ns(&self) -> u64 {
        self.cluster.cluster_ns()
    }

    /// Stop reason from the most recent `advance`/`wait_*` call.
    pub(crate) fn last_stop(&self) -> ClusterStop {
        self.last_stop
    }

    /// Applies a fresh [`BranchConfig`] to the live cluster in place without
    /// rewinding, matching `WarmCluster::run`'s multi-step lineage replay, and
    /// records a step-pinned [`FaultKind::ApplyBranch`] so standalone replay
    /// and keyframe seeking reproduce the exact branched execution.
    pub fn branch_in_place(&mut self, branch: &BranchConfig) -> Result<()> {
        let fault = ScheduledFault {
            at_ns: self.cluster.cluster_ns(),
            at_step: Some(self.cluster.cluster_step()),
            kind: FaultKind::ApplyBranch {
                branch: Box::new(branch.clone()),
            },
        };
        self.cluster
            .branch_in_place_observed(branch, &mut self.recorder)?;
        self.recorded_faults.push(fault);
        Ok(())
    }

    /// Starts a new independent interactive cluster session directly from a
    /// saved snapshot file produced by [`ClusterSession::save_snapshot`].
    ///
    /// Safe to invoke concurrently from many processes sharing `home.store()`,
    /// enabling parallel fan-out of tests or chaos branches from one warm setup.
    pub fn start_from_snapshot(
        home: Home,
        path: &Path,
        name_override: Option<String>,
        keyframes_mode: Keyframes,
        echo: bool,
    ) -> Result<ClusterSession> {
        let bytes = fs::read(path)
            .with_context(|| format!("reading cluster snapshot {}", path.display()))?;
        let mut store = Store::open(&home.store())?;
        let saved = decode_saved_snapshot(&bytes, &mut store)?;
        let mut manifest = saved.manifest;
        let recorded_faults = saved.recorded_faults;
        let net_events = saved.net_events;
        if let Some(name) = name_override {
            manifest.name = name;
        }
        let cluster_config = config_from_manifest(&home, &manifest)?;
        let pages = ReadPages(&store);
        let mut cluster = Cluster::restore(
            cluster_config.clone(),
            &saved.keyframes,
            &pages,
            &saved.node_records,
            DirtyLog::On,
        )?;
        cluster.set_node_encoders(&saved.node_encoders);
        // Register the opened snapshot path as a GC root only after manifest
        // decoding and Cluster::restore succeed (while `store` still holds the
        // page-store lock) so rejected snapshots never leave a stale root
        // marker blocking future GC runs (#1014, #1070).
        let _ = register_snapshot_root(&home, path, true)?;

        let node_names: Vec<String> = manifest.nodes.iter().map(|n| n.name.clone()).collect();
        let name_to_idx: HashMap<String, usize> = node_names
            .iter()
            .enumerate()
            .map(|(i, n)| (n.clone(), i))
            .collect();
        let init_marks = SessionRecorder::rebuild_init_marks(&saved.node_records);
        let recorder = SessionRecorder {
            node_names: node_names.clone(),
            node_records: saved.node_records,
            net_events,
            statuses: saved.statuses,
            init_marks,
            buffers: saved.buffers,
            signals: saved.signals,
            consumed_signals: saved.consumed_signals,
            echo,
        };
        let prepared = PreparedCluster {
            id: manifest.id.clone(),
            manifest,
            cluster_config,
        };

        Ok(ClusterSession {
            home,
            prepared,
            cluster,
            store: Some(store),
            keyframes_mode,
            started: Instant::now(),
            node_names,
            name_to_idx,
            recorder,
            recorded_faults,
            keyframes: saved.keyframes,
            node_kf_parents: saved.node_kf_parents,
            node_kf_boots: saved.node_kf_boots,
            next_kf_ns: saved.next_kf_ns,
            snapshots: HashMap::new(),
            next_snap_id: 1,
            checkpoints: HashMap::new(),
            next_cp_id: 1,
            last_stop: ClusterStop::Paused,
            finished: false,
        })
    }

    pub fn id(&self) -> &str {
        self.prepared.id.as_str()
    }

    pub fn node_names(&self) -> &[String] {
        &self.node_names
    }

    /// Decodes the live trace collected so far for `node`.
    pub fn node_trace(&self, node: &str) -> Result<Trace> {
        let idx = self.node_index(node)?;
        Ok(Trace::decode(&self.recorder.node_records[idx])?)
    }

    pub fn node_index(&self, name: &str) -> Result<usize> {
        self.name_to_idx.get(name).copied().with_context(|| {
            format!(
                "unknown node {name:?} (nodes: {})",
                self.node_names.join(", ")
            )
        })
    }

    /// Current effective virtual switch configuration (including active branch overrides).
    pub fn switch_config(&self) -> &NetSwitchConfig {
        self.cluster.switch_config()
    }

    /// Returns the live status of the cluster and every node.
    pub fn status(&self) -> Result<ClusterStatus> {
        let active_partitions = self
            .cluster
            .active_partitions()
            .into_iter()
            .map(|(a, b)| (self.node_names[a].clone(), self.node_names[b].clone()))
            .collect();
        let waiting_barriers = self.waiting_barriers();
        Ok(ClusterStatus {
            id: self.prepared.id.as_str().to_string(),
            name: self.prepared.manifest.name.clone(),
            seed: self.prepared.manifest.seed,
            schedule: self.prepared.manifest.schedule,
            cluster_ns: self.cluster.cluster_ns(),
            cluster_step: self.cluster.cluster_step(),
            nemesis_enabled: self.cluster.nemesis_enabled(),
            buggify_enabled: self.cluster.buggify_enabled(),
            stats: self.cluster.switch_stats(),
            active_partitions,
            waiting_barriers,
            probes: self.cluster.probes()?,
            nodes: self.node_statuses(),
        })
    }

    fn waiting_barriers(&self) -> Vec<ParkedBarrier> {
        self.cluster
            .waiting_barriers()
            .into_iter()
            .map(|(idx, name)| ParkedBarrier {
                node: self
                    .node_names
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| format!("node-{idx}")),
                name,
            })
            .collect()
    }

    fn unconsumed_signals(&self) -> Vec<SessionSignal> {
        self.recorder
            .signals
            .iter()
            .filter(|s| !self.recorder.consumed_signals.contains(&s.seq))
            .cloned()
            .map(|s| self.format_signal(s))
            .collect()
    }

    fn driver_node_indices(&self) -> Vec<usize> {
        self.prepared
            .manifest
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, nm)| nm.role == "driver")
            .map(|(i, _)| i)
            .collect()
    }

    fn build_deadlock_info(&self, kind: &str, base_message: String) -> DeadlockInfo {
        let waiting_barriers = self.waiting_barriers();
        let unconsumed_signals = self.unconsumed_signals();
        let raw_barriers = self.cluster.waiting_barriers();
        let node_states: Vec<DeadlockNodeState> = self
            .node_names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let state = if let Some(raw) = self.recorder.statuses[i] {
                    format!("exited:{}", decode_exit_code(raw))
                } else if self.cluster.node_is_exited(i) {
                    "exited".into()
                } else if self.cluster.node_is_crashed(i) {
                    "crashed".into()
                } else if self.cluster.node_is_paused(i) {
                    "paused".into()
                } else {
                    let bars: Vec<&str> = raw_barriers
                        .iter()
                        .filter(|(idx, _)| *idx == i)
                        .map(|(_, b)| b.as_str())
                        .collect();
                    if !bars.is_empty() {
                        format!("parked:{}", bars.join(","))
                    } else if self.cluster.node_is_idle(i) {
                        "idle".into()
                    } else {
                        "running".into()
                    }
                };
                DeadlockNodeState {
                    name: name.clone(),
                    state,
                }
            })
            .collect();

        let states_summary: Vec<String> = node_states
            .iter()
            .map(|ns| format!("{}={}", ns.name, ns.state))
            .collect();
        let mut message = format!(
            "{base_message} at {:.1}ms [{}]",
            self.cluster.cluster_ns() as f64 / 1_000_000.0,
            states_summary.join(", "),
        );
        if !unconsumed_signals.is_empty() {
            let sigs: Vec<String> = unconsumed_signals
                .iter()
                .map(|s| {
                    let kind_tag = if s.barrier { "barrier" } else { "signal" };
                    format!("{}:{}:{}", s.node, kind_tag, s.name)
                })
                .collect();
            message.push_str(&format!("; unconsumed: [{}]", sigs.join(", ")));
        }

        DeadlockInfo {
            kind: kind.into(),
            message,
            cluster_ns: self.cluster.cluster_ns(),
            cluster_step: self.cluster.cluster_step(),
            waiting_barriers,
            unconsumed_signals,
            node_states,
        }
    }

    fn node_statuses(&self) -> Vec<NodeStatus> {
        let outcomes = self.cluster.node_outcomes();
        self.prepared
            .manifest
            .nodes
            .iter()
            .enumerate()
            .map(|(i, nm)| {
                let o = &outcomes[i];
                let exit_code = self.recorder.statuses[i].map(decode_exit_code);
                NodeStatus {
                    name: nm.name.clone(),
                    ip: nm.ip.clone(),
                    mac: format!(
                        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                        nm.mac[0], nm.mac[1], nm.mac[2], nm.mac[3], nm.mac[4], nm.mac[5]
                    ),
                    role: nm.role.clone(),
                    zone: nm.zone.clone(),
                    rack: nm.rack.clone(),
                    dc: nm.dc.clone(),
                    step: o.steps,
                    local_ns: o.local_ns,
                    boot_count: o.boot_count,
                    crashed: o.crashed,
                    paused: self.cluster.node_is_paused(i),
                    exited: self.cluster.node_exited(i),
                    exit_code,
                }
            })
            .collect()
    }

    /// Captures a periodic cluster keyframe if enabled and due.
    fn maybe_capture_periodic_keyframe(&mut self) -> Result<()> {
        if self.keyframes_mode != Keyframes::Take {
            return Ok(());
        }
        if self.cluster.cluster_ns() < self.next_kf_ns {
            return Ok(());
        }
        self.capture_keyframe_now()?;
        self.next_kf_ns = self
            .cluster
            .cluster_ns()
            .saturating_add(CLUSTER_KEYFRAME_INTERVAL_NS);
        Ok(())
    }

    fn capture_keyframe_now(&mut self) -> Result<()> {
        let step = self.cluster.cluster_step();
        let ns = self.cluster.cluster_ns();
        if let Some(last) = self.keyframes.last_mut()
            && last.cluster_step == step
        {
            if last.cluster_ns != ns {
                // Idle advance moved `cluster_ns` forward without bumping
                // `cluster_step`; update the tail keyframe's virtual time and
                // switch snapshot in place so newer snapshots and finish()
                // preserve the current clock without creating duplicate
                // per-step keyframe filenames (earlier snapshots hold their
                // own cloned `self.keyframes`).
                last.cluster_ns = ns;
                last.switch = self.cluster.switch_snapshot();
                last.switch_config = Some(self.cluster.switch_config().clone());
            }
            return Ok(());
        }
        if self.store.is_none() {
            self.store = Some(Store::open(&self.home.store())?);
        }
        let store = self.store.as_mut().expect("store opened above");
        let mut pages = StorePages(store);
        let parent_step = self.keyframes.last().map(|k| k.cluster_step);
        let parents = compute_node_parents(&self.cluster, &self.node_kf_parents, &self.node_kf_boots);
        let ckf = self.cluster.keyframe(&mut pages, parent_step, &parents)?;
        for (i, nk) in ckf.nodes.iter().enumerate() {
            if let Some(kf) = &nk.keyframe {
                self.node_kf_parents[i] = Some(kf.step);
                self.node_kf_boots[i] = nk.boot_count;
            } else {
                self.node_kf_parents[i] = None;
            }
        }
        self.keyframes.push(ckf);
        Ok(())
    }

    /// Advances virtual time by `delta_ns` (or to `until_ns`, or until stop
    /// condition if both are `None`).
    pub fn advance(
        &mut self,
        delta_ns: Option<u64>,
        until_ns: Option<u64>,
        wall_timeout: Option<Duration>,
    ) -> Result<AdvanceResult> {
        let target_ns = match (delta_ns, until_ns) {
            (_, Some(u)) => Some(u),
            (Some(d), None) => Some(self.cluster.cluster_ns().saturating_add(d)),
            (None, None) => None,
        };
        let deadline = wall_timeout.map(|d| Instant::now() + d);

        // Run in keyframe-sized chunks so periodic keyframes are captured cleanly.
        let stop = loop {
            let chunk_target = match (target_ns, self.keyframes_mode) {
                (Some(t), Keyframes::Take) => Some(t.min(self.next_kf_ns)),
                (Some(t), Keyframes::Skip | Keyframes::AtExit) => Some(t),
                (None, Keyframes::Take) => Some(self.next_kf_ns),
                (None, Keyframes::Skip | Keyframes::AtExit) => None,
            };
            let out = self
                .cluster
                .run(&mut self.recorder, chunk_target, deadline)?;
            self.last_stop = out.stop;
            if out.stop != ClusterStop::Paused {
                break out.stop;
            }
            self.maybe_capture_periodic_keyframe()?;
            if let Some(t) = target_ns
                && self.cluster.cluster_ns() >= t
            {
                break ClusterStop::Paused;
            }
        };

        Ok(AdvanceResult {
            cluster_ns: self.cluster.cluster_ns(),
            cluster_step: self.cluster.cluster_step(),
            stop: format!("{stop:?}"),
            nodes: self.node_statuses(),
        })
    }

    /// Waits until `node_name` exits (or until the cluster stop condition is
    /// satisfied when `node_name` is `None`), up to `timeout_ns` virtual time.
    pub fn wait_exit(
        &mut self,
        node_name: Option<&str>,
        timeout_ns: Option<u64>,
        wall_timeout: Option<Duration>,
    ) -> Result<WaitExitResult> {
        self.wait_exit_with_deadlock(node_name, timeout_ns, wall_timeout, true)
    }

    /// Like [`ClusterSession::wait_exit`], with configurable deadlock detection.
    pub fn wait_exit_with_deadlock(
        &mut self,
        node_name: Option<&str>,
        timeout_ns: Option<u64>,
        wall_timeout: Option<Duration>,
        detect_deadlock: bool,
    ) -> Result<WaitExitResult> {
        let target_idx = match node_name {
            Some(n) => Some(self.node_index(n)?),
            None => None,
        };
        if let Some(idx) = target_idx
            && let Some(raw) = self.recorder.statuses[idx]
        {
            return Ok(WaitExitResult {
                exited: true,
                exit_code: Some(decode_exit_code(raw)),
                cluster_ns: self.cluster.cluster_ns(),
                cluster_step: self.cluster.cluster_step(),
                deadlock: None,
            });
        }

        let driver_nodes = self.driver_node_indices();
        let watched_nodes = match target_idx {
            Some(idx) => vec![idx],
            None => {
                if self.prepared.manifest.stop_when == "driver" && !driver_nodes.is_empty() {
                    driver_nodes.clone()
                } else {
                    (0..self.node_names.len()).collect()
                }
            }
        };
        let waiting_desc = match node_name {
            Some(n) => format!("waiting for node {n:?} to exit"),
            None => "waiting for cluster exit".into(),
        };
        let mut tracker = DeadlockTracker {
            enabled: detect_deadlock,
            target_nodes: watched_nodes,
            driver_nodes,
            last_progress_ns: self.cluster.cluster_ns(),
            quiescent_window_ns: DEFAULT_QUIESCENT_DEADLOCK_NS,
            waiting_desc: waiting_desc.clone(),
            detected: None,
        };

        // Pre-loop deadlock check (e.g. target node already crashed or already
        // parked on a barrier before `wait_exit` was called).
        if detect_deadlock
            && !self.cluster.has_in_flight_network()
            && !self.cluster.has_pending_faults()
        {
            let q = self.cluster.quiescent_state(None);
            let all_live_targets_idle = tracker
                .target_nodes
                .iter()
                .filter(|i| q.live_nodes.contains(i))
                .all(|&i| self.cluster.node_is_idle(i));
            if all_live_targets_idle && tracker.check_quiescent(self.cluster.cluster_ns(), &q) {
                let (kind, msg) = tracker.detected.take().expect("deadlock set");
                return Ok(WaitExitResult {
                    exited: false,
                    exit_code: None,
                    cluster_ns: self.cluster.cluster_ns(),
                    cluster_step: self.cluster.cluster_step(),
                    deadlock: Some(self.build_deadlock_info(kind, msg)),
                });
            }
        }

        let target_ns = timeout_ns.map(|d| self.cluster.cluster_ns().saturating_add(d));
        let deadline = wall_timeout.map(|d| Instant::now() + d);

        let mut stalled = false;
        let exited = loop {
            let chunk_target = match (target_ns, self.keyframes_mode) {
                (Some(t), Keyframes::Take) => Some(t.min(self.next_kf_ns)),
                (Some(t), Keyframes::Skip | Keyframes::AtExit) => Some(t),
                (None, Keyframes::Take) => Some(self.next_kf_ns),
                (None, Keyframes::Skip | Keyframes::AtExit) => None,
            };
            let start_ns = self.cluster.cluster_ns();
            let mut obs = WaitExitObserver {
                rec: &mut self.recorder,
                target_node: target_idx,
                deadlock: &mut tracker,
                last_ns: start_ns,
            };
            let out = self.cluster.run(&mut obs, chunk_target, deadline)?;
            self.last_stop = out.stop;
            if let Some(idx) = target_idx
                && self.recorder.statuses[idx].is_some()
            {
                break true;
            }
            if out.stop == ClusterStop::Completed {
                break true;
            }
            if tracker.detected.is_some() {
                break false;
            }
            if out.stop == ClusterStop::Stalled {
                stalled = true;
                break false;
            }
            if out.stop != ClusterStop::Paused {
                break false;
            }
            self.maybe_capture_periodic_keyframe()?;
            if let Some(t) = target_ns
                && self.cluster.cluster_ns() >= t
            {
                break false;
            }
        };

        let deadlock = if exited || !detect_deadlock {
            None
        } else if let Some((kind, msg)) = tracker.detected.take() {
            Some(self.build_deadlock_info(kind, msg))
        } else if stalled {
            Some(self.build_deadlock_info(
                "stalled",
                format!(
                    "deadlock {waiting_desc}: all live nodes idle with no timers, packets, or faults"
                ),
            ))
        } else {
            None
        };

        let exit_code = target_idx
            .and_then(|idx| self.recorder.statuses[idx])
            .map(decode_exit_code);
        Ok(WaitExitResult {
            exited,
            exit_code,
            cluster_ns: self.cluster.cluster_ns(),
            cluster_step: self.cluster.cluster_step(),
            deadlock,
        })
    }

    /// Applies an interactive fault right now and records it at
    /// `(cluster_ns, Some(cluster_step))` for exact standalone replay.
    fn apply_interactive_fault(&mut self, kind: FaultKind) -> Result<()> {
        let fault = ScheduledFault {
            at_ns: self.cluster.cluster_ns(),
            at_step: Some(self.cluster.cluster_step()),
            kind: kind.clone(),
        };
        self.cluster.apply_fault_now(&kind, &mut self.recorder)?;
        self.recorded_faults.push(fault);
        Ok(())
    }

    /// Partitions group `a` from group `b` (or isolates `a` from all other
    /// nodes if `b` is `None`). When `symmetric` is `false`, only `a -> b` is
    /// blocked.
    pub fn partition(
        &mut self,
        a: &[String],
        b: Option<&[String]>,
        symmetric: bool,
    ) -> Result<usize> {
        let a_idx: Vec<usize> = a
            .iter()
            .map(|n| self.node_index(n))
            .collect::<Result<_>>()?;
        let b_idx: Vec<usize> = match b {
            Some(bs) => bs
                .iter()
                .map(|n| self.node_index(n))
                .collect::<Result<_>>()?,
            None => (0..self.node_names.len())
                .filter(|i| !a_idx.contains(i))
                .collect(),
        };
        let kind = if symmetric {
            FaultKind::Partition {
                groups: vec![a_idx, b_idx],
            }
        } else {
            let mut blocked = Vec::new();
            for &x in &a_idx {
                for &y in &b_idx {
                    if x != y {
                        blocked.push((x, y));
                    }
                }
            }
            FaultKind::AsymmetricPartition { blocked }
        };
        self.apply_interactive_fault(kind)?;
        Ok(self.cluster.active_partitions().len())
    }

    /// Heals all active partitions (when `a` is `None`), or heals links between
    /// `a` and `b` (or all links touching `a` if `b` is `None`).
    pub fn heal(&mut self, a: Option<&[String]>, b: Option<&[String]>) -> Result<()> {
        let kind = match a {
            None => FaultKind::Heal,
            Some(a_names) => {
                let a_idx: Vec<usize> = a_names
                    .iter()
                    .map(|n| self.node_index(n))
                    .collect::<Result<_>>()?;
                let b_idx: Vec<usize> = match b {
                    Some(b_names) => b_names
                        .iter()
                        .map(|n| self.node_index(n))
                        .collect::<Result<_>>()?,
                    None => (0..self.node_names.len())
                        .filter(|i| !a_idx.contains(i))
                        .collect(),
                };
                let mut links = Vec::new();
                for &x in &a_idx {
                    for &y in &b_idx {
                        links.push((x, y));
                        links.push((y, x));
                    }
                }
                FaultKind::HealLinks { links }
            }
        };
        self.apply_interactive_fault(kind)
    }

    /// Dynamically updates link parameters between `from` and `to` (and
    /// optionally `to -> from` when `bidirectional` is true).
    #[allow(clippy::too_many_arguments, reason = "link configuration fields")]
    pub fn set_link(
        &mut self,
        from: &str,
        to: &str,
        latency_ns: Option<u64>,
        jitter_ns: Option<u64>,
        drop_ppm: Option<u32>,
        duplicate_ppm: Option<u32>,
        bidirectional: bool,
    ) -> Result<()> {
        let from_idx = self.node_index(from)?;
        let to_idx = self.node_index(to)?;
        self.apply_interactive_fault(FaultKind::SetLink {
            from: from_idx,
            to: to_idx,
            latency_ns,
            jitter_ns,
            drop_ppm,
            duplicate_ppm,
        })?;
        if bidirectional {
            self.apply_interactive_fault(FaultKind::SetLink {
                from: to_idx,
                to: from_idx,
                latency_ns,
                jitter_ns,
                drop_ppm,
                duplicate_ppm,
            })?;
        }
        Ok(())
    }

    /// Hard-crashes `node` immediately.
    pub fn crash(&mut self, node: &str) -> Result<u32> {
        let idx = self.node_index(node)?;
        self.apply_interactive_fault(FaultKind::Crash { node: idx })?;
        Ok(self.cluster.node_boot_count(idx))
    }

    /// Cold-reboots `node` (crashing it first if it is currently running).
    pub fn restart(&mut self, node: &str) -> Result<u32> {
        let idx = self.node_index(node)?;
        if !self.cluster.node_is_crashed(idx) {
            self.apply_interactive_fault(FaultKind::Crash { node: idx })?;
        }
        self.apply_interactive_fault(FaultKind::Restart { node: idx })?;
        // Reset exit status for the new boot so wait_exit tracks the rebooted process.
        self.recorder.statuses[idx] = None;
        Ok(self.cluster.node_boot_count(idx))
    }

    /// Returns I/O and power-loss durability statistics for `node`'s paravirtual
    /// disk (`/dev/rwd0`), or `None` if no disk is attached.
    pub fn disk_stats(&self, node: &str) -> Result<Option<rewind_vmm::disk::DiskStats>> {
        let idx = self.node_index(node)?;
        self.cluster.node_disk_stats(idx)
    }

    /// Configures deterministic disk fault injection (I/O latency/jitter,
    /// deterministic `EIO` errors, partial-flush drops on crash, and mid-sector
    /// torn writes on crash) on `node`'s virtual disk, recorded in the cluster
    /// fault timeline for bit-for-bit replay.
    pub fn set_disk_faults(&mut self, node: &str, faults: DiskFaultConfig) -> Result<()> {
        let idx = self.node_index(node)?;
        self.apply_interactive_fault(FaultKind::SetDiskFaults { node: idx, faults })
    }

    /// Delays (clogs) all packets on `from -> to` (and optionally `to -> from`)
    /// for `duration_ns` virtual time, queueing rather than dropping them.
    pub fn clog_link(
        &mut self,
        from: &str,
        to: &str,
        duration_ns: u64,
        bidirectional: bool,
    ) -> Result<u64> {
        let from_idx = self.node_index(from)?;
        let to_idx = self.node_index(to)?;
        let until_ns = self.cluster.cluster_ns().saturating_add(duration_ns);
        self.apply_interactive_fault(FaultKind::ClogLink {
            from: from_idx,
            to: to_idx,
            until_ns,
        })?;
        if bidirectional {
            self.apply_interactive_fault(FaultKind::ClogLink {
                from: to_idx,
                to: from_idx,
                until_ns,
            })?;
        }
        Ok(until_ns)
    }

    /// Immediately unclogs `from -> to` (and optionally `to -> from`).
    pub fn unclog_link(&mut self, from: &str, to: &str, bidirectional: bool) -> Result<()> {
        let from_idx = self.node_index(from)?;
        let to_idx = self.node_index(to)?;
        self.apply_interactive_fault(FaultKind::UnclogLink {
            from: from_idx,
            to: to_idx,
        })?;
        if bidirectional {
            self.apply_interactive_fault(FaultKind::UnclogLink {
                from: to_idx,
                to: from_idx,
            })?;
        }
        Ok(())
    }

    /// Delays (clogs) packets sent and/or received by `node` for `duration_ns`.
    pub fn clog_node(&mut self, node: &str, duration_ns: u64, mode: ClogMode) -> Result<u64> {
        let idx = self.node_index(node)?;
        let until_ns = self.cluster.cluster_ns().saturating_add(duration_ns);
        self.apply_interactive_fault(FaultKind::ClogNode {
            node: idx,
            until_ns,
            mode,
        })?;
        Ok(until_ns)
    }

    /// Immediately unclogs one node (or all clogs when `node` is `None`).
    pub fn unclog(&mut self, node: Option<&str>) -> Result<()> {
        match node {
            Some(n) => {
                let idx = self.node_index(n)?;
                self.apply_interactive_fault(FaultKind::UnclogNode { node: idx })
            }
            None => self.apply_interactive_fault(FaultKind::UnclogAll),
        }
    }

    /// Freezes `node`'s vCPU (models GC pauses / hypervisor stalls) while
    /// queueing inbound packets until [`ClusterSession::resume`].
    pub fn pause(&mut self, node: &str) -> Result<()> {
        let idx = self.node_index(node)?;
        self.apply_interactive_fault(FaultKind::Pause { node: idx })
    }

    /// Resumes a previously paused `node`.
    pub fn resume(&mut self, node: &str) -> Result<()> {
        let idx = self.node_index(node)?;
        self.apply_interactive_fault(FaultKind::Resume { node: idx })
    }

    /// Steps `node`'s monotonic virtual clock forward by `delta_ns` immediately.
    pub fn step_clock(&mut self, node: &str, delta_ns: u64) -> Result<()> {
        let idx = self.node_index(node)?;
        self.apply_interactive_fault(FaultKind::StepClock {
            node: idx,
            delta_ns,
        })
    }

    /// Dynamically updates `node`'s clock rate drift (`ppm`) from this point on.
    pub fn set_clock_drift(&mut self, node: &str, drift_ppm: i32) -> Result<()> {
        let idx = self.node_index(node)?;
        self.apply_interactive_fault(FaultKind::SetClockDrift {
            node: idx,
            drift_ppm,
        })
    }

    /// Enables or disables the automatic nemesis (quiet / settle phase).
    pub fn set_nemesis(&mut self, enabled: bool) -> Result<()> {
        self.apply_interactive_fault(FaultKind::SetNemesis { enabled })
    }

    /// Turns BUGGIFY on or off in every node's coverage region.
    pub fn set_buggify(&mut self, enabled: bool) -> Result<()> {
        self.apply_interactive_fault(FaultKind::SetBuggify { enabled })
    }

    /// Hit counts of every probe hit so far, read from the nodes' coverage
    /// regions.
    pub fn probes(&self) -> Result<BTreeMap<String, u64>> {
        self.cluster.probes()
    }

    /// Whether each BUGGIFY site drawn so far is active, read from the
    /// nodes' coverage regions.
    pub fn buggify_sites(&self) -> Result<BTreeMap<String, bool>> {
        self.cluster.buggify_sites()
    }

    /// Every node's coverage so far, read from its coverage region, by node
    /// name (absent for a node whose region holds nothing yet).
    pub fn coverage(&self) -> Result<BTreeMap<String, rewind_vmm::coverage::Coverage>> {
        Ok(self
            .node_names
            .iter()
            .cloned()
            .zip(self.cluster.coverage()?)
            .filter_map(|(name, cov)| cov.map(|c| (name, c)))
            .collect())
    }

    /// Sends deterministic console input bytes to `node`'s `/dev/rewind-console`
    /// device, recorded in the cluster trace for bit-for-bit replay.
    pub fn send_input(&mut self, node: &str, data: Vec<u8>) -> Result<()> {
        let idx = self.node_index(node)?;
        self.apply_interactive_fault(FaultKind::SendInput { node: idx, data })
    }

    /// Injects deterministic Linux `evdev` pointer/keyboard events into `node`'s
    /// paravirtual HID devices (`/dev/input/event0` and `/dev/input/event1`),
    /// recorded in the cluster trace for bit-for-bit replay.
    pub fn send_hid(&mut self, node: &str, events: Vec<HidEvent>) -> Result<()> {
        let idx = self.node_index(node)?;
        self.apply_interactive_fault(FaultKind::HidEvents { node: idx, events })
    }

    fn format_signal(&self, sig: ControlSignal) -> SessionSignal {
        let node = self
            .node_names
            .get(sig.node)
            .cloned()
            .unwrap_or_else(|| format!("node-{}", sig.node));
        SessionSignal {
            seq: sig.seq,
            ns: sig.ns,
            node,
            name: sig.name,
            payload: sig.payload,
            barrier: sig.barrier,
            conn_id: sig.conn_id,
        }
    }

    /// Waits until a guest calls `http://rewind/signal/<name>` or
    /// `http://rewind/barrier/<name>` matching the optional `names`, `nodes`,
    /// and `barrier` filters.
    pub fn wait_signal(
        &mut self,
        names: Option<&[String]>,
        nodes: Option<&[String]>,
        barrier: Option<bool>,
        timeout_ns: Option<u64>,
        from_start: bool,
        wall_timeout: Option<Duration>,
    ) -> Result<WaitSignalResult> {
        self.wait_signal_with_deadlock(names, nodes, barrier, timeout_ns, from_start, wall_timeout, true)
    }

    /// Like [`ClusterSession::wait_signal`], with configurable deadlock detection.
    #[allow(clippy::too_many_arguments, reason = "wait_signal filter and timeout parameters")]
    pub fn wait_signal_with_deadlock(
        &mut self,
        names: Option<&[String]>,
        nodes: Option<&[String]>,
        barrier: Option<bool>,
        timeout_ns: Option<u64>,
        from_start: bool,
        wall_timeout: Option<Duration>,
        detect_deadlock: bool,
    ) -> Result<WaitSignalResult> {
        let node_indices = match nodes {
            Some(list) if !list.is_empty() => {
                let mut out = Vec::with_capacity(list.len());
                for n in list {
                    out.push(self.node_index(n)?);
                }
                Some(out)
            }
            _ => None,
        };
        let names_filter = names.filter(|l| !l.is_empty());

        if let Some(sig) = self.recorder.try_match_signal(
            names_filter,
            node_indices.as_deref(),
            barrier,
            from_start,
        ) {
            return Ok(WaitSignalResult {
                matched: true,
                signal: Some(self.format_signal(sig)),
                cluster_ns: self.cluster.cluster_ns(),
                cluster_step: self.cluster.cluster_step(),
                deadlock: None,
                waiting_barriers: Vec::new(),
                unconsumed_signals: Vec::new(),
            });
        }

        let watched_nodes = node_indices
            .clone()
            .unwrap_or_else(|| (0..self.node_names.len()).collect());
        let wanted_desc = match names_filter {
            Some(ns) => format!("{ns:?}"),
            None => "['*']".into(),
        };
        let kind_word = match barrier {
            Some(true) => "barrier",
            Some(false) => "signal",
            None => "signal/barrier",
        };
        let waiting_desc = format!("waiting for {kind_word} {wanted_desc}");

        let mut tracker = DeadlockTracker {
            enabled: detect_deadlock,
            target_nodes: watched_nodes,
            driver_nodes: self.driver_node_indices(),
            last_progress_ns: self.cluster.cluster_ns(),
            quiescent_window_ns: DEFAULT_QUIESCENT_DEADLOCK_NS,
            waiting_desc: waiting_desc.clone(),
            detected: None,
        };

        // Pre-loop deadlock check (e.g. awaited nodes already exited, crashed,
        // or parked on non-matching barriers before `wait_signal` was called).
        if detect_deadlock
            && !self.cluster.has_in_flight_network()
            && !self.cluster.has_pending_faults()
        {
            let q = self.cluster.quiescent_state(None);
            let all_live_targets_idle = tracker
                .target_nodes
                .iter()
                .filter(|i| q.live_nodes.contains(i))
                .all(|&i| self.cluster.node_is_idle(i));
            if all_live_targets_idle && tracker.check_quiescent(self.cluster.cluster_ns(), &q) {
                let (kind, msg) = tracker.detected.take().expect("deadlock set");
                let info = self.build_deadlock_info(kind, msg);
                return Ok(WaitSignalResult {
                    matched: false,
                    signal: None,
                    cluster_ns: self.cluster.cluster_ns(),
                    cluster_step: self.cluster.cluster_step(),
                    waiting_barriers: info.waiting_barriers.clone(),
                    unconsumed_signals: info.unconsumed_signals.clone(),
                    deadlock: Some(info),
                });
            }
        }

        let target_ns = timeout_ns.map(|d| self.cluster.cluster_ns().saturating_add(d));
        let deadline = wall_timeout.map(|d| Instant::now() + d);

        let mut stalled = false;
        let matched = loop {
            let chunk_target = match (target_ns, self.keyframes_mode) {
                (Some(t), Keyframes::Take) => Some(t.min(self.next_kf_ns)),
                (Some(t), Keyframes::Skip | Keyframes::AtExit) => Some(t),
                (None, Keyframes::Take) => Some(self.next_kf_ns),
                (None, Keyframes::Skip | Keyframes::AtExit) => None,
            };
            let start_ns = self.cluster.cluster_ns();
            let mut obs = WaitSignalObserver {
                rec: &mut self.recorder,
                names: names_filter,
                nodes: node_indices.as_deref(),
                barrier,
                matched: None,
                deadlock: &mut tracker,
                last_ns: start_ns,
            };
            let out = self.cluster.run(&mut obs, chunk_target, deadline)?;
            let found = obs.matched.take();
            self.last_stop = out.stop;
            if let Some(sig) = found {
                break Some(sig);
            }
            if tracker.detected.is_some() {
                break None;
            }
            if out.stop == ClusterStop::Stalled {
                stalled = true;
                break None;
            }
            if out.stop != ClusterStop::Paused {
                break None;
            }
            self.maybe_capture_periodic_keyframe()?;
            if let Some(t) = target_ns
                && self.cluster.cluster_ns() >= t
            {
                break None;
            }
        };

        if let Some(sig) = matched {
            return Ok(WaitSignalResult {
                matched: true,
                signal: Some(self.format_signal(sig)),
                cluster_ns: self.cluster.cluster_ns(),
                cluster_step: self.cluster.cluster_step(),
                deadlock: None,
                waiting_barriers: Vec::new(),
                unconsumed_signals: Vec::new(),
            });
        }

        let deadlock = if !detect_deadlock {
            None
        } else if let Some((kind, msg)) = tracker.detected.take() {
            Some(self.build_deadlock_info(kind, msg))
        } else if stalled {
            Some(self.build_deadlock_info(
                "stalled",
                format!(
                    "deadlock {waiting_desc}: all live nodes idle with no timers, packets, or faults"
                ),
            ))
        } else {
            None
        };

        let waiting_barriers = deadlock
            .as_ref()
            .map_or_else(|| self.waiting_barriers(), |d| d.waiting_barriers.clone());
        let unconsumed_signals = deadlock
            .as_ref()
            .map_or_else(|| self.unconsumed_signals(), |d| d.unconsumed_signals.clone());

        Ok(WaitSignalResult {
            matched: false,
            signal: None,
            cluster_ns: self.cluster.cluster_ns(),
            cluster_step: self.cluster.cluster_step(),
            deadlock,
            waiting_barriers,
            unconsumed_signals,
        })
    }

    /// Waits until any zero-exit `/dev/rewind-cov` (or legacy HTTP `/probe/`)
    /// probe in `names` reaches its hit threshold, stopping on the exact
    /// cluster slice boundary so callers can inject deterministic faults aimed
    /// at that execution point.
    ///
    /// When `min_hits` is `None`:
    /// - if `from_start` is `false`, waits for the next hit (`current_hits + 1`);
    /// - if `from_start` is `true`, returns immediately if already hit (`>= 1`).
    ///
    /// When `min_hits` is `Some(k)`, waits until total hits across `nodes`
    /// (or cluster-wide when `nodes` is `None`) reach `>= k`.
    pub fn wait_probe(
        &mut self,
        names: &[String],
        nodes: Option<&[String]>,
        min_hits: Option<u64>,
        timeout_ns: Option<u64>,
        from_start: bool,
        wall_timeout: Option<Duration>,
    ) -> Result<WaitProbeResult> {
        self.wait_probe_with_deadlock(
            names,
            nodes,
            min_hits,
            timeout_ns,
            from_start,
            wall_timeout,
            true,
        )
    }

    /// Like [`ClusterSession::wait_probe`], with configurable deadlock detection.
    #[allow(
        clippy::too_many_arguments,
        reason = "wait_probe filter and timeout parameters"
    )]
    pub fn wait_probe_with_deadlock(
        &mut self,
        names: &[String],
        nodes: Option<&[String]>,
        min_hits: Option<u64>,
        timeout_ns: Option<u64>,
        from_start: bool,
        wall_timeout: Option<Duration>,
        detect_deadlock: bool,
    ) -> Result<WaitProbeResult> {
        if names.is_empty() || names.iter().any(|n| n.is_empty()) {
            bail!("wait_probe requires at least one non-empty probe name");
        }
        if min_hits == Some(0) {
            bail!("wait_probe min_hits must be >= 1");
        }
        let node_indices = match nodes {
            Some(list) if !list.is_empty() => {
                let mut out = Vec::with_capacity(list.len());
                for n in list {
                    out.push(self.node_index(n)?);
                }
                Some(out)
            }
            _ => None,
        };
        let include_legacy = node_indices.is_none();

        let (baseline_per_node, baseline_legacy) =
            self.cluster
                .probe_hits_by_node(names, node_indices.as_deref())?;
        let mut initial_totals = Vec::with_capacity(names.len());
        let mut targets = Vec::with_capacity(names.len());
        for p in 0..names.len() {
            let node_sum: u64 = baseline_per_node[p]
                .iter()
                .fold(0u64, |acc, &(_, h)| acc.saturating_add(h));
            let total = if include_legacy {
                node_sum.saturating_add(baseline_legacy[p])
            } else {
                node_sum
            };
            initial_totals.push(total);
            let target = match min_hits {
                Some(k) => k,
                None if from_start => 1,
                None => total.saturating_add(1),
            };
            targets.push(target);
        }

        if let Some(hit) = evaluate_probe_match(
            &self.node_names,
            names,
            &targets,
            &baseline_per_node,
            include_legacy,
            self.cluster.cluster_ns(),
            self.cluster.cluster_step(),
            &baseline_per_node,
            &baseline_legacy,
        ) {
            return Ok(WaitProbeResult {
                matched: true,
                probe: Some(hit),
                cluster_ns: self.cluster.cluster_ns(),
                cluster_step: self.cluster.cluster_step(),
                deadlock: None,
                waiting_barriers: Vec::new(),
                unconsumed_signals: Vec::new(),
            });
        }

        let watched_nodes = node_indices
            .clone()
            .unwrap_or_else(|| (0..self.node_names.len()).collect());
        let waiting_desc = format!("waiting for probe {names:?}");

        let mut tracker = DeadlockTracker {
            enabled: detect_deadlock,
            target_nodes: watched_nodes,
            driver_nodes: self.driver_node_indices(),
            last_progress_ns: self.cluster.cluster_ns(),
            quiescent_window_ns: DEFAULT_QUIESCENT_DEADLOCK_NS,
            waiting_desc: waiting_desc.clone(),
            detected: None,
        };

        if detect_deadlock
            && !self.cluster.has_in_flight_network()
            && !self.cluster.has_pending_faults()
        {
            let q = self.cluster.quiescent_state(None);
            let all_live_targets_idle = tracker
                .target_nodes
                .iter()
                .filter(|i| q.live_nodes.contains(i))
                .all(|&i| self.cluster.node_is_idle(i));
            if all_live_targets_idle && tracker.check_quiescent(self.cluster.cluster_ns(), &q) {
                let (kind, msg) = tracker.detected.take().expect("deadlock set");
                let info = self.build_deadlock_info(kind, msg);
                return Ok(WaitProbeResult {
                    matched: false,
                    probe: None,
                    cluster_ns: self.cluster.cluster_ns(),
                    cluster_step: self.cluster.cluster_step(),
                    waiting_barriers: info.waiting_barriers.clone(),
                    unconsumed_signals: info.unconsumed_signals.clone(),
                    deadlock: Some(info),
                });
            }
        }

        let target_ns = timeout_ns.map(|d| self.cluster.cluster_ns().saturating_add(d));
        let deadline = wall_timeout.map(|d| Instant::now() + d);

        let mut stalled = false;
        let mut last_totals = initial_totals;
        let matched = loop {
            let chunk_target = match (target_ns, self.keyframes_mode) {
                (Some(t), Keyframes::Take) => Some(t.min(self.next_kf_ns)),
                (Some(t), Keyframes::Skip | Keyframes::AtExit) => Some(t),
                (None, Keyframes::Take) => Some(self.next_kf_ns),
                (None, Keyframes::Skip | Keyframes::AtExit) => None,
            };
            let start_ns = self.cluster.cluster_ns();
            let mut obs = WaitProbeObserver {
                rec: &mut self.recorder,
                node_names: &self.node_names,
                names,
                nodes: node_indices.as_deref(),
                include_legacy,
                targets: &targets,
                baseline_per_node: &baseline_per_node,
                last_totals,
                matched: None,
                deadlock: &mut tracker,
                last_ns: start_ns,
            };
            let out = self.cluster.run(&mut obs, chunk_target, deadline)?;
            let found = obs.matched.take();
            last_totals = obs.last_totals;
            self.last_stop = out.stop;
            if let Some(hit) = found {
                break Some(hit);
            }
            if tracker.detected.is_some() {
                break None;
            }
            if out.stop == ClusterStop::Stalled {
                stalled = true;
                break None;
            }
            if out.stop != ClusterStop::Paused {
                break None;
            }
            self.maybe_capture_periodic_keyframe()?;
            if let Some(t) = target_ns
                && self.cluster.cluster_ns() >= t
            {
                break None;
            }
        };

        if let Some(hit) = matched {
            return Ok(WaitProbeResult {
                matched: true,
                probe: Some(hit),
                cluster_ns: self.cluster.cluster_ns(),
                cluster_step: self.cluster.cluster_step(),
                deadlock: None,
                waiting_barriers: Vec::new(),
                unconsumed_signals: Vec::new(),
            });
        }

        let deadlock = if !detect_deadlock {
            None
        } else if let Some((kind, msg)) = tracker.detected.take() {
            Some(self.build_deadlock_info(kind, msg))
        } else if stalled {
            Some(self.build_deadlock_info(
                "stalled",
                format!(
                    "deadlock {waiting_desc}: all live nodes idle with no timers, packets, or faults"
                ),
            ))
        } else {
            None
        };

        let waiting_barriers = deadlock
            .as_ref()
            .map_or_else(|| self.waiting_barriers(), |d| d.waiting_barriers.clone());
        let unconsumed_signals = deadlock
            .as_ref()
            .map_or_else(|| self.unconsumed_signals(), |d| d.unconsumed_signals.clone());

        Ok(WaitProbeResult {
            matched: false,
            probe: None,
            cluster_ns: self.cluster.cluster_ns(),
            cluster_step: self.cluster.cluster_step(),
            deadlock,
            waiting_barriers,
            unconsumed_signals,
        })
    }

    /// Releases waiting guest HTTP connections blocked on `http://rewind/barrier/<name>`
    /// (all nodes when `node` is `None`, or one specific node), returning the
    /// number of released connections. Recorded as a deterministic cluster fault
    /// so standalone replay reproduces the exact HTTP response.
    pub fn release_barrier(
        &mut self,
        name: &str,
        node: Option<&str>,
        status: u16,
        content_type: Option<String>,
        body: Vec<u8>,
    ) -> Result<usize> {
        let node_idx = match node {
            Some(n) => Some(self.node_index(n)?),
            None => None,
        };
        self.apply_interactive_fault(FaultKind::ControlRelease {
            name: name.to_string(),
            node: node_idx,
            status,
            content_type,
            body,
        })?;
        Ok(self.cluster.last_control_released())
    }

    /// Lists recorded `http://rewind` guest signals with `seq > since_seq`.
    pub fn signals(&self, since_seq: u64) -> Vec<SessionSignal> {
        self.recorder
            .signals
            .iter()
            .filter(|s| s.seq > since_seq)
            .cloned()
            .map(|s| self.format_signal(s))
            .collect()
    }

    /// Reads captured lines for `node` on `stream` starting at `since`.
    pub fn logs(&self, node: &str, stream: LogStream, since: usize) -> Result<(Vec<String>, usize)> {
        let idx = self.node_index(node)?;
        let all = self.recorder.buffers[idx].lines(stream);
        let total = all.len();
        let slice = if since < total {
            all[since..].to_vec()
        } else {
            Vec::new()
        };
        Ok((slice, total))
    }

    /// Reads recorded network/fault events starting at `since`.
    pub fn net_events(&self, since: usize) -> (Vec<NetEvent>, usize) {
        let total = self.recorder.net_events.len();
        let slice = if since < total {
            self.recorder.net_events[since..].to_vec()
        } else {
            Vec::new()
        };
        (slice, total)
    }

    /// Reads a node's live paravirtual framebuffer directly from guest RAM
    /// (zero perturbation) and writes it to `out_path` (`.png`, `.bmp`, `.ppm`,
    /// `.raw`/`.bgr0`, `.jpg`, `.webp`).
    pub fn screenshot(
        &mut self,
        node: &str,
        out_path: &Path,
        timestamp_overlay: bool,
        input_overlay: bool,
    ) -> Result<ScreenshotResult> {
        let idx = self.node_index(node)?;
        let Some((info, pixels)) = self.cluster.read_node_framebuffer(idx)? else {
            bail!(
                "node {node:?} was started without display=true (no paravirtual framebuffer)"
            );
        };
        let mut scratch = Vec::new();
        pack_bgr0_frame(info.width, info.height, info.stride, &pixels, &mut scratch);
        let non_blank = scratch.iter().any(|&b| b != 0);
        let now_ns = self.cluster.cluster_ns();
        if input_overlay {
            let mut overlay =
                crate::video_overlay::HidOverlay::from_faults(&self.recorded_faults, idx);
            overlay.draw(&mut scratch, info.width, info.height, now_ns);
        }
        if timestamp_overlay {
            crate::video_overlay::draw_timestamp_hud(&mut scratch, info.width, info.height, now_ns);
        }
        write_bgr0_image(out_path, info.width, info.height, &scratch)?;
        Ok(ScreenshotResult {
            path: out_path.display().to_string(),
            width: info.width,
            height: info.height,
            cluster_ns: now_ns,
            cluster_step: self.cluster.cluster_step(),
            non_blank,
        })
    }

    /// Reads raw file bytes from a live node's filesystem via a non-destructive
    /// VM clone (zero perturbation to the live simulation!).
    pub(crate) fn cat_inspection(
        &mut self,
        node: &str,
        path: &str,
        pid: Option<u32>,
    ) -> Result<Inspection> {
        let idx = self.node_index(node)?;
        let (mut cloned, step) = self
            .cluster
            .clone_node_machine(idx, &self.recorder.node_records[idx])?;
        cat_on_machine(&mut cloned, step, pid, path)
    }

    /// Reads a file from a live node's filesystem via a non-destructive VM
    /// clone (zero perturbation to the live simulation!).
    pub fn cat(&mut self, node: &str, path: &str, pid: Option<u32>) -> Result<CatResult> {
        cat_result_from_inspection(self.cat_inspection(node, path, pid)?)
    }

    /// Lists a directory inside a live node's filesystem via a non-destructive
    /// VM clone (zero perturbation to the live simulation!).
    pub fn files(&mut self, node: &str, path: &str, pid: Option<u32>) -> Result<FilesResult> {
        let idx = self.node_index(node)?;
        let (mut cloned, step) = self
            .cluster
            .clone_node_machine(idx, &self.recorder.node_records[idx])?;
        files_result_from_inspection(path, list_on_machine(&mut cloned, step, pid, path)?)
    }

    fn capture_branch_state(&self) -> SessionBranchState {
        SessionBranchState {
            keyframes: self.keyframes.clone(),
            node_encoders: self.cluster.node_encoders(),
            node_kf_parents: self.node_kf_parents.clone(),
            node_kf_boots: self.node_kf_boots.clone(),
            next_kf_ns: self.next_kf_ns,
            recorded_faults: self.recorded_faults.clone(),
            node_records: self.recorder.node_records.clone(),
            net_events: self.recorder.net_events.clone(),
            statuses: self.recorder.statuses.clone(),
            buffers: self.recorder.buffers.clone(),
            signals: self.recorder.signals.clone(),
            consumed_signals: self.recorder.consumed_signals.clone(),
            last_stop: self.last_stop,
            cluster_ns: self.cluster.cluster_ns(),
            cluster_step: self.cluster.cluster_step(),
        }
    }

    fn apply_branch_state(&mut self, branch: SessionBranchState) {
        self.recorder.init_marks = SessionRecorder::rebuild_init_marks(&branch.node_records);
        self.recorder.node_records = branch.node_records;
        self.recorder.net_events = branch.net_events;
        self.recorder.statuses = branch.statuses;
        self.recorder.buffers = branch.buffers;
        self.recorder.signals = branch.signals;
        self.recorder.consumed_signals = branch.consumed_signals;
        self.recorded_faults = branch.recorded_faults;
        self.keyframes = branch.keyframes;
        self.node_kf_parents = branch.node_kf_parents;
        self.node_kf_boots = branch.node_kf_boots;
        self.next_kf_ns = branch.next_kf_ns;
        self.last_stop = branch.last_stop;
    }

    /// Captures a named whole-cluster snapshot (VMs + switch + recorded faults
    /// + log buffers) that can be restored later to branch timelines.
    pub fn snapshot(&mut self, name: Option<String>) -> Result<(String, u64, u64)> {
        let (label, snap) = self.capture_session_snapshot(name)?;
        let ns = snap.branch.cluster_ns;
        let step = snap.branch.cluster_step;
        self.snapshots.insert(label.clone(), snap);
        Ok((label, ns, step))
    }

    fn capture_session_snapshot(&mut self, name: Option<String>) -> Result<(String, SessionSnapshot)> {
        self.capture_keyframe_now()?;
        let label = name.unwrap_or_else(|| {
            let id = self.next_snap_id;
            self.next_snap_id += 1;
            format!("snap-{id}")
        });
        let snap = SessionSnapshot {
            branch: self.capture_branch_state(),
        };
        Ok((label, snap))
    }

    /// Exports a named (or newly captured) whole-cluster snapshot to `path` so
    /// independent parallel worker processes can start directly from it via
    /// [`ClusterSession::start_from_snapshot`]. Guest RAM pages remain
    /// deduplicated in `home.store()`; only compact metadata & trace prefixes
    /// are written to `path`.
    pub fn save_snapshot(
        &mut self,
        name: Option<String>,
        path: &Path,
    ) -> Result<(String, u64, u64)> {
        // Reject non-file targets (such as existing directories) BEFORE
        // capturing a new snapshot, creating directories, or writing any GC
        // root marker (#1157, #1210).
        if let Ok(meta) = fs::symlink_metadata(path) {
            let ft = meta.file_type();
            if !ft.is_file() && !ft.is_symlink() {
                bail!(
                    "snapshot destination {} is not a regular file",
                    path.display()
                );
            }
        }
        // Stage any newly captured snapshot locally and only publish its label
        // into `self.snapshots` after export succeeds (#1210).
        let (label, staged_new) = match name {
            Some(ref existing) if self.snapshots.contains_key(existing) => (existing.clone(), None),
            other => {
                let (lbl, snap) = self.capture_session_snapshot(other)?;
                (lbl, Some(snap))
            }
        };
        if let Some(store) = self.store.as_ref() {
            store.sync()?;
        }
        let snap = match staged_new.as_ref() {
            Some(s) => s,
            None => self
                .snapshots
                .get(&label)
                .with_context(|| format!("unknown cluster snapshot {label:?}"))?,
        };
        let b = &snap.branch;
        let cluster_ns = b.cluster_ns;
        let cluster_step = b.cluster_step;
        let saved = SavedClusterSnapshot {
            manifest_json: serde_json::to_string(&self.prepared.manifest)?,
            keyframes: b.keyframes.clone(),
            node_encoders: b.node_encoders.clone(),
            node_kf_parents: b.node_kf_parents.clone(),
            node_kf_boots: b.node_kf_boots.clone(),
            next_kf_ns: b.next_kf_ns,
            recorded_faults_json: serde_json::to_string(&b.recorded_faults)?,
            node_records: b.node_records.clone(),
            net_events_json: serde_json::to_string(&b.net_events)?,
            statuses: b.statuses.clone(),
            buffers: b.buffers.clone(),
            signals: b.signals.clone(),
            consumed_signals: b.consumed_signals.clone(),
            cluster_ns,
            cluster_step,
        };
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            create_dir_all_and_sync(parent)?;
        }
        let encoded = encode_saved_snapshot(&saved)?;
        // Register and durably fsync the GC root marker BEFORE publishing the
        // final snapshot file so neither a crash nor a concurrent writer can
        // leave an unregistered snapshot on disk (#1013, #1066, #1136, #1137).
        let _ = register_snapshot_root(&self.home, path, false)?;
        crate::image::write_atomic(path, &encoded)?;
        sync_parent_dir(path)?;
        if let Some(new_snap) = staged_new {
            self.snapshots.insert(label.clone(), new_snap);
        }
        Ok((label, cluster_ns, cluster_step))
    }

    /// Rewinds the entire live cluster back to a previously captured named
    /// snapshot, ready to explore an alternate timeline.
    pub fn restore(&mut self, name: &str) -> Result<(u64, u64)> {
        let snap = self
            .snapshots
            .get(name)
            .with_context(|| format!("unknown cluster snapshot {name:?}"))?
            .clone();
        let store = self
            .store
            .as_ref()
            .context("page store is not open for snapshot restore")?;

        // Roll back the live cluster in place (rewriting only pages dirtied
        // since the snapshot on nodes whose boot_count matches) BEFORE
        // replacing the session recorder.
        let pages = ReadPages(store);
        let _stats = self.cluster.restore_in_place(
            &snap.branch.keyframes,
            &pages,
            &snap.branch.node_records,
        )?;
        self.cluster.set_node_encoders(&snap.branch.node_encoders);

        let ns = snap.branch.cluster_ns;
        let step = snap.branch.cluster_step;
        // Commit the rewound session state only after restore succeeded.
        self.apply_branch_state(snap.branch);
        // Restoring a snapshot resets every machine's checkpoint tree; drop
        // pre-restore named checkpoint handles so rewind returns a recoverable
        // error instead of targeting an invalidated tree (#1163).
        self.checkpoints.clear();
        Ok((ns, step))
    }

    /// Captures a fast, zero-disk in-RAM checkpoint of the entire live cluster
    /// (vCPUs, dirty-tracked RAM pages, CoW disks, switch state, and session
    /// recorder) for sub-millisecond [`ClusterSession::rewind`] branching.
    pub fn checkpoint(&mut self, name: Option<String>) -> Result<(String, u64, u64)> {
        let cp_id = self.cluster.checkpoint()?;
        let label = name.unwrap_or_else(|| {
            let id = self.next_cp_id;
            self.next_cp_id += 1;
            format!("cp-{id}")
        });
        let branch = self.capture_branch_state();
        let ns = branch.cluster_ns;
        let step = branch.cluster_step;
        self.checkpoints
            .insert(label.clone(), SessionCheckpoint { id: cp_id, branch });
        Ok((label, ns, step))
    }

    /// Rewinds the live cluster in place back to a named in-RAM checkpoint
    /// created by [`ClusterSession::checkpoint`], optionally applying fresh
    /// [`BranchConfig`] perturbations (RNG seed, preemption schedule, nemesis,
    /// buggify, link overrides, and disk faults).
    pub fn rewind(&mut self, name: &str, branch: Option<&BranchConfig>) -> Result<(u64, u64, usize)> {
        let cp = self
            .checkpoints
            .get(name)
            .with_context(|| format!("unknown cluster checkpoint {name:?}"))?
            .clone();
        struct BranchNetCollector(Vec<NetEvent>);
        impl ClusterObserver for BranchNetCollector {
            fn net_event(&mut self, event: &NetEvent) {
                self.0.push(event.clone());
            }
        }
        let mut branch_events = BranchNetCollector(Vec::new());
        let stats = match branch {
            Some(b) => self
                .cluster
                .rewind_with_branch_observed(cp.id, b, &mut branch_events)?,
            None => self.cluster.rewind(cp.id)?,
        };
        self.cluster.set_node_encoders(&cp.branch.node_encoders);
        let pre_ns = cp.branch.cluster_ns;
        let pre_step = cp.branch.cluster_step;
        self.apply_branch_state(cp.branch);
        if let Some(b) = branch {
            self.recorder.net_events.extend(branch_events.0);
            self.recorded_faults.push(ScheduledFault {
                at_ns: pre_ns,
                at_step: Some(pre_step),
                kind: FaultKind::ApplyBranch {
                    branch: Box::new(b.clone()),
                },
            });
        }
        Ok((
            self.cluster.cluster_ns(),
            self.cluster.cluster_step(),
            stats.pages_rewritten,
        ))
    }

    /// Finalizes the session on disk as a standalone, bit-for-bit replayable
    /// [`ClusterRun`].
    pub fn finish(
        &mut self,
        verdict_override: Option<bool>,
        failure_reason: Option<String>,
    ) -> Result<ClusterRun> {
        self.finish_if(verdict_override, failure_reason, |_, _| true)?
            .ok_or_else(|| anyhow::anyhow!("unconditional finish skipped publication"))
    }

    /// Evaluates the session's final verdict and stop reason in memory and
    /// publishes the recording to disk only when `should_publish` returns
    /// `true`. When `should_publish` returns `false`, no files are written or
    /// removed under `home.clusters()`.
    pub fn finish_if(
        &mut self,
        verdict_override: Option<bool>,
        failure_reason: Option<String>,
        should_publish: impl FnOnce(&ClusterVerdict, ClusterStop) -> bool,
    ) -> Result<Option<ClusterRun>> {
        if self.finished {
            bail!("cluster session is already finished");
        }

        if self.keyframes_mode == Keyframes::Take {
            self.capture_keyframe_now()?;
        }
        if let Some(store) = self.store.as_ref() {
            store.sync()?;
        }

        let final_ns = self.cluster.cluster_ns();
        let final_step = self.cluster.cluster_step();
        let wall_ms = self.started.elapsed().as_millis() as u64;

        // Fold all recorded interactive faults & barriers into network_json so
        // `rewind cluster replay` reproduces the exact session standalone.
        let mut net_cfg: NetSwitchConfig =
            serde_json::from_value(self.prepared.manifest.network_json.clone())?;
        net_cfg.faults.extend(self.recorded_faults.clone());
        net_cfg
            .faults
            .sort_by_key(|f| (f.at_ns, f.at_step.unwrap_or(0)));
        let network_json = serde_json::to_value(&net_cfg)?;

        let stop_when = parse_stop_when(Some(&self.prepared.manifest.stop_when), false)?;
        let id = compute_cluster_id(
            &self.prepared.manifest.nodes,
            &network_json,
            stop_when,
            Some(final_ns),
            self.prepared.manifest.slice_ns,
        );

        let dir = self.home.clusters().join(id.as_str());

        // Compute per-node verdicts and cluster verdict purely in memory first,
        // so exploration trials matching the baseline verdict can skip writing
        // trace/network/manifest files to disk completely.
        let outcome = self.cluster.current_outcome(self.last_stop);
        let mut node_results = Vec::with_capacity(self.node_names.len());
        let mut failure_reasons = Vec::new();

        for (idx, nm) in self.prepared.manifest.nodes.iter().enumerate() {
            let trace = Trace::decode(&self.recorder.node_records[idx])?;
            let no = &outcome.nodes[idx];
            let status = self.recorder.statuses[idx];
            let role = parse_role(Some(&nm.role))?;
            let node_verdict = judge_cluster_node(
                role,
                stop_when,
                outcome.stop,
                status,
                no.crashed,
                &trace,
            );
            if let Verdict::Failed { reasons } = &node_verdict {
                for r in reasons {
                    failure_reasons.push(format!("node {}: {}", nm.name, format_reason(r)));
                }
            }
            node_results.push(ClusterNodeResult {
                name: nm.name.clone(),
                role: nm.role.clone(),
                steps: no.steps,
                local_ns: no.local_ns,
                boot_count: no.boot_count,
                status,
                verdict: node_verdict,
            });
        }
        crate::cluster::append_cluster_stop_failure(outcome.stop, stop_when, &mut failure_reasons);

        let verdict = match verdict_override {
            Some(true) => ClusterVerdict::Passed,
            Some(false) => {
                if let Some(reason) = failure_reason {
                    failure_reasons.insert(0, reason);
                } else if failure_reasons.is_empty() {
                    failure_reasons.push("marked failed by controller script".into());
                }
                ClusterVerdict::Failed {
                    reasons: failure_reasons,
                }
            }
            None => {
                if let Some(reason) = failure_reason {
                    failure_reasons.push(reason);
                }
                if failure_reasons.is_empty() {
                    ClusterVerdict::Passed
                } else {
                    ClusterVerdict::Failed {
                        reasons: failure_reasons,
                    }
                }
            }
        };

        if !should_publish(&verdict, outcome.stop) {
            self.finished = true;
            return Ok(None);
        }

        let skip_disk = self.keyframes_mode == Keyframes::Skip
            && match std::env::var("REWIND_SKIP_RECORD_IF_PASSED").as_deref() {
                Ok("all" | "*") => true,
                Ok("1" | "true") => verdict.passed(),
                Ok("0" | "false") => !verdict.passed(),
                _ => false,
            };

        struct StageDirGuard(Option<PathBuf>);
        impl Drop for StageDirGuard {
            fn drop(&mut self) {
                if let Some(p) = self.0.take() {
                    let _ = fs::remove_dir_all(p);
                }
            }
        }
        let mut stage_guard = StageDirGuard(None);
        let trace_hash = if skip_disk {
            None
        } else {
            let stage_dir = alloc_cluster_stage_dir(&self.home, id.as_str())?;
            stage_guard.0 = Some(stage_dir.clone());

            // Write per-node trace.bin files and binary network.bin into the
            // isolated staging directory before publishing atomically.
            for (idx, name) in self.node_names.iter().enumerate() {
                let ndir = stage_dir.join(CLUSTER_NODES_DIR).join(name);
                fs::create_dir_all(&ndir)?;
                let mut writer = TraceWriter::new(File::create(
                    ndir.join(rewind_trace::manifest::TRACE),
                )?);
                for (step, rec) in &self.recorder.node_records[idx] {
                    writer.record(*step, rec)?;
                }
                writer.finish()?;
            }
            {
                let mut net_log =
                    NetLogWriter::new(File::create(stage_dir.join(CLUSTER_NETWORK_LOG))?);
                for ev in &self.recorder.net_events {
                    net_log.record(ev)?;
                }
                net_log.finish()?;
            }
            if self.keyframes_mode == Keyframes::Take {
                let mut pinned_faults: Vec<&ScheduledFault> = net_cfg
                    .faults
                    .iter()
                    .filter(|f| f.at_step.is_some())
                    .collect();
                pinned_faults.sort_by_key(|f| (f.at_step.unwrap_or(0), f.at_ns));

                for ckf in &self.keyframes {
                    // `next_timed_fault_idx` was already tracked live on the switch.
                    // Advance `next_pinned_fault_idx` to the count of interactive
                    // faults whose `at_step < ckf.cluster_step` (each `apply_fault_now`
                    // records `at_step = S` and immediately bumps `cluster_step` to
                    // `S + 1`, so strictly `<` is exact even for snapshot -> fault ->
                    // snapshot sequences). Also sync `switch_config.faults` with the
                    // full folded fault schedule so historical keyframe restores
                    // fire interactive faults recorded after the keyframe.
                    let mut out_ckf = ckf.clone();
                    out_ckf.switch.next_pinned_fault_idx = pinned_faults
                        .iter()
                        .take_while(|f| f.at_step.is_some_and(|s| s < out_ckf.cluster_step))
                        .count();
                    let mut sc = out_ckf
                        .switch_config
                        .clone()
                        .unwrap_or_else(|| net_cfg.clone());
                    sc.faults = net_cfg.faults.clone();
                    out_ckf.switch_config = Some(sc);
                    save_cluster_keyframe(&stage_dir, &out_ckf)?;
                }
            }

            // Compute combined trace hash and write per-node manifests.
            let mut hasher = blake3::Hasher::new();
            hasher.update(&fs::read(stage_dir.join(CLUSTER_NETWORK_LOG))?);

            for (idx, nm) in self.prepared.manifest.nodes.iter().enumerate() {
                let ndir = stage_dir.join(CLUSTER_NODES_DIR).join(&nm.name);
                let trace_bytes = fs::read(ndir.join(rewind_trace::manifest::TRACE))?;
                hasher.update(&trace_bytes);
                let node_trace_hash = blake3::hash(&trace_bytes).to_hex().to_string();

                let no = &outcome.nodes[idx];
                let status = self.recorder.statuses[idx];
                let node_verdict = node_results[idx].verdict.clone();

                let node_manifest = Manifest {
                    version: MANIFEST_VERSION,
                    id: nm.spec.id(),
                    name: format!("{}/{}", self.prepared.manifest.name, nm.name),
                    created: self.prepared.manifest.created,
                    source: Source::Image {
                        root: nm
                            .spec
                            .image
                            .as_ref()
                            .map_or_else(|| "initramfs".into(), |p| p.display().to_string()),
                    },
                    spec: nm.spec.clone(),
                    parent: None,
                    shared_keyframes: None,
                    outcome: Some(RunOutcome {
                        stop: TraceStop::PoweredOff,
                        step: no.steps,
                        virtual_ns: no.local_ns,
                        wall_ms,
                        status,
                    }),
                    verdict: node_verdict,
                    trace_hash: Some(node_trace_hash),
                    first_difference: None,
                    recorded_by: crate::VERSION.to_string(),
                };
                crate::image::write_atomic(
                    &ndir.join(MANIFEST),
                    &serde_json::to_vec_pretty(&node_manifest)?,
                )?;
            }

            Some(hasher.finalize().to_hex().to_string())
        };

        let mut manifest = self.prepared.manifest.clone();
        manifest.id = id.clone();
        manifest.max_virtual_ns = Some(final_ns);
        manifest.stop_at_step = Some(final_step);
        manifest.network_json = network_json;
        manifest.outcome = Some(ClusterRunOutcome {
            stop: format!("{:?}", outcome.stop),
            cluster_ns: final_ns,
            cluster_step: final_step,
            wall_ms,
            nodes: node_results,
            tx_frames: outcome.net_stats.tx_frames,
            delivered_frames: outcome.net_stats.delivered_frames,
            dropped_frames: outcome.net_stats.dropped_frames,
            duplicated_frames: outcome.net_stats.duplicated_frames,
            partitions: outcome.net_stats.partitions,
            crashes: outcome.net_stats.crashes,
            restarts: outcome.net_stats.restarts,
        });
        manifest.verdict = verdict;
        manifest.trace_hash = trace_hash;
        manifest.probes = self.cluster.probes()?;
        manifest.buggify_sites = self.cluster.buggify_sites()?;

        if !skip_disk
            && let Some(stage_dir) = stage_guard.0.take()
        {
            let write_res = crate::image::write_atomic(
                &stage_dir.join(CLUSTER_MANIFEST),
                &serde_json::to_vec_pretty(&manifest)?,
            );
            if let Err(e) = write_res {
                let _ = fs::remove_dir_all(&stage_dir);
                return Err(e);
            }
            if let Err(e) = publish_staged_cluster_dir(&self.home, id.as_str(), &stage_dir, &dir) {
                let _ = fs::remove_dir_all(&stage_dir);
                return Err(e);
            }
        }
        self.finished = true;

        // If launched by `rewind cluster check -- <script>`, report the
        // recorded run ID and verdict back to the check coordinator.
        if let Ok(result_file) = std::env::var("REWIND_RESULT_FILE")
            && !result_file.is_empty()
        {
            let report = serde_json::json!({
                "id": manifest.id.as_str(),
                "passed": manifest.verdict.passed(),
                "cluster_ns": final_ns,
                "recorded": !skip_disk,
                "tx_frames": outcome.net_stats.tx_frames,
                "dropped_frames": outcome.net_stats.dropped_frames,
            });
            let _ = crate::image::write_atomic(
                &PathBuf::from(result_file),
                &serde_json::to_vec(&report)?,
            );
        }

        Ok(Some(ClusterRun { dir, manifest }))
    }
}

pub(crate) fn cat_result_from_inspection(insp: Inspection) -> Result<CatResult> {
    use base64::Engine;
    match insp {
        Inspection::Contents(bytes) => {
            let text = String::from_utf8(bytes.clone()).ok();
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            Ok(CatResult {
                found: true,
                content: text,
                content_base64: Some(b64),
                error: None,
            })
        }
        Inspection::NotFound(msg) | Inspection::Failed(msg) => Ok(CatResult {
            found: false,
            content: None,
            content_base64: None,
            error: Some(msg),
        }),
    }
}

pub(crate) fn files_result_from_inspection(path: &str, insp: Inspection) -> Result<FilesResult> {
    match insp {
        Inspection::Contents(bytes) => {
            let Some(listing) = Listing::parse(&bytes) else {
                bail!("VM returned malformed directory listing for {path}");
            };
            let entries = listing
                .entries
                .into_iter()
                .map(|e| FileEntry {
                    path: e.path,
                    kind: format!("{:?}", e.kind).to_lowercase(),
                    mode: e.mode,
                    size: e.size,
                    target: e.target,
                })
                .collect();
            Ok(FilesResult {
                found: true,
                entries,
                error: None,
            })
        }
        Inspection::NotFound(msg) | Inspection::Failed(msg) => Ok(FilesResult {
            found: false,
            entries: Vec::new(),
            error: Some(msg),
        }),
    }
}

/// Resolves the absolute path for `path` and writes an atomic BLAKE3-named GC
/// root marker under `home.snapshot_roots()` storing exact raw `OsStr` bytes.
///
/// When `follow_leaf_symlink` is `false` (for `save_snapshot`, where
/// `write_atomic` replaces `path` itself via rename), only the parent directory
/// is canonicalized so saving over a symlink registers the symlink path rather
/// than its old target (#1066). Returns `(root_file_path, created_new)`.
fn register_snapshot_root(
    home: &Home,
    path: &Path,
    follow_leaf_symlink: bool,
) -> Result<(PathBuf, bool)> {
    use std::os::unix::ffi::OsStrExt;

    let canonical = if follow_leaf_symlink {
        fs::canonicalize(path).unwrap_or_else(|_| resolve_parent_only(path))
    } else {
        resolve_parent_only(path)
    };
    let roots_dir = home.snapshot_roots();
    create_dir_all_and_sync(&roots_dir)?;
    let path_bytes = canonical.as_os_str().as_bytes();
    let root_file = roots_dir.join(format!("{}.root", blake3::hash(path_bytes).to_hex()));
    let existed = root_file.exists();
    crate::image::write_atomic(&root_file, path_bytes)?;
    sync_parent_dir(&root_file)?;
    Ok((root_file, !existed))
}

/// Creates `dir` and any missing parent directories, then fsyncs every newly
/// created directory entry in its parent so newly created directory chains are
/// durable across sudden host power loss (#1166).
fn create_dir_all_and_sync(dir: &Path) -> Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()?.join(dir)
    };
    let mut missing = Vec::new();
    let mut cur = abs.as_path();
    while !cur.exists() {
        missing.push(cur.to_path_buf());
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent == cur {
            break;
        }
        cur = parent;
    }
    if missing.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(&abs)?;
    for created in missing.iter().rev() {
        sync_parent_dir(created)?;
    }
    let f = File::open(&abs)
        .with_context(|| format!("opening directory {} for sync", abs.display()))?;
    f.sync_all()
        .with_context(|| format!("syncing directory {}", abs.display()))?;
    Ok(())
}

fn sync_parent_dir(path: &Path) -> Result<()> {
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let f = File::open(dir).with_context(|| format!("opening directory {} for sync", dir.display()))?;
    f.sync_all()
        .with_context(|| format!("syncing directory {}", dir.display()))
}

fn resolve_parent_only(path: &Path) -> PathBuf {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
        }
        _ => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    match path.file_name() {
        Some(name) => parent.join(name),
        None => path.to_path_buf(),
    }
}

fn decode_exit_code(raw: i32) -> i32 {
    match rewind_trace::ending::ExitStatus::from_wait(raw) {
        rewind_trace::ending::ExitStatus::Code(c) => c as i32,
        rewind_trace::ending::ExitStatus::Signal { signo, .. } => 128 + signo as i32,
    }
}

fn cluster_staging_root(home: &Home) -> PathBuf {
    home.clusters().join(".staging")
}

fn alloc_cluster_stage_dir(home: &Home, id: &str) -> Result<PathBuf> {
    static STAGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let staging_root = cluster_staging_root(home);
    fs::create_dir_all(&staging_root)?;
    let pid = std::process::id();
    loop {
        let seq = STAGE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stage = staging_root.join(format!("{id}.{pid}.{seq}"));
        match fs::create_dir(&stage) {
            Ok(()) => return Ok(stage),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

fn is_dir_exists_err(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::DirectoryNotEmpty
    ) || matches!(err.raw_os_error(), Some(libc::EEXIST | libc::ENOTEMPTY))
}

fn cluster_id_lock_path(home: &Home, id: &str) -> PathBuf {
    cluster_staging_root(home).join(format!("{id}.lock"))
}

/// Acquires a shared cross-process read lease for cluster `id` so concurrent
/// `publish_staged_cluster_dir` replacements wait until in-flight readers
/// (`replay`, `seek_node`, `export_pcap`) finish reading the generation they
/// opened. Returns `Ok(None)` on read-only homes where no publisher can write.
pub(crate) fn lock_cluster_read(home: &Home, id: &str) -> Result<Option<File>> {
    let staging_root = cluster_staging_root(home);
    if let Err(e) = fs::create_dir_all(&staging_root) {
        if matches!(
            e.kind(),
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
        ) {
            return Ok(None);
        }
        return Err(e.into());
    }
    let lock_path = cluster_id_lock_path(home, id);
    let file = match fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
    {
        Ok(f) => f,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            return Ok(None);
        }
        Err(e) => {
            return Err(e)
                .with_context(|| format!("opening cluster read lock {}", lock_path.display()));
        }
    };
    file.lock_shared()
        .with_context(|| format!("acquiring shared cluster read lock {}", lock_path.display()))?;
    Ok(Some(file))
}

fn open_cluster_lock_file(home: &Home, id: &str) -> Result<(PathBuf, File)> {
    let staging_root = cluster_staging_root(home);
    fs::create_dir_all(&staging_root)?;
    let lock_path = cluster_id_lock_path(home, id);
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("opening cluster lock {}", lock_path.display()))?;
    Ok((lock_path, file))
}

/// Acquires a blocking exclusive cross-process lease for cluster `id`, used by
/// `ClusterRun::record` and `publish_staged_cluster_dir` to coordinate with
/// readers (`lock_cluster_read`) and deletion/pruning.
pub(crate) fn lock_cluster_exclusive(home: &Home, id: &str) -> Result<File> {
    let (lock_path, file) = open_cluster_lock_file(home, id)?;
    file.lock()
        .with_context(|| format!("acquiring exclusive cluster lock {}", lock_path.display()))?;
    Ok(file)
}

/// Attempts to acquire a non-blocking exclusive cross-process lease for
/// cluster `id`. Returns `Ok(None)` when another process is currently
/// recording, publishing, or reading (`lock_cluster_read`) that cluster.
pub(crate) fn try_lock_cluster_exclusive(home: &Home, id: &str) -> Result<Option<File>> {
    let (lock_path, file) = open_cluster_lock_file(home, id)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(e)
            .with_context(|| format!("acquiring exclusive cluster lock {}", lock_path.display())),
    }
}

fn keyframe_filenames(dir: &Path) -> Option<Vec<std::ffi::OsString>> {
    let kf_dir = dir.join(rewind_trace::cluster::CLUSTER_KEYFRAMES_DIR);
    let entries = match fs::read_dir(&kf_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.ok()?;
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|e| e == rewind_trace::cluster::CLUSTER_KEYFRAME_EXT)
        {
            names.push(entry.file_name());
        }
    }
    names.sort();
    Some(names)
}

/// Returns `true` when `final_dir` already holds an equivalent recording to
/// `stage_dir` (same manifest trace hash, verdict, outcome stop/coordinates,
/// and keyframe set), allowing identical concurrent finishes (e.g. fan-out
/// branches that fail before diverging) to succeed without perturbing readers.
fn existing_cluster_matches_stage(stage_dir: &Path, final_dir: &Path) -> bool {
    let Ok(stage_bytes) = fs::read(stage_dir.join(CLUSTER_MANIFEST)) else {
        return false;
    };
    let Ok(final_bytes) = fs::read(final_dir.join(CLUSTER_MANIFEST)) else {
        return false;
    };
    let Ok(stage_m) =
        serde_json::from_slice::<rewind_trace::cluster::ClusterManifest>(&stage_bytes)
    else {
        return false;
    };
    let Ok(final_m) =
        serde_json::from_slice::<rewind_trace::cluster::ClusterManifest>(&final_bytes)
    else {
        return false;
    };
    if stage_m.id != final_m.id
        || stage_m.trace_hash != final_m.trace_hash
        || stage_m.verdict != final_m.verdict
    {
        return false;
    }
    let outcome_eq = match (&stage_m.outcome, &final_m.outcome) {
        (Some(a), Some(b)) => {
            a.stop == b.stop && a.cluster_ns == b.cluster_ns && a.cluster_step == b.cluster_step
        }
        (None, None) => true,
        _ => false,
    };
    if !outcome_eq {
        return false;
    }
    match (keyframe_filenames(stage_dir), keyframe_filenames(final_dir)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Atomically publishes a fully written staging cluster directory into
/// `final_dir`. Safe across threads and processes when concurrent
/// `ClusterSession::finish` calls publish the same cluster ID:
/// - Acquires an exclusive per-ID lock (blocking until in-flight readers
///   holding `lock_cluster_read` finish).
/// - Leaves an already-equivalent `final_dir` untouched.
/// - Replaces a differing `final_dir` only via single-syscall atomic directory
///   exchange (`RENAME_SWAP` / `RENAME_EXCHANGE`); fails closed leaving
///   `final_dir` intact if atomic exchange is unavailable on the filesystem.
fn publish_staged_cluster_dir(
    home: &Home,
    id: &str,
    stage_dir: &Path,
    final_dir: &Path,
) -> Result<()> {
    let _lock_file = lock_cluster_exclusive(home, id)?;

    match fs::rename(stage_dir, final_dir) {
        Ok(()) => Ok(()),
        Err(e) if is_dir_exists_err(&e) => {
            if existing_cluster_matches_stage(stage_dir, final_dir) {
                let _ = fs::remove_dir_all(stage_dir);
                return Ok(());
            }
            rewind_vmm::exchange_dirs_atomic(stage_dir, final_dir).with_context(|| {
                format!(
                    "atomically replacing cluster directory {} (existing recording preserved)",
                    final_dir.display()
                )
            })?;
            // `stage_dir` now holds the previous recording; remove it while
            // still holding the exclusive per-ID lock.
            let _ = fs::remove_dir_all(stage_dir);
            Ok(())
        }
        Err(e) => Err(e)
            .with_context(|| format!("publishing cluster directory {}", final_dir.display())),
    }
}

#[cfg(test)]
pub(crate) fn test_cluster_manifest(node_names: &[&str]) -> rewind_trace::cluster::ClusterManifest {
    use rewind_init::{Job, Output, Root, Sandbox};
    use rewind_trace::cluster::{CLUSTER_MANIFEST_VERSION, ClusterManifest, ClusterNodeManifest};
    use rewind_trace::machine::{ClockSource, CpuModel, Extras, Preemption};
    use rewind_trace::manifest::{RunId, Spec};
    use rewind_trace::schedule::StallMax;
    use rewind_vmm::net::mac_for_node;

    let nodes = node_names
        .iter()
        .enumerate()
        .map(|(idx, &name)| ClusterNodeManifest {
            name: name.to_string(),
            ip: format!("10.0.0.{}", idx + 2),
            mac: mac_for_node(idx),
            role: "service".to_string(),
            zone: None,
            rack: None,
            dc: None,
            clock_skew_ns: 0,
            clock_drift_ppm: 0,
            display: false,
            display_width: None,
            display_height: None,
            disk_mib: None,
            disk_image: None,
            disk_image_hash: None,
            disk_mount: None,
            nested_kvm: false,
            x86_nested_kvm: false,
            coverage: true,
            virtio_devices: true,
            virtio_devices_v2: true,
            fast_cluster_exits: false,
            spec: Spec {
                kernel: PathBuf::from("/tmp/fake-kernel"),
                initrd: PathBuf::from("/tmp/fake-initrd"),
                kernel_debug: None,
                image: None,
                image_hash: None,
                layers: Vec::new(),
                mem_mib: 64,
                cores: 1,
                seed: (idx as u64) + 1,
                epoch: 1_700_000_000,
                quantum: 10_000,
                schedule: 0,
                schedule_from: 0,
                schedule_until: u64::MAX,
                stall_max: StallMax::default(),
                inherited_schedules: Vec::new(),
                reseeds: Vec::new(),
                cpu: CpuModel::default(),
                clock: ClockSource::default(),
                preemption: Preemption::default(),
                extras: Extras::default(),
                virtio_devices: false,
                cmdline: "console=ttyS0".to_string(),
                job: Job {
                    program: None,
                    argv: vec!["/bin/true".to_string()],
                    env: Vec::new(),
                    cwd: "/".to_string(),
                    uid: 0,
                    gid: 0,
                    hostname: name.to_string(),
                    root: Root::Initramfs,
                    files: Vec::new(),
                    outputs: Vec::new(),
                    output: Output::Plain,
                    sandbox: Sandbox::Shared,
                    layers: 0,
                    boot: None,
                    net: None,
                    disk_mount: None,
                },
            },
        })
        .collect();

    ClusterManifest {
        version: CLUSTER_MANIFEST_VERSION,
        id: RunId::parse("0123456789abcdef").expect("valid run id"),
        name: "test-cluster".to_string(),
        created: 0,
        spec_source: "{}".to_string(),
        seed: 1,
        schedule: 0,
        fault_window_from_ns: 0,
        fault_window_until_ns: 0,
        epoch: 1_700_000_000,
        cpu: CpuModel::default(),
        clock: ClockSource::default(),
        stop_when: "all".to_string(),
        max_virtual_ns: None,
        stop_at_step: None,
        slice_ns: 1_000_000,
        network_json: serde_json::to_value(NetSwitchConfig::default()).expect("network json"),
        nodes,
        parent: None,
        outcome: None,
        verdict: ClusterVerdict::Unfinished,
        trace_hash: None,
        probes: BTreeMap::new(),
        buggify_sites: BTreeMap::new(),
        recorded_by: "test".to_string(),
    }
}

#[cfg(test)]
mod saved_snapshot_tests {
    use super::*;
    use crate::cluster::{
        LegacyClusterKeyframeV3, LegacyClusterNodeKeyframeV3, LegacyDiskSnapshotV3,
        LegacyDiskStatsV3,
    };
    use rewind_vmm::cluster::ClusterNodeKeyframe;
    use rewind_vmm::coverage::Coverage;
    use rewind_vmm::net::{NetSwitch, NetSwitchConfig};

    fn sample_node_kf(carry: Option<Box<Coverage>>) -> ClusterNodeKeyframe {
        ClusterNodeKeyframe {
            keyframe: None,
            idle: false,
            net_rx_pending: false,
            cluster_ns: 10,
            boot_cluster_ns: 0,
            local_base_ns: 0,
            boot_count: 1,
            step_base: 0,
            exited: false,
            paused: false,
            clock_drift_ppm: None,
            reset_switches_next: false,
            reset_io_next: false,
            disk: None,
            pending_rx: Vec::new(),
            pending_vsock_responses: Vec::new(),
            coverage_carry: carry,
        }
    }

    fn sample_snapshot(nodes: Vec<ClusterNodeKeyframe>) -> SavedClusterSnapshot {
        let n = nodes.len();
        let node_names: Vec<String> = (0..n).map(|i| format!("n{i}")).collect();
        let node_refs: Vec<&str> = node_names.iter().map(String::as_str).collect();
        let manifest = test_cluster_manifest(&node_refs);
        let kf = ClusterKeyframe {
            cluster_step: 1,
            cluster_ns: 10,
            parent: None,
            switch: NetSwitch::new(NetSwitchConfig::default()).snapshot(),
            nodes,
            switch_config: None,
            node_schedules: Vec::new(),
            node_base_seeds: Vec::new(),
            dynamic_faults: Vec::new(),
        };
        SavedClusterSnapshot {
            manifest_json: serde_json::to_string(&manifest).expect("manifest json"),
            keyframes: vec![kf],
            node_encoders: vec![None; n],
            node_kf_parents: vec![None; n],
            node_kf_boots: vec![1; n],
            next_kf_ns: 0,
            recorded_faults_json: "[]".into(),
            node_records: vec![Vec::new(); n],
            net_events_json: "[]".into(),
            statuses: vec![None; n],
            buffers: vec![NodeBuffers::default(); n],
            signals: Vec::new(),
            consumed_signals: BTreeSet::new(),
            cluster_ns: 10,
            cluster_step: 1,
        }
    }

    fn encode_v3_saved_snapshot(snap: &LegacySavedClusterSnapshotV3) -> Vec<u8> {
        let mut out = SAVED_SNAP_MAGIC.to_vec();
        out.extend_from_slice(&SAVED_SNAP_VERSION_V3.to_le_bytes());
        out.extend_from_slice(&bincode::serialize(snap).expect("serialize v3 snap"));
        out
    }

    fn sample_v3_snapshot(disk: LegacyDiskSnapshotV3) -> LegacySavedClusterSnapshotV3 {
        let manifest = test_cluster_manifest(&["n0"]);
        let kf = LegacyClusterKeyframeV3 {
            cluster_step: 1,
            cluster_ns: 10,
            parent: None,
            switch: NetSwitch::new(NetSwitchConfig::default()).snapshot(),
            nodes: vec![LegacyClusterNodeKeyframeV3 {
                keyframe: None,
                idle: false,
                net_rx_pending: false,
                cluster_ns: 10,
                boot_cluster_ns: 0,
                local_base_ns: 0,
                boot_count: 1,
                step_base: 0,
                exited: false,
                paused: false,
                clock_drift_ppm: None,
                reset_switches_next: false,
                reset_io_next: false,
                disk: Some(disk),
                pending_rx: Vec::new(),
            }],
        };
        LegacySavedClusterSnapshotV3 {
            manifest_json: serde_json::to_string(&manifest).expect("manifest json"),
            keyframes: vec![kf],
            node_encoders: vec![None],
            node_kf_parents: vec![None],
            node_kf_boots: vec![1],
            next_kf_ns: 0,
            recorded_faults_json: "[]".into(),
            node_records: vec![Vec::new()],
            net_events_json: "[]".into(),
            statuses: vec![None],
            buffers: vec![NodeBuffers::default()],
            signals: Vec::new(),
            consumed_signals: BTreeSet::new(),
            cluster_ns: 10,
            cluster_step: 1,
        }
    }

    fn assert_both_reject(bytes: &[u8], store: &mut Store, label: &str) {
        assert!(
            decode_saved_snapshot(bytes, store).is_err(),
            "restore must reject {label}"
        );
        assert!(
            decode_saved_snapshot_live_assets(bytes).is_err(),
            "gc must reject {label}"
        );
    }

    #[test]
    fn saved_snapshot_restore_and_gc_share_validation_and_fail_closed() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-snap-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let mut store = Store::open(&tmp.join("pages")).unwrap();

        let mut carry = Coverage::default();
        carry.edges.insert(0x42, vec![1, 2]);
        carry.syscalls.arch = rewind_vmm::coverage::SYSCALL_ARCH_X86_64;
        carry.syscalls.entries.insert(rewind_vmm::coverage::SyscallEntry {
            nr: 257,
            outcome: 0,
            kind: rewind_vmm::coverage::SC_KIND_BASE,
            val: 0,
        });
        let snap = sample_snapshot(vec![
            sample_node_kf(Some(Box::new(carry.clone()))),
            sample_node_kf(None),
        ]);

        // Valid v12 round-trips (including syscall carry) through both restore and GC.
        let good = encode_saved_snapshot(&snap).expect("encode v12");
        let decoded = decode_saved_snapshot(&good, &mut store).expect("decode v12");
        assert_eq!(
            decoded.keyframes[0].nodes[0].coverage_carry.as_deref(),
            Some(&carry)
        );
        assert_eq!(decoded.manifest.nodes.len(), 2);
        decode_saved_snapshot_live_assets(&good).expect("gc accepts v12");

        // Legacy v11 snapshot carrying non-empty LegacyCoverageV11 decodes in both restore and GC.
        let mut legacy_carry = rewind_vmm::coverage::LegacyCoverageV11::default();
        legacy_carry.edges.insert(0x42, vec![1, 2]);
        let expected_legacy = Coverage::from(legacy_carry.clone());
        let legacy_carries: Vec<Vec<Option<Box<rewind_vmm::coverage::LegacyCoverageV11>>>> =
            vec![vec![Some(Box::new(legacy_carry)), None]];
        let mut v11 = SAVED_SNAP_MAGIC.to_vec();
        v11.extend_from_slice(&SAVED_SNAP_VERSION_V11.to_le_bytes());
        v11.extend_from_slice(&bincode::serialize(&snap).expect("serialize v11"));
        v11.extend_from_slice(&bincode::serialize(&legacy_carries).expect("v11 carries"));
        v11.extend_from_slice(&bincode::serialize(&vec![None::<String>]).expect("v11 sc"));
        v11.extend_from_slice(
            &bincode::serialize(&vec![crate::cluster::extract_virtio_ext(
                &snap.keyframes[0],
            )])
            .expect("v11 virtio"),
        );
        v11.extend_from_slice(
            &bincode::serialize(&vec![
                crate::cluster::extract_branch_ext(&snap.keyframes[0]).expect("v11 branch"),
            ])
            .expect("v11 branch bincode"),
        );
        let decoded_v11 = decode_saved_snapshot(&v11, &mut store).expect("decode legacy v11 carry");
        assert_eq!(
            decoded_v11.keyframes[0].nodes[0].coverage_carry.as_deref(),
            Some(&expected_legacy)
        );
        decode_saved_snapshot_live_assets(&v11).expect("gc accepts legacy v11 carry");

        // Valid v4 (pre-coverage) decodes in both restore and GC.
        let mut v4 = SAVED_SNAP_MAGIC.to_vec();
        v4.extend_from_slice(&SAVED_SNAP_VERSION_V4.to_le_bytes());
        v4.extend_from_slice(&bincode::serialize(&snap).expect("serialize v4"));
        let decoded_v4 = decode_saved_snapshot(&v4, &mut store).expect("decode v4");
        assert_eq!(decoded_v4.keyframes[0].nodes[0].coverage_carry, None);
        decode_saved_snapshot_live_assets(&v4).expect("gc accepts v4");

        // Valid v8 (pre-VirtIO extension) decodes in both restore and GC.
        let mut legacy_manifest = test_cluster_manifest(&["n0", "n1"]);
        for n in &mut legacy_manifest.nodes {
            n.virtio_devices_v2 = false;
        }
        let mut legacy_snap = snap.clone();
        legacy_snap.manifest_json =
            serde_json::to_string(&legacy_manifest).expect("legacy manifest");
        let mut v8 = SAVED_SNAP_MAGIC.to_vec();
        v8.extend_from_slice(&SAVED_SNAP_VERSION_V8.to_le_bytes());
        v8.extend_from_slice(&bincode::serialize(&legacy_snap).expect("serialize v8"));
        let v8_carries: Vec<Vec<Option<Box<rewind_vmm::coverage::LegacyCoverageV11>>>> =
            vec![vec![Some(Box::new(rewind_vmm::coverage::LegacyCoverageV11 {
                edges: [(0x99, vec![3, 4])].into_iter().collect(),
                ..Default::default()
            })), None]];
        let v8_sc: Vec<Option<String>> = vec![None];
        v8.extend_from_slice(&bincode::serialize(&v8_carries).expect("carries"));
        v8.extend_from_slice(&bincode::serialize(&v8_sc).expect("sc"));
        let decoded_v8 = decode_saved_snapshot(&v8, &mut store).expect("decode v8");
        assert!(decoded_v8.keyframes[0].switch.control.vsock_barriers().is_empty());
        decode_saved_snapshot_live_assets(&v8).expect("gc accepts v8");

        // Valid v9 (6-device VirtIO v1 extension) decodes in both restore and GC.
        let mut v9 = SAVED_SNAP_MAGIC.to_vec();
        v9.extend_from_slice(&SAVED_SNAP_VERSION_V9.to_le_bytes());
        v9.extend_from_slice(&bincode::serialize(&legacy_snap).expect("serialize v9"));
        v9.extend_from_slice(&bincode::serialize(&v8_carries).expect("carries"));
        v9.extend_from_slice(&bincode::serialize(&v8_sc).expect("sc"));
        let v9_ext = vec![crate::cluster::ClusterVirtioExtensionV9 {
            node_virtio: vec![None, None],
            pending_vsock_responses: vec![Vec::new(), Vec::new()],
            vsock_barriers: BTreeMap::new(),
        }];
        v9.extend_from_slice(&bincode::serialize(&v9_ext).expect("v9 ext"));
        let decoded_v9 = decode_saved_snapshot(&v9, &mut store).expect("decode v9");
        assert_eq!(decoded_v9.keyframes.len(), 1);
        decode_saved_snapshot_live_assets(&v9).expect("gc accepts v9");

        // Corrupt v10 VirtIO extension (cursor mismatch on virtio-rng) fails both restore and GC.
        let mut bad_rng_snap = rewind_vmm::virtio_rng::VirtioRng::new([3u8; 32]).snapshot();
        bad_rng_snap.queues[0].next_used = 1;
        let mut corrupt_v10_kf = rewind_vmm::snapshot::Keyframe::default();
        corrupt_v10_kf.set_virtio_state(rewind_vmm::virtio_mmio::VirtioDevicesSnapshot {
            console: Some(rewind_vmm::virtio_console::VirtioConsole::new().snapshot()),
            rng: Some(bad_rng_snap),
            ..Default::default()
        });
        let mut corrupt_v10_snap = snap.clone();
        corrupt_v10_snap.keyframes[0].nodes[0].keyframe = Some(corrupt_v10_kf);
        let corrupt_v10_bytes =
            encode_saved_snapshot(&corrupt_v10_snap).expect("encode corrupt v10");
        assert_both_reject(
            &corrupt_v10_bytes,
            &mut store,
            "v10 corrupt virtio-rng cursor mismatch",
        );

        // Manifest vs VirtIO topology mismatch: live v2 node missing console/rng fails both.
        let mut missing_v2_snap = snap.clone();
        missing_v2_snap.keyframes[0].nodes[0].keyframe =
            Some(rewind_vmm::snapshot::Keyframe::default());
        let missing_v2_bytes =
            encode_saved_snapshot(&missing_v2_snap).expect("encode missing v2 devices");
        assert_both_reject(
            &missing_v2_bytes,
            &mut store,
            "v10 live v2 node missing console/rng",
        );

        // Manifest vs VirtIO topology mismatch: non-v2 node carrying v2 devices fails both.
        let mut unexpected_v2_kf = rewind_vmm::snapshot::Keyframe::default();
        unexpected_v2_kf.set_virtio_state(rewind_vmm::virtio_mmio::VirtioDevicesSnapshot {
            console: Some(rewind_vmm::virtio_console::VirtioConsole::new().snapshot()),
            rng: Some(rewind_vmm::virtio_rng::VirtioRng::new([5u8; 32]).snapshot()),
            ..Default::default()
        });
        let mut unexpected_v2_snap = legacy_snap.clone();
        unexpected_v2_snap.keyframes[0].nodes[0].keyframe = Some(unexpected_v2_kf);
        let unexpected_v2_bytes =
            encode_saved_snapshot(&unexpected_v2_snap).expect("encode unexpected v2 devices");
        assert_both_reject(
            &unexpected_v2_bytes,
            &mut store,
            "v10 non-v2 manifest carrying v2 devices",
        );

        // Unshipped v5 and v6 fail closed in both restore and GC.
        for bad_ver in [5u32, 6u32] {
            let mut raw = SAVED_SNAP_MAGIC.to_vec();
            raw.extend_from_slice(&bad_ver.to_le_bytes());
            raw.extend_from_slice(&bincode::serialize(&snap).expect("serialize"));
            let carries: Vec<Vec<Option<Box<Coverage>>>> = vec![vec![None, None]];
            raw.extend_from_slice(&bincode::serialize(&carries).expect("carries"));
            assert_both_reject(&raw, &mut store, &format!("unshipped v{bad_ver}"));
        }

        // Inner per-keyframe node-count mismatch (2 nodes, 0 carries for kf 0)
        // must be rejected identically by BOTH restore AND GC (#1288).
        let mut inner_mismatch = SAVED_SNAP_MAGIC.to_vec();
        inner_mismatch.extend_from_slice(&SAVED_SNAP_VERSION.to_le_bytes());
        inner_mismatch.extend_from_slice(&bincode::serialize(&snap).expect("serialize"));
        let bad_carries: Vec<Vec<Option<Box<Coverage>>>> = vec![Vec::new()];
        inner_mismatch.extend_from_slice(&bincode::serialize(&bad_carries).expect("carries"));
        assert_both_reject(&inner_mismatch, &mut store, "inner carries mismatch");

        // Trailing garbage and truncation fail closed in both.
        let mut trailing = good.clone();
        trailing.push(0x99);
        assert_both_reject(&trailing, &mut store, "trailing garbage");

        let truncated = &good[..good.len() - 1];
        assert_both_reject(truncated, &mut store, "truncated snapshot");

        // Legacy v12 snapshot carrying syscall Coverage (without nested_state
        // extension) decodes cleanly in both restore and GC.
        let v12_carries: Vec<Vec<Option<Box<Coverage>>>> =
            vec![vec![Some(Box::new(carry.clone())), None]];
        let mut v12 = SAVED_SNAP_MAGIC.to_vec();
        v12.extend_from_slice(&SAVED_SNAP_VERSION_V12.to_le_bytes());
        v12.extend_from_slice(&bincode::serialize(&snap).expect("serialize v12"));
        v12.extend_from_slice(&bincode::serialize(&v12_carries).expect("v12 carries"));
        v12.extend_from_slice(&bincode::serialize(&vec![None::<String>]).expect("v12 sc"));
        v12.extend_from_slice(
            &bincode::serialize(&vec![crate::cluster::extract_virtio_ext(
                &snap.keyframes[0],
            )])
            .expect("v12 virtio"),
        );
        v12.extend_from_slice(
            &bincode::serialize(&vec![
                crate::cluster::extract_branch_ext(&snap.keyframes[0]).expect("v12 branch"),
            ])
            .expect("v12 branch bincode"),
        );
        let decoded_v12 = decode_saved_snapshot(&v12, &mut store).expect("decode legacy v12");
        assert_eq!(
            decoded_v12.keyframes[0].nodes[0].coverage_carry.as_deref(),
            Some(&carry)
        );
        decode_saved_snapshot_live_assets(&v12).expect("gc accepts legacy v12");

        // Valid v13 with nested_state round-trips when manifest enables x86_nested_kvm,
        // and fails closed in both restore and GC on mismatch, missing state, or invalid payloads.
        let mut svm_blob = vec![0u8; rewind_vmm::X86_NESTED_STATE_HDR_LEN];
        let svm_len = svm_blob.len() as u32;
        svm_blob[2..4].copy_from_slice(&1u16.to_le_bytes());
        svm_blob[4..8].copy_from_slice(&svm_len.to_le_bytes());
        let mut nested_snap = snap.clone();
        let mut nested_manifest = test_cluster_manifest(&["n0", "n1"]);
        nested_manifest.nodes[0].nested_kvm = true;
        nested_manifest.nodes[0].x86_nested_kvm = true;
        nested_snap.manifest_json =
            serde_json::to_string(&nested_manifest).expect("nested manifest");
        let mut nested_vkf = rewind_vmm::snapshot::Keyframe::default();
        nested_vkf.set_virtio_state(rewind_vmm::virtio_mmio::VirtioDevicesSnapshot {
            console: Some(rewind_vmm::virtio_console::VirtioConsole::new().snapshot()),
            rng: Some(rewind_vmm::virtio_rng::VirtioRng::new([1u8; 32]).snapshot()),
            ..Default::default()
        });
        nested_vkf.set_nested_state(Some(svm_blob.clone()));
        nested_snap.keyframes[0].nodes[0].keyframe = Some(nested_vkf.clone());
        let nested_bytes = encode_saved_snapshot(&nested_snap).expect("encode nested v12");
        let decoded_nested = decode_saved_snapshot(&nested_bytes, &mut store).expect("decode v12");
        assert_eq!(
            decoded_nested.keyframes[0].nodes[0]
                .keyframe
                .as_ref()
                .unwrap()
                .nested_state(),
            Some(svm_blob.as_slice())
        );
        decode_saved_snapshot_live_assets(&nested_bytes).expect("gc accepts nested v12");

        // Missing nested_state when manifest enables x86_nested_kvm fails both restore and GC.
        let mut missing_ns_snap = nested_snap.clone();
        let mut missing_vkf = nested_vkf.clone();
        missing_vkf.set_nested_state(None);
        missing_ns_snap.keyframes[0].nodes[0].keyframe = Some(missing_vkf);
        assert_both_reject(
            &encode_saved_snapshot(&missing_ns_snap).expect("encode missing nested"),
            &mut store,
            "v12 missing nested_state when manifest enables x86_nested_kvm",
        );

        // Same nested_state blob against a legacy manifest (nested_kvm=true, x86_nested_kvm=false)
        // or non-nested manifest fails both restore and GC.
        nested_manifest.nodes[0].x86_nested_kvm = false;
        nested_snap.manifest_json =
            serde_json::to_string(&nested_manifest).expect("legacy nested manifest");
        assert_both_reject(
            &encode_saved_snapshot(&nested_snap).expect("encode legacy bad nested"),
            &mut store,
            "v12 nested_state when manifest has x86_nested_kvm=false",
        );
        nested_manifest.nodes[0].nested_kvm = false;
        nested_snap.manifest_json =
            serde_json::to_string(&nested_manifest).expect("non-nested manifest");
        assert_both_reject(
            &encode_saved_snapshot(&nested_snap).expect("encode bad nested"),
            &mut store,
            "v12 nested_state when manifest disables nested_kvm",
        );

        // Corrupt 1st byte of recorded_faults_json (preserving byte length)
        // must be rejected by BOTH restore AND GC (#1357).
        let mut bad_faults = snap.clone();
        bad_faults.recorded_faults_json = "{]".into();
        let raw = encode_saved_snapshot(&bad_faults).expect("encode bad faults");
        assert_both_reject(&raw, &mut store, "corrupt recorded_faults_json");

        // Corrupt net_events_json (same length) fails both (#1357).
        let mut bad_net = snap.clone();
        bad_net.net_events_json = "{]".into();
        let raw = encode_saved_snapshot(&bad_net).expect("encode bad net");
        assert_both_reject(&raw, &mut store, "corrupt net_events_json");

        // Corrupt manifest_json (syntax, wrong version, bad stop_when, bad role,
        // bad network_json, half disk_image pair) fails both (#1357).
        let mut bad_manifest_syntax = snap.clone();
        bad_manifest_syntax.manifest_json = "{not-json".into();
        assert_both_reject(
            &encode_saved_snapshot(&bad_manifest_syntax).expect("encode"),
            &mut store,
            "corrupt manifest_json syntax",
        );

        let mut bad_ver_manifest = test_cluster_manifest(&["n0", "n1"]);
        bad_ver_manifest.version = 99;
        let mut bad_manifest_ver = snap.clone();
        bad_manifest_ver.manifest_json = serde_json::to_string(&bad_ver_manifest).unwrap();
        assert_both_reject(
            &encode_saved_snapshot(&bad_manifest_ver).expect("encode"),
            &mut store,
            "wrong manifest version",
        );

        let mut bad_stop_manifest = test_cluster_manifest(&["n0", "n1"]);
        bad_stop_manifest.stop_when = "all_exit".into();
        let mut bad_stop = snap.clone();
        bad_stop.manifest_json = serde_json::to_string(&bad_stop_manifest).unwrap();
        assert_both_reject(
            &encode_saved_snapshot(&bad_stop).expect("encode"),
            &mut store,
            "invalid manifest stop_when",
        );

        let mut bad_role_manifest = test_cluster_manifest(&["n0", "n1"]);
        bad_role_manifest.nodes[0].role = "bogus".into();
        let mut bad_role = snap.clone();
        bad_role.manifest_json = serde_json::to_string(&bad_role_manifest).unwrap();
        assert_both_reject(
            &encode_saved_snapshot(&bad_role).expect("encode"),
            &mut store,
            "invalid manifest node role",
        );

        let mut bad_net_cfg_manifest = test_cluster_manifest(&["n0", "n1"]);
        bad_net_cfg_manifest.network_json = serde_json::json!("not-an-object");
        let mut bad_net_cfg = snap.clone();
        bad_net_cfg.manifest_json = serde_json::to_string(&bad_net_cfg_manifest).unwrap();
        assert_both_reject(
            &encode_saved_snapshot(&bad_net_cfg).expect("encode"),
            &mut store,
            "invalid manifest network_json",
        );

        let mut half_disk_manifest = test_cluster_manifest(&["n0", "n1"]);
        half_disk_manifest.nodes[0].disk_image = Some(PathBuf::from("/tmp/base.img"));
        half_disk_manifest.nodes[0].disk_image_hash = None;
        let mut half_disk = snap.clone();
        half_disk.manifest_json = serde_json::to_string(&half_disk_manifest).unwrap();
        assert_both_reject(
            &encode_saved_snapshot(&half_disk).expect("encode"),
            &mut store,
            "manifest disk_image without disk_image_hash",
        );

        // Empty keyframes fails both (#1357).
        let mut empty_kfs = snap.clone();
        empty_kfs.keyframes.clear();
        assert_both_reject(
            &encode_saved_snapshot(&empty_kfs).expect("encode"),
            &mut store,
            "empty keyframes",
        );

        // Keyframe node count != manifest node count fails both (#1357).
        let mut kf_node_mismatch = snap.clone();
        kf_node_mismatch.keyframes[0].nodes.pop();
        assert_both_reject(
            &encode_saved_snapshot(&kf_node_mismatch).expect("encode"),
            &mut store,
            "keyframe node count mismatch",
        );

        // Second keyframe mismatching manifest node count also fails both.
        let mut second_kf_mismatch = snap.clone();
        let mut extra_kf = snap.keyframes[0].clone();
        extra_kf.nodes.pop();
        second_kf_mismatch.keyframes.push(extra_kf);
        assert_both_reject(
            &encode_saved_snapshot(&second_kf_mismatch).expect("encode"),
            &mut store,
            "second keyframe node count mismatch",
        );

        // Mismatched per-node metadata vector lengths fail both (#1357).
        let mut bad_encoders = snap.clone();
        bad_encoders.node_encoders.pop();
        assert_both_reject(
            &encode_saved_snapshot(&bad_encoders).expect("encode"),
            &mut store,
            "node_encoders length mismatch",
        );

        let mut bad_parents = snap.clone();
        bad_parents.node_kf_parents.pop();
        assert_both_reject(
            &encode_saved_snapshot(&bad_parents).expect("encode"),
            &mut store,
            "node_kf_parents length mismatch",
        );

        let mut bad_boots = snap.clone();
        bad_boots.node_kf_boots.pop();
        assert_both_reject(
            &encode_saved_snapshot(&bad_boots).expect("encode"),
            &mut store,
            "node_kf_boots length mismatch",
        );

        let mut bad_records = snap.clone();
        bad_records.node_records.pop();
        assert_both_reject(
            &encode_saved_snapshot(&bad_records).expect("encode"),
            &mut store,
            "node_records length mismatch",
        );

        let mut bad_statuses = snap.clone();
        bad_statuses.statuses.pop();
        assert_both_reject(
            &encode_saved_snapshot(&bad_statuses).expect("encode"),
            &mut store,
            "statuses length mismatch",
        );

        let mut bad_buffers = snap.clone();
        bad_buffers.buffers.pop();
        assert_both_reject(
            &encode_saved_snapshot(&bad_buffers).expect("encode"),
            &mut store,
            "buffers length mismatch",
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    /// Legacy v3 saved snapshots must validate inline disk blocks and sectors
    /// identically across restore and `rewind gc` (#1356).
    #[test]
    fn saved_snapshot_v3_disk_validation_matches_between_restore_and_gc() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-snap-v3-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let mut store = Store::open(&tmp.join("pages")).unwrap();

        let cap = (2 * rewind_vmm::disk::BLOCK_SIZE) as u64; // 2 blocks = 16 sectors
        let base_disk = LegacyDiskSnapshotV3 {
            capacity_bytes: cap,
            committed: vec![(0, vec![0x33u8; rewind_vmm::disk::BLOCK_SIZE])],
            dirty: vec![(2, vec![0x44u8; rewind_vmm::disk::SECTOR_SIZE])],
            stats: LegacyDiskStatsV3 {
                capacity_bytes: cap,
                ..LegacyDiskStatsV3::default()
            },
            faults: DiskFaultConfig::default(),
            rng_state: 0,
        };

        // Valid v3 snapshot succeeds in both restore and GC.
        let good_v3 = encode_v3_saved_snapshot(&sample_v3_snapshot(base_disk.clone()));
        assert!(decode_saved_snapshot(&good_v3, &mut store).is_ok());
        assert!(decode_saved_snapshot_live_assets(&good_v3).is_ok());

        // Invalid committed block length.
        let mut bad = base_disk.clone();
        bad.committed = vec![(0, vec![0u8; rewind_vmm::disk::BLOCK_SIZE - 1])];
        assert_both_reject(
            &encode_v3_saved_snapshot(&sample_v3_snapshot(bad)),
            &mut store,
            "v3 invalid committed block length",
        );

        // Out-of-bounds committed block index.
        let mut bad = base_disk.clone();
        bad.committed = vec![(2, vec![0u8; rewind_vmm::disk::BLOCK_SIZE])];
        assert_both_reject(
            &encode_v3_saved_snapshot(&sample_v3_snapshot(bad)),
            &mut store,
            "v3 committed block index >= cap_blocks",
        );

        // Duplicate committed block index.
        let mut bad = base_disk.clone();
        bad.committed = vec![
            (0, vec![0u8; rewind_vmm::disk::BLOCK_SIZE]),
            (0, vec![0u8; rewind_vmm::disk::BLOCK_SIZE]),
        ];
        assert_both_reject(
            &encode_v3_saved_snapshot(&sample_v3_snapshot(bad)),
            &mut store,
            "v3 duplicate committed block",
        );

        // Invalid dirty sector length.
        let mut bad = base_disk.clone();
        bad.dirty = vec![(0, vec![0u8; rewind_vmm::disk::SECTOR_SIZE + 1])];
        assert_both_reject(
            &encode_v3_saved_snapshot(&sample_v3_snapshot(bad)),
            &mut store,
            "v3 invalid dirty sector length",
        );

        // Out-of-bounds dirty sector index.
        let mut bad = base_disk.clone();
        bad.dirty = vec![(16, vec![0u8; rewind_vmm::disk::SECTOR_SIZE])];
        assert_both_reject(
            &encode_v3_saved_snapshot(&sample_v3_snapshot(bad)),
            &mut store,
            "v3 dirty sector index >= cap_sectors",
        );

        // Duplicate dirty sector index (#1423).
        let mut bad = base_disk.clone();
        bad.dirty = vec![
            (2, vec![0x44u8; rewind_vmm::disk::SECTOR_SIZE]),
            (2, vec![0x55u8; rewind_vmm::disk::SECTOR_SIZE]),
        ];
        assert_both_reject(
            &encode_v3_saved_snapshot(&sample_v3_snapshot(bad)),
            &mut store,
            "v3 duplicate dirty sector index",
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    /// Finding #1422: saved snapshots (v8 and legacy v3) with out-of-bounds
    /// guest RAM page indices or delta-only per-boot RAM chains must be
    /// rejected identically by restore and `rewind gc`.
    #[test]
    fn saved_snapshot_ram_chain_validation_matches_between_restore_and_gc() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-snap-ram-val-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let mut store = Store::open(&tmp.join("store")).expect("open store");

        // Manifest nodes have 64 MiB RAM.
        let ram_pages = rewind_vmm::ram_pages_for_mem_bytes(64 << 20).expect("64 MiB ram pages");
        let non_zero_hash = [0xabu8; 32];

        let make_node = |kf: Option<rewind_vmm::snapshot::Keyframe>, boot_count: u32| {
            ClusterNodeKeyframe {
                keyframe: kf,
                idle: false,
                net_rx_pending: false,
                cluster_ns: 10,
                boot_cluster_ns: 0,
                local_base_ns: 0,
                boot_count,
                step_base: 0,
                exited: false,
                paused: false,
                clock_drift_ppm: None,
                reset_switches_next: false,
                reset_io_next: false,
                disk: None,
                pending_rx: Vec::new(),
                pending_vsock_responses: Vec::new(),
                coverage_carry: None,
            }
        };

        // Valid full keyframe with page index `ram_pages - 1` succeeds in both.
        let mut good_kf = rewind_vmm::snapshot::Keyframe::default();
        good_kf.parent = None;
        good_kf.pages = vec![((ram_pages - 1) as u32, non_zero_hash)];
        good_kf.set_virtio_state(rewind_vmm::virtio_mmio::VirtioDevicesSnapshot {
            console: Some(rewind_vmm::virtio_console::VirtioConsole::new().snapshot()),
            rng: Some(rewind_vmm::virtio_rng::VirtioRng::new([2u8; 32]).snapshot()),
            ..Default::default()
        });
        let good_snap = sample_snapshot(vec![make_node(Some(good_kf.clone()), 1)]);
        let good_bytes = encode_saved_snapshot(&good_snap).expect("encode valid");
        assert!(decode_saved_snapshot(&good_bytes, &mut store).is_ok());
        assert!(decode_saved_snapshot_live_assets(&good_bytes).is_ok());

        // Out-of-bounds page index (`ram_pages`) fails both restore and GC.
        let mut oob_kf = rewind_vmm::snapshot::Keyframe::default();
        oob_kf.parent = None;
        oob_kf.pages = vec![(ram_pages as u32, non_zero_hash)];
        let oob_snap = sample_snapshot(vec![make_node(Some(oob_kf.clone()), 1)]);
        assert_both_reject(
            &encode_saved_snapshot(&oob_snap).expect("encode oob"),
            &mut store,
            "v8 live node page index >= ram_pages",
        );

        // Delta-only live node chain (`parent: Some(...)`) fails both restore and GC.
        let mut delta_kf = rewind_vmm::snapshot::Keyframe::default();
        delta_kf.parent = Some(5);
        delta_kf.pages = vec![(0, non_zero_hash)];
        let delta_snap = sample_snapshot(vec![make_node(Some(delta_kf.clone()), 1)]);
        assert_both_reject(
            &encode_saved_snapshot(&delta_snap).expect("encode delta-only"),
            &mut store,
            "v8 delta-only node RAM chain",
        );

        // Multi-boot snapshot whose boot 2 starts with a delta also fails both.
        let mut reboot_delta_snap = good_snap.clone();
        let mut second_ckf = good_snap.keyframes[0].clone();
        second_ckf.cluster_step = 20;
        second_ckf.nodes[0] = make_node(Some(delta_kf.clone()), 2);
        reboot_delta_snap.keyframes.push(second_ckf);
        assert_both_reject(
            &encode_saved_snapshot(&reboot_delta_snap).expect("encode boot-2 delta"),
            &mut store,
            "v8 boot-2 delta without full keyframe",
        );

        // Same RAM invariants enforced identically on legacy v3 saved snapshots.
        let cap = (2 * rewind_vmm::disk::BLOCK_SIZE) as u64;
        let base_disk = LegacyDiskSnapshotV3 {
            capacity_bytes: cap,
            committed: Vec::new(),
            dirty: Vec::new(),
            stats: LegacyDiskStatsV3 {
                capacity_bytes: cap,
                ..LegacyDiskStatsV3::default()
            },
            faults: DiskFaultConfig::default(),
            rng_state: 0,
        };
        let mut v3_oob = sample_v3_snapshot(base_disk.clone());
        v3_oob.keyframes[0].nodes[0].keyframe = Some(oob_kf);
        assert_both_reject(
            &encode_v3_saved_snapshot(&v3_oob),
            &mut store,
            "v3 live node page index >= ram_pages",
        );

        let mut v3_delta = sample_v3_snapshot(base_disk);
        v3_delta.keyframes[0].nodes[0].keyframe = Some(delta_kf);
        assert_both_reject(
            &encode_v3_saved_snapshot(&v3_delta),
            &mut store,
            "v3 delta-only node RAM chain",
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    /// Finding #1427: `SessionBranchState` preserves exact per-branch trace
    /// records, network events, and keyframes across sibling rewinds even when
    /// branch B is shorter or longer than branch A.
    #[test]
    fn sibling_branch_state_preserves_exact_records_net_events_and_keyframes() {
        let mut rec = SessionRecorder::new(vec!["n0".into()], false);
        let base_kf = ClusterKeyframe {
            cluster_step: 1,
            cluster_ns: 10,
            parent: None,
            switch: NetSwitch::new(NetSwitchConfig::default()).snapshot(),
            nodes: Vec::new(),
            switch_config: None,
            node_schedules: Vec::new(),
            node_base_seeds: Vec::new(),
            dynamic_faults: Vec::new(),
        };
        let make_state = |rec: &SessionRecorder, kfs: &[ClusterKeyframe], step: u64| {
            SessionBranchState {
                keyframes: kfs.to_vec(),
                node_encoders: vec![None],
                node_kf_parents: vec![None],
                node_kf_boots: vec![1],
                next_kf_ns: 500_000_000,
                recorded_faults: Vec::new(),
                node_records: rec.node_records.clone(),
                net_events: rec.net_events.clone(),
                statuses: rec.statuses.clone(),
                buffers: rec.buffers.clone(),
                signals: rec.signals.clone(),
                consumed_signals: rec.consumed_signals.clone(),
                last_stop: ClusterStop::Paused,
                cluster_ns: step * 10,
                cluster_step: step,
            }
        };

        // Root state: 1 record, 1 net event, 1 keyframe.
        rec.node_records[0].push((1, b"root-rec".to_vec()));
        rec.net_events.push(NetEvent::Heal { ns: 10 });
        let mut kfs = vec![base_kf.clone()];
        let root = make_state(&rec, &kfs, 1);

        // Branch A: adds 2 distinct records, 2 net events, 1 keyframe (step 20).
        rec.node_records[0].push((2, b"branch-A-rec-1".to_vec()));
        rec.node_records[0].push((3, b"branch-A-rec-2".to_vec()));
        rec.net_events.push(NetEvent::NodePause { ns: 20, node: 0 });
        rec.net_events.push(NetEvent::NodeResume { ns: 30, node: 0 });
        let mut kf_a = base_kf.clone();
        kf_a.cluster_step = 20;
        kfs.push(kf_a);
        let branch_a = make_state(&rec, &kfs, 20);

        // Rewind to root, run LONGER branch B (4 records, 3 net events, 2 keyframes).
        rec.node_records = root.node_records.clone();
        rec.net_events = root.net_events.clone();
        kfs = root.keyframes.clone();
        for i in 0..4u64 {
            rec.node_records[0].push((10 + i, format!("branch-B-long-{i}").into_bytes()));
        }
        for i in 0..3u64 {
            rec.net_events.push(NetEvent::NodeCrash { ns: 100 + i, node: 0 });
        }
        let mut kf_b = base_kf.clone();
        kf_b.cluster_step = 99;
        kfs.push(kf_b.clone());
        kfs.push(kf_b);

        // Rewind to sibling A: must recover exact A contents, not truncated B!
        rec.node_records = branch_a.node_records.clone();
        rec.net_events = branch_a.net_events.clone();
        kfs = branch_a.keyframes.clone();
        assert_eq!(
            rec.node_records[0],
            vec![
                (1, b"root-rec".to_vec()),
                (2, b"branch-A-rec-1".to_vec()),
                (3, b"branch-A-rec-2".to_vec()),
            ]
        );
        assert_eq!(rec.net_events.len(), 3);
        assert!(matches!(rec.net_events[1], NetEvent::NodePause { ns: 20, node: 0 }));
        assert!(matches!(rec.net_events[2], NetEvent::NodeResume { ns: 30, node: 0 }));
        assert_eq!(kfs.len(), 2);
        assert_eq!(kfs[1].cluster_step, 20);

        // Rewind to root, run SHORTER branch B (only 1 record, 0 extra net events, 0 extra kfs).
        rec.node_records = root.node_records.clone();
        rec.net_events = root.net_events.clone();
        kfs = root.keyframes.clone();
        rec.node_records[0].push((9, b"branch-B-short".to_vec()));
        assert_eq!(kfs.len(), 1);

        // Rewind to sibling A again: must still recover all 3 A records and 2 keyframes!
        rec.node_records = branch_a.node_records.clone();
        rec.net_events = branch_a.net_events.clone();
        kfs = branch_a.keyframes.clone();
        assert_eq!(rec.node_records[0].len(), 3);
        assert_eq!(rec.node_records[0][2], (3, b"branch-A-rec-2".to_vec()));
        assert_eq!(kfs.len(), 2);
        assert_eq!(kfs[1].cluster_step, 20);
    }

    /// Finding #1421: v8 `rwcsnap` preserves per-keyframe `switch_config`
    /// (including nemesis, seed, jitter, and tagged-serde faults) and fails
    /// closed on invalid `switch_config` in both restore and GC.
    #[test]
    fn saved_snapshot_roundtrips_and_validates_switch_config() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-snap-switch-cfg-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let mut store = Store::open(&tmp.join("store")).expect("open store");

        let mut snap = sample_snapshot(vec![ClusterNodeKeyframe {
            keyframe: None,
            idle: false,
            net_rx_pending: false,
            cluster_ns: 10,
            boot_cluster_ns: 0,
            local_base_ns: 0,
            boot_count: 1,
            step_base: 0,
            exited: false,
            paused: false,
            clock_drift_ppm: None,
            reset_switches_next: false,
            reset_io_next: false,
            disk: None,
            pending_rx: Vec::new(),
            pending_vsock_responses: Vec::new(),
            coverage_carry: None,
        }]);
        let switch_cfg = NetSwitchConfig {
            node_count: 1,
            latency_ns: 1_500_000,
            jitter_ns: 300_000,
            seed: 0x1234_5678,
            fault_window: 0..10_000_000,
            faults: vec![ScheduledFault {
                at_ns: 2_000_000,
                at_step: None,
                kind: FaultKind::SetBuggify { enabled: true },
            }],
            nemesis: Some(rewind_vmm::net::NemesisConfig {
                tick_ns: 5_000_000,
                partition_prob_ppm: 50_000,
                heal_prob_ppm: 100_000,
                crash_prob_ppm: 25_000,
                restart_prob_ppm: 250_000,
                max_crashed: 1,
                eligible_nodes: vec![0],
                ..rewind_vmm::net::NemesisConfig::default()
            }),
            buggify_enabled: true,
            ..NetSwitchConfig::default()
        };
        snap.keyframes[0].switch_config = Some(switch_cfg.clone());

        let bytes = encode_saved_snapshot(&snap).expect("encode v8 snapshot");
        let decoded = decode_saved_snapshot(&bytes, &mut store).expect("decode v8 snapshot");
        assert_eq!(decoded.keyframes[0].switch_config.as_ref(), Some(&switch_cfg));
        decode_saved_snapshot_live_assets(&bytes).expect("gc accepts valid v8 snapshot");

        // Mismatched node_count in switch_config must be rejected by both restore and GC.
        let mut bad = snap;
        bad.keyframes[0].switch_config.as_mut().unwrap().node_count = 4;
        let bad_bytes = encode_saved_snapshot(&bad).expect("encode bad v8 snapshot");
        assert!(decode_saved_snapshot(&bad_bytes, &mut store).is_err());
        assert!(decode_saved_snapshot_live_assets(&bad_bytes).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn publish_staged_cluster_dir_handles_concurrent_same_id_race() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-stage-race-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let home = Home::at(tmp.clone()).expect("create temp home");
        let id = "aaaaaaaaaaaaaaaa";
        let final_dir = home.clusters().join(id);

        std::thread::scope(|s| {
            let mut handles = Vec::new();
            for i in 0..8usize {
                let h = home.clone();
                let f = final_dir.clone();
                handles.push(s.spawn(move || {
                    for round in 0..4usize {
                        let stage = alloc_cluster_stage_dir(&h, id).expect("alloc stage");
                        fs::create_dir_all(stage.join("nodes/n0")).expect("mkdir nodes");
                        fs::write(stage.join("nodes/n0/trace.bin"), format!("t-{i}-{round}"))
                            .expect("write trace");
                        fs::write(stage.join(CLUSTER_MANIFEST), format!("{{\"id\":\"{id}\"}}"))
                            .expect("write manifest");
                        publish_staged_cluster_dir(&h, id, &stage, &f)
                            .expect("concurrent publish must succeed");
                    }
                }));
            }
            for handle in handles {
                handle.join().expect("publisher thread panicked");
            }
        });

        assert!(final_dir.join(CLUSTER_MANIFEST).exists());
        assert!(final_dir.join("nodes/n0/trace.bin").exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn alloc_cluster_stage_dir_skips_preexisting_dirty_directory() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-stage-excl-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let home = Home::at(tmp.clone()).expect("create temp home");
        let id = "bbbbbbbbbbbbbbbb";

        let first = alloc_cluster_stage_dir(&home, id).expect("alloc first stage");
        // Parse the allocated sequence number and pre-populate the next slot
        // with a stale file to simulate PID reuse after an interrupted daemon.
        let name = first.file_name().unwrap().to_string_lossy();
        let seq: u64 = name.rsplit('.').next().unwrap().parse().unwrap();
        let next_dirty = cluster_staging_root(&home).join(format!(
            "{id}.{}.{}",
            std::process::id(),
            seq + 1
        ));
        fs::create_dir_all(&next_dirty).expect("pre-create dirty slot");
        fs::write(next_dirty.join("stale.kf"), b"stale").expect("write stale file");

        let second = alloc_cluster_stage_dir(&home, id).expect("alloc second stage");
        assert_ne!(second, next_dirty, "must skip pre-existing dirty stage dir");
        assert!(
            fs::read_dir(&second).unwrap().next().is_none(),
            "allocated stage directory must be freshly created and empty"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn publish_staged_cluster_dir_preserves_existing_recording_on_error() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-stage-err-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let home = Home::at(tmp.clone()).expect("create temp home");
        let id = "cccccccccccccccc";
        let final_dir = home.clusters().join(id);

        // Publish an initial valid recording.
        let stage1 = alloc_cluster_stage_dir(&home, id).expect("alloc stage1");
        fs::write(stage1.join(CLUSTER_MANIFEST), b"{\"id\":\"v1\"}").expect("write v1");
        publish_staged_cluster_dir(&home, id, &stage1, &final_dir).expect("publish v1");

        // Attempting to publish a non-existent stage must propagate the error
        // (never silently succeeding because `final_dir/cluster.json` exists)
        // and must leave the existing valid v1 recording intact.
        let missing_stage = cluster_staging_root(&home).join("does-not-exist");
        assert!(
            publish_staged_cluster_dir(&home, id, &missing_stage, &final_dir).is_err(),
            "publish failure must not silently succeed when an older manifest exists"
        );
        assert_eq!(
            fs::read(final_dir.join(CLUSTER_MANIFEST)).expect("v1 manifest preserved"),
            b"{\"id\":\"v1\"}"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn publish_waits_for_shared_cluster_read_lease() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-stage-lease-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let home = Home::at(tmp.clone()).expect("create temp home");
        let id = "dddddddddddddddd";
        let final_dir = home.clusters().join(id);

        // Publish v1 with a keyframe file.
        let stage1 = alloc_cluster_stage_dir(&home, id).expect("alloc stage1");
        fs::create_dir_all(stage1.join("keyframes")).expect("mkdir kf");
        fs::write(stage1.join("keyframes/0000000000000001.rwckf"), b"kf-v1")
            .expect("write kf");
        fs::write(stage1.join(CLUSTER_MANIFEST), b"{\"id\":\"v1\"}").expect("write v1");
        publish_staged_cluster_dir(&home, id, &stage1, &final_dir).expect("publish v1");

        // Hold a shared read lease while a background thread attempts to replace
        // v1 with v2 (without keyframes).
        let read_lease = lock_cluster_read(&home, id).expect("acquire read lease");
        let published = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pub_flag = published.clone();
        let h2 = home.clone();
        let f2 = final_dir.clone();
        let writer = std::thread::spawn(move || {
            let stage2 = alloc_cluster_stage_dir(&h2, id).expect("alloc stage2");
            fs::write(stage2.join(CLUSTER_MANIFEST), b"{\"id\":\"v2\"}").expect("write v2");
            publish_staged_cluster_dir(&h2, id, &stage2, &f2).expect("publish v2");
            pub_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        std::thread::sleep(Duration::from_millis(40));
        assert!(
            !published.load(std::sync::atomic::Ordering::SeqCst),
            "writer must wait while reader holds shared read lease"
        );
        // Keyframe enumerated before writer started must remain readable.
        assert_eq!(
            fs::read(final_dir.join("keyframes/0000000000000001.rwckf")).expect("read v1 kf"),
            b"kf-v1"
        );

        drop(read_lease);
        writer.join().expect("writer finished cleanly");
        assert!(published.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            fs::read(final_dir.join(CLUSTER_MANIFEST)).expect("v2 manifest installed"),
            b"{\"id\":\"v2\"}"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn saved_snapshot_v11_roundtrips_branch_state_and_matches_gc_rejection() {
        let mut snap = sample_snapshot(vec![sample_node_kf(None)]);
        let sched = rewind_trace::schedule::Schedule {
            seed: 55,
            window: 7..u64::MAX,
            ..Default::default()
        };
        snap.keyframes[0].node_schedules = vec![sched.clone()];
        snap.keyframes[0].node_base_seeds = vec![0xcafe_babe];
        snap.keyframes[0].dynamic_faults = vec![(900_000, FaultKind::Heal)];
        let recorded = vec![ScheduledFault {
            at_ns: 250_000,
            at_step: Some(4),
            kind: FaultKind::ApplyBranch {
                branch: Box::new(BranchConfig {
                    seed: 12,
                    schedule: 3,
                    ..Default::default()
                }),
            },
        }];
        snap.recorded_faults_json =
            serde_json::to_string(&recorded).expect("encode recorded_faults");

        let bytes = encode_saved_snapshot(&snap).expect("encode v11 snapshot");
        let parsed = parse_and_validate_saved_snapshot(&bytes).expect("decode v11 snapshot");
        let DecodedSavedKeyframes::Current(kfs) = parsed.keyframes else {
            panic!("expected current keyframes");
        };
        assert_eq!(kfs[0].node_schedules, vec![sched]);
        assert_eq!(kfs[0].node_base_seeds, vec![0xcafe_babe]);
        assert_eq!(kfs[0].dynamic_faults, vec![(900_000, FaultKind::Heal)]);
        assert_eq!(parsed.recorded_faults, recorded);
        decode_saved_snapshot_live_assets(&bytes).expect("gc accepts valid v11 snapshot");

        // Legacy v10 snapshot without ClusterBranchExtension decodes cleanly in restore and GC.
        let mut v10 = SAVED_SNAP_MAGIC.to_vec();
        v10.extend_from_slice(&SAVED_SNAP_VERSION_V10.to_le_bytes());
        v10.extend_from_slice(&bincode::serialize(&snap).expect("v10 snap"));
        v10.extend_from_slice(
            &bincode::serialize(&vec![crate::cluster::keyframe_carries(&snap.keyframes[0])])
                .expect("v10 carries"),
        );
        v10.extend_from_slice(&bincode::serialize(&vec![None::<String>]).expect("v10 sc"));
        v10.extend_from_slice(
            &bincode::serialize(&vec![crate::cluster::extract_virtio_ext(
                &snap.keyframes[0],
            )])
            .expect("v10 virtio"),
        );
        let parsed_v10 = parse_and_validate_saved_snapshot(&v10).expect("decode legacy v10");
        let DecodedSavedKeyframes::Current(kfs_v10) = parsed_v10.keyframes else {
            panic!("expected current keyframes");
        };
        assert!(kfs_v10[0].node_schedules.is_empty());
        decode_saved_snapshot_live_assets(&v10).expect("gc accepts legacy v10");

        // Nested ApplyBranch in recorded_faults_json is rejected by both restore and GC.
        let mut nested_snap = snap.clone();
        nested_snap.recorded_faults_json = serde_json::to_string(&vec![ScheduledFault {
            at_ns: 100,
            at_step: Some(1),
            kind: FaultKind::ApplyBranch {
                branch: Box::new(BranchConfig {
                    faults: vec![FaultKind::ApplyBranch {
                        branch: Box::new(BranchConfig::default()),
                    }],
                    ..Default::default()
                }),
            },
        }])
        .expect("encode nested");
        let nested_bytes = encode_saved_snapshot(&nested_snap).expect("encode nested snap");
        assert!(parse_and_validate_saved_snapshot(&nested_bytes).is_err());
        assert!(decode_saved_snapshot_live_assets(&nested_bytes).is_err());

        // Truncation and trailing garbage rejected identically by restore and GC.
        let mut trailing = bytes.clone();
        trailing.push(0xff);
        assert!(parse_and_validate_saved_snapshot(&trailing).is_err());
        assert!(decode_saved_snapshot_live_assets(&trailing).is_err());
        assert!(parse_and_validate_saved_snapshot(&bytes[..bytes.len() - 1]).is_err());
        assert!(decode_saved_snapshot_live_assets(&bytes[..bytes.len() - 1]).is_err());
    }

    #[test]
    fn evaluate_probe_match_handles_node_attribution_legacy_and_thresholds() {
        let node_names = vec!["n0".to_string(), "n1".to_string()];
        let names = vec!["wal.flush".to_string(), "raft.commit".to_string()];
        let baseline = vec![vec![(0, 1), (1, 0)], vec![(0, 0), (1, 0)]];
        let targets = vec![2, 1];

        // Below threshold -> None.
        assert!(
            evaluate_probe_match(
                &node_names,
                &names,
                &targets,
                &baseline,
                true,
                100,
                5,
                &baseline,
                &[0, 0],
            )
            .is_none()
        );

        // Node n1 increments wal.flush from 0 -> 1 (total 2 >= target 2) -> attributes n1.
        let cur = vec![vec![(0, 1), (1, 1)], vec![(0, 0), (1, 0)]];
        let hit = evaluate_probe_match(
            &node_names,
            &names,
            &targets,
            &baseline,
            true,
            200,
            6,
            &cur,
            &[0, 0],
        )
        .expect("should match wal.flush");
        assert_eq!(hit.name, "wal.flush");
        assert_eq!(hit.node.as_deref(), Some("n1"));
        assert_eq!(hit.hits, 2);
        assert_eq!(hit.node_hits.get("n0"), Some(&1));
        assert_eq!(hit.node_hits.get("n1"), Some(&1));
        assert_eq!(hit.cluster_ns, 200);
        assert_eq!(hit.cluster_step, 6);

        // Legacy HTTP /probe/ counts only when include_legacy is true.
        assert!(
            evaluate_probe_match(
                &node_names,
                &names,
                &targets,
                &baseline,
                false,
                300,
                7,
                &baseline,
                &[0, 1],
            )
            .is_none()
        );
        let legacy_hit = evaluate_probe_match(
            &node_names,
            &names,
            &targets,
            &baseline,
            true,
            300,
            7,
            &baseline,
            &[0, 1],
        )
        .expect("should match legacy raft.commit");
        assert_eq!(legacy_hit.name, "raft.commit");
        assert_eq!(legacy_hit.node, None);
        assert_eq!(legacy_hit.hits, 1);
        assert!(legacy_hit.node_hits.is_empty());
    }
}
