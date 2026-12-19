//! Deterministic L2 virtual Ethernet switch and fault injector for multi-node
//! Rewind VM clusters.
//!
//! Every frame transmitted by a guest via `PORT_NET_TX` is routed here by
//! Ethernet destination MAC (unicast or broadcast/multicast). Delivery
//! latency, jitter/reordering, packet drops, packet duplication, network
//! partitions (symmetric or asymmetric), heals, and nemesis-driven node
//! crashes/restarts are all pure functions of the switch's seed, virtual
//! timestamps, and frame sequence numbers, so replaying a cluster reproduces
//! the exact same packet deliveries and fault timings every time.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

use serde::{Deserialize, Serialize};

/// Minimum link latency (10 µs) enforced for strict discrete-event lookahead
/// causality: no runnable node ever advances more than `min_latency_ns` ahead
/// of another runnable node, so a packet can never arrive in a peer's past.
pub const MIN_LINK_LATENCY_NS: u64 = 10_000;

/// Default base link latency (1 ms).
pub const DEFAULT_LATENCY_NS: u64 = 1_000_000;

/// Parts-per-million denominator for integer probabilities (no floats in
/// deterministic simulation or manifests).
pub const PPM_SCALE: u32 = 1_000_000;

/// Deterministic locally-administered Ethernet MAC for node `index`.
pub fn mac_for_node(index: usize) -> [u8; 6] {
    let id = (index + 1) as u16;
    [0x02, 0x52, 0x57, 0x00, (id >> 8) as u8, (id & 0xff) as u8]
}

/// Per-directed-link override of latency, jitter, drop, or duplication rate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkOverride {
    pub from: usize,
    pub to: usize,
    pub latency_ns: Option<u64>,
    pub jitter_ns: Option<u64>,
    pub drop_ppm: Option<u32>,
    #[serde(default)]
    pub duplicate_ppm: Option<u32>,
}

/// A deterministic fault scheduled at a specific cluster virtual timestamp
/// (and optionally pinned to a cluster coordinator step for exact interactive
/// replay).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledFault {
    pub at_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_step: Option<u64>,
    pub kind: FaultKind,
}

/// One Linux `evdev` input event triplet (`EV_SYN`, `EV_KEY`, `EV_ABS`, `EV_REL`)
/// injected deterministically into a node's paravirtual HID ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HidEvent {
    #[serde(rename = "type")]
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

pub use rewind_trace::net_log::{
    ClogMode, DropReason, NET_LOG_MAGIC, NET_LOG_VERSION, NetEvent, NetLogReader, NetLogWriter,
    format_mac,
};

/// Kinds of scripted or interactive cluster faults.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FaultKind {
    /// Symmetric network partition: nodes in different groups cannot reach
    /// each other; nodes in the same group can.
    Partition { groups: Vec<Vec<usize>> },
    /// Asymmetric partition: blocks the listed directed `(src, dst)` pairs.
    AsymmetricPartition { blocked: Vec<(usize, usize)> },
    /// Heals all active network partitions.
    Heal,
    /// Heals only the listed directed `(src, dst)` links.
    HealLinks { links: Vec<(usize, usize)> },
    /// Delays (clogs) all packets on directed link `from -> to` until
    /// `until_ns`, queueing them on the switch instead of dropping them
    /// (FoundationDB `clogPair` semantics).
    ClogLink {
        from: usize,
        to: usize,
        until_ns: u64,
    },
    /// Immediately unclogs directed link `from -> to` and releases queued
    /// packets.
    UnclogLink { from: usize, to: usize },
    /// Delays (clogs) packets sent by and/or addressed to `node` until
    /// `until_ns` (FoundationDB `clogInterface` semantics).
    ClogNode {
        node: usize,
        until_ns: u64,
        #[serde(default)]
        mode: ClogMode,
    },
    /// Immediately unclogs all send/recv/link clogs involving `node`.
    UnclogNode { node: usize },
    /// Immediately unclogs all active link and node clogs.
    UnclogAll,
    /// Dynamically updates link parameters for `(from, to)`.
    SetLink {
        from: usize,
        to: usize,
        latency_ns: Option<u64>,
        jitter_ns: Option<u64>,
        drop_ppm: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duplicate_ppm: Option<u32>,
    },
    /// Hard power-off of `node` (drops its VM immediately).
    Crash { node: usize },
    /// Cold reboot of a previously crashed `node`.
    Restart { node: usize },
    /// Freezes `node`'s vCPU (models GC pauses / hypervisor stalls) while
    /// queueing inbound packets until resumed.
    Pause { node: usize },
    /// Resumes a previously paused `node`.
    Resume { node: usize },
    /// Steps `node`'s monotonic virtual clock forward by `delta_ns`.
    StepClock { node: usize, delta_ns: u64 },
    /// Dynamically updates `node`'s clock rate drift (`ppm`) from this point on.
    SetClockDrift { node: usize, drift_ppm: i32 },
    /// Enables or disables the automatic nemesis (quiet / settle phase).
    SetNemesis { enabled: bool },
    /// Turns BUGGIFY on or off in every node's coverage region.
    SetBuggify { enabled: bool },
    /// Configures deterministic disk fault injection on `node`'s virtual disk.
    SetDiskFaults {
        node: usize,
        faults: crate::disk::DiskFaultConfig,
    },
    /// Injects deterministic console input bytes into `node`'s
    /// `/dev/rewind-console` device.
    SendInput { node: usize, data: Vec<u8> },
    /// Injects deterministic Linux `evdev` pointer/keyboard events into `node`'s
    /// paravirtual HID devices (`/dev/input/event0` and `/dev/input/event1`).
    HidEvents { node: usize, events: Vec<HidEvent> },
    /// Releases waiting guest HTTP connections blocked on `http://rewind/barrier/<name>`.
    ControlRelease {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<usize>,
        #[serde(default = "default_http_ok")]
        status: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_type: Option<String>,
        #[serde(default)]
        body: Vec<u8>,
    },
    /// Applies a full [`BranchConfig`] mutation in place (per-node schedule,
    /// RNG reseed, disk faults, switch reconfiguration, BUGGIFY, and
    /// immediate/delayed branch faults) for exact replay of explored lineages.
    ApplyBranch { branch: Box<BranchConfig> },
}

fn default_branch_fault_window() -> std::ops::Range<u64> {
    0..u64::MAX
}

/// Branch perturbation applied when rewinding a warm cluster via
/// `Cluster::rewind_with_branch` or mutating in place via
/// `Cluster::branch_in_place`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchConfig {
    /// New cluster base seed (derives switch RNG seed, buggify seed, and
    /// per-node guest kernel RNG reseeds at the branch step).
    #[serde(default)]
    pub seed: u64,
    /// Schedule seed (`0` = unperturbed, `> 0` = per-node schedule + switch
    /// jitter/nemesis).
    #[serde(default)]
    pub schedule: u64,
    /// Active fault window (cluster virtual nanoseconds).
    #[serde(default = "default_branch_fault_window")]
    pub fault_window: std::ops::Range<u64>,
    /// Optional switch jitter override (ns). When `None` and `schedule != 0`
    /// with base jitter `0`, defaults to 25% of base latency.
    #[serde(default)]
    pub jitter_ns: Option<u64>,
    /// Effective nemesis configuration for this branch (`None` disables nemesis).
    #[serde(default)]
    pub nemesis: Option<NemesisConfig>,
    /// Whether BUGGIFY is on for this branch.
    #[serde(default)]
    pub buggify_enabled: bool,
    /// Optional directed link mutations (latency, jitter, drop, duplication).
    #[serde(default)]
    pub link_overrides: Vec<LinkOverride>,
    /// Optional deterministic disk fault injection applied to all nodes with
    /// virtual disks (each node derives a distinct deterministic seed from
    /// `(disk_faults.seed ^ branch.seed, node_idx)`).
    #[serde(default)]
    pub disk_faults: Option<crate::disk::DiskFaultConfig>,
    /// BUGGIFY sites, by name hash, forced on (`true`) or off where the
    /// guests have already drawn them, after the branch's seed applies.
    #[serde(default)]
    pub force_buggify: Vec<(u64, bool)>,
    /// Immediate cluster faults applied at the branch moment (partition, heal,
    /// pause, clog, crash, clock step) after the switch is reconfigured.
    #[serde(default)]
    pub faults: Vec<FaultKind>,
    /// Delayed cluster faults scheduled relative to the branch moment as
    /// `(delay_ns, kind)` and fired at `cluster_ns + delay_ns`.
    #[serde(default)]
    pub delayed_faults: Vec<(u64, FaultKind)>,
}

impl Default for BranchConfig {
    fn default() -> Self {
        Self {
            seed: 0,
            schedule: 0,
            fault_window: default_branch_fault_window(),
            jitter_ns: None,
            nemesis: None,
            buggify_enabled: false,
            link_overrides: Vec::new(),
            disk_faults: None,
            force_buggify: Vec::new(),
            faults: Vec::new(),
            delayed_faults: Vec::new(),
        }
    }
}

impl BranchConfig {
    /// Rejects recursive `FaultKind::ApplyBranch` nested inside a branch's
    /// immediate or delayed fault lists.
    pub fn validate_no_nested_apply_branch(&self) -> Result<(), &'static str> {
        if self
            .faults
            .iter()
            .any(|k| matches!(k, FaultKind::ApplyBranch { .. }))
        {
            return Err("nested ApplyBranch inside BranchConfig::faults is not allowed");
        }
        if self
            .delayed_faults
            .iter()
            .any(|(_, k)| matches!(k, FaultKind::ApplyBranch { .. }))
        {
            return Err("nested ApplyBranch inside BranchConfig::delayed_faults is not allowed");
        }
        Ok(())
    }
}

fn default_http_ok() -> u16 {
    200
}

fn default_true() -> bool {
    true
}

/// Default max forward clock step when `clock_step_prob_ppm > 0` and
/// `max_clock_step_ns == 0` (500 ms).
pub const DEFAULT_NEMESIS_MAX_CLOCK_STEP_NS: u64 = 500_000_000;
/// Default max absolute clock drift when `clock_drift_prob_ppm > 0` and
/// `max_clock_drift_ppm == 0` (2,000 ppm).
pub const DEFAULT_NEMESIS_MAX_CLOCK_DRIFT_PPM: u32 = 2_000;

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Schedule-seed-driven nemesis configuration for `rewind cluster check`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NemesisConfig {
    /// Virtual time between nemesis evaluation ticks.
    pub tick_ns: u64,
    /// Probability (ppm) on a tick to inject a random partition when none is active.
    pub partition_prob_ppm: u32,
    /// Probability (ppm) on a tick to heal an active partition.
    pub heal_prob_ppm: u32,
    /// Probability (ppm) on a tick to crash an eligible live node.
    pub crash_prob_ppm: u32,
    /// Probability (ppm) on a tick to restart a crashed node.
    pub restart_prob_ppm: u32,
    /// Maximum number of simultaneously crashed nodes.
    pub max_crashed: usize,
    /// Node indices the nemesis is allowed to crash/clog/pause (typically
    /// `service` nodes, never protected nodes or the test `driver`).
    pub eligible_nodes: Vec<usize>,
    /// Probability (ppm) on a tick to clog an eligible node's interface.
    #[serde(default)]
    pub clog_prob_ppm: u32,
    /// Probability (ppm) on a tick to pause an eligible live node (or resume a
    /// paused node).
    #[serde(default)]
    pub pause_prob_ppm: u32,
    /// Probability (ppm) on a tick (when no partition is active) to inject a
    /// one-way asymmetric or bridge partition across eligible nodes.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub asymmetric_partition_prob_ppm: u32,
    /// Probability (ppm) on a tick to inject a forward clock jump on an
    /// eligible live node (`FaultKind::StepClock`).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub clock_step_prob_ppm: u32,
    /// Upper bound in nanoseconds for nemesis clock steps (`0` uses
    /// [`DEFAULT_NEMESIS_MAX_CLOCK_STEP_NS`]).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub max_clock_step_ns: u64,
    /// Probability (ppm) on a tick to change an eligible live node's clock
    /// drift (`FaultKind::SetClockDrift`).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub clock_drift_prob_ppm: u32,
    /// Upper bound in ppm for nemesis clock drift magnitude (`0` uses
    /// [`DEFAULT_NEMESIS_MAX_CLOCK_DRIFT_PPM`]).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub max_clock_drift_ppm: u32,
}

/// Static configuration of the virtual L2 switch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetSwitchConfig {
    pub node_count: usize,
    pub latency_ns: u64,
    pub jitter_ns: u64,
    pub drop_ppm: u32,
    pub duplicate_ppm: u32,
    /// Deterministic PRNG seed (combined with cluster schedule seed).
    pub seed: u64,
    /// Cluster virtual time window `[start, end)` during which stochastic
    /// perturbations (jitter, random drops, duplicates, and nemesis) are active.
    /// `0..u64::MAX` for the whole run; narrowed during `rewind cluster check`
    /// bisection.
    pub fault_window: std::ops::Range<u64>,
    pub links: Vec<LinkOverride>,
    pub faults: Vec<ScheduledFault>,
    pub nemesis: Option<NemesisConfig>,
    /// Virtual IPv4 address for the switch-resident `http://rewind` control
    /// endpoint (typically the last usable host IP in the cluster subnet, e.g.
    /// `10.0.0.254`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_ip: Option<[u8; 4]>,
    /// Static node metadata served by `GET http://rewind/meta`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub control_nodes: Vec<crate::control::ControlNodeMeta>,
    /// Whether BUGGIFY starts on.
    #[serde(default)]
    pub buggify_enabled: bool,
}

impl Default for NetSwitchConfig {
    fn default() -> NetSwitchConfig {
        NetSwitchConfig {
            node_count: 0,
            latency_ns: DEFAULT_LATENCY_NS,
            jitter_ns: 0,
            drop_ppm: 0,
            duplicate_ppm: 0,
            seed: 0,
            fault_window: 0..u64::MAX,
            links: Vec::new(),
            faults: Vec::new(),
            nemesis: None,
            control_ip: None,
            control_nodes: Vec::new(),
            buggify_enabled: false,
        }
    }
}

impl NetSwitchConfig {
    /// The minimum delivery latency across the default link and all link
    /// overrides, clamped to at least [`MIN_LINK_LATENCY_NS`].
    pub fn min_latency_ns(&self) -> u64 {
        let mut min = self.latency_ns;
        for link in &self.links {
            if let Some(l) = link.latency_ns {
                min = min.min(l);
            }
        }
        min.max(MIN_LINK_LATENCY_NS)
    }
}

/// One Ethernet frame currently in flight on the virtual switch.
///
/// Fields are ordered so derived [`Ord`] provides a canonical, commit-order-
/// independent tie-breaking order: earliest `deliver_at_ns`, then earliest
/// `tx_at_ns`, then `(src, tx_seq, dst, dup)`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct InFlightFrame {
    pub deliver_at_ns: u64,
    pub tx_at_ns: u64,
    pub src: usize,
    pub tx_seq: u64,
    pub dst: usize,
    pub dup: u8,
    pub frame: Vec<u8>,
}

/// Action the switch instructs the cluster coordinator to perform on a VM.
/// Result of dispatching a `virtio-vsock` HTTP request on [`NetSwitch`].
pub type VsockHttpOutcome = (Vec<crate::control::ControlSignal>, Vec<(usize, u64, Vec<u8>)>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FaultAction {
    Pause(usize),
    Resume(usize),
    StepClock(usize, u64),
    SetClockDrift(usize, i32),
    SendInput(usize, Vec<u8>),
    HidEvents(usize, Vec<HidEvent>),
    /// BUGGIFY was turned on or off: every node's coverage region takes
    /// the switch's new settings (see [`NetSwitch::buggify`]).
    Buggify,
    /// Deliver an HTTP response over `virtio-vsock` to `(node, conn_id)`.
    VsockResponse(usize, u64, Vec<u8>),
}

/// Inline node lifecycle hooks invoked by [`NetSwitch`] before committing a
/// crash, restart, or disk-fault update to switch state.
pub trait FaultHooks {
    type Error;

    /// Crashes `node`'s VM before the switch records `node` as crashed,
    /// optionally returning a per-crash disk power-loss breakdown.
    fn on_crash(&mut self, node: usize) -> Result<Option<crate::disk::PowerLossOutcome>, Self::Error>;

    /// Restarts crashed `node`'s VM at `at_ns` with the switch's effective
    /// `buggify` settings, returning its new monotonic `boot_count`.
    fn on_restart(
        &mut self,
        at_ns: u64,
        node: usize,
        buggify: crate::coverage::BuggifyConfig,
    ) -> Result<u32, Self::Error>;

    /// Applies `faults` to `node`'s virtual disk in timeline order before
    /// advancing past the scheduled fault (and before any later crash at the
    /// same timestamp).
    fn on_set_disk_faults(
        &mut self,
        _node: usize,
        _faults: crate::disk::DiskFaultConfig,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
}

struct NoopFaultHooks;

impl FaultHooks for NoopFaultHooks {
    type Error = std::convert::Infallible;

    fn on_crash(&mut self, _node: usize) -> Result<Option<crate::disk::PowerLossOutcome>, Self::Error> {
        Ok(None)
    }

    fn on_restart(
        &mut self,
        _at_ns: u64,
        _node: usize,
        _buggify: crate::coverage::BuggifyConfig,
    ) -> Result<u32, Self::Error> {
        Ok(0)
    }
}

/// Cumulative switch counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetStats {
    pub tx_frames: u64,
    pub delivered_frames: u64,
    pub dropped_frames: u64,
    pub duplicated_frames: u64,
    pub partitions: u64,
    pub crashes: u64,
    pub restarts: u64,
    #[serde(default)]
    pub clogs: u64,
    #[serde(default)]
    pub pauses: u64,
}

/// Serializable snapshot of the virtual switch, stored in a cluster keyframe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetSwitchState {
    pub in_flight: Vec<InFlightFrame>,
    pub blocked: BTreeSet<(usize, usize)>,
    pub crashed: BTreeSet<usize>,
    #[serde(default)]
    pub paused: BTreeSet<usize>,
    #[serde(default)]
    pub clogged_links: BTreeMap<(usize, usize), u64>,
    #[serde(default)]
    pub clogged_send: BTreeMap<usize, u64>,
    #[serde(default)]
    pub clogged_recv: BTreeMap<usize, u64>,
    #[serde(default = "default_true")]
    pub nemesis_enabled: bool,
    #[serde(default)]
    pub links: BTreeMap<(usize, usize), LinkOverride>,
    /// Per-source monotonic TX sequence counters (drives stateless link RNG).
    pub src_tx_seq: Vec<u64>,
    /// Cursor into time-scheduled (`at_step.is_none()`) faults.
    pub next_timed_fault_idx: usize,
    /// Cursor into step-pinned (`at_step.is_some()`) interactive faults.
    pub next_pinned_fault_idx: usize,
    pub next_nemesis_ns: u64,
    pub stats: NetStats,
    #[serde(default)]
    pub control_tx_seq: u64,
    #[serde(default)]
    pub control: crate::control::ControlPlaneState,
}

/// Maximum distinct switch-level signatures recorded per run when black-box
/// switch coverage is enabled.
const MAX_SWITCH_COVERAGE_ENTRIES: usize = 512;

/// Zero-guest-cost black-box coverage collected inside [`NetSwitch`].
///
/// Hashes compact inter-node TCP/UDP exchange tuples `(src, dst, proto,
/// normalized ports, tcp flags class, payload size bucket, outcome)` combined
/// with active fault topology (`blocked`, `crashed`, `paused`, `clogged`), plus
/// 2-gram transitions between consecutive distinct exchanges. Preserved across
/// in-RAM cluster checkpoints and never serialized into on-disk `.ckf` files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetSwitchCoverage {
    /// Distinct hashed signatures mapped to `(first_ns, focus_node)`.
    entries: BTreeMap<u64, (u64, u16)>,
    /// Previous non-control exchange signature for 2-gram transition hashing.
    last_sig: Option<u64>,
}

impl NetSwitchCoverage {
    /// Number of distinct switch signatures observed so far.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no switch signatures have been recorded yet.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterates over recorded `(signature_hash, first_ns, focus_node)` tuples.
    pub fn entries(&self) -> impl Iterator<Item = (u64, u64, u16)> + '_ {
        self.entries
            .iter()
            .map(|(&sig, &(first_ns, node))| (sig, first_ns, node))
    }

    fn insert(&mut self, sig: u64, ns: u64, focus_node: u16) {
        if let Some((first_ns, _)) = self.entries.get_mut(&sig) {
            if ns < *first_ns {
                *first_ns = ns;
            }
            return;
        }
        if self.entries.len() < MAX_SWITCH_COVERAGE_ENTRIES {
            self.entries.insert(sig, (ns, focus_node));
        }
    }

    #[allow(clippy::too_many_arguments, reason = "compact frame signature fields")]
    fn record(
        &mut self,
        ns: u64,
        src: usize,
        dst: usize,
        fk: FrameCoverageKey,
        outcome: u8,
        topo_sig: u64,
    ) {
        let mut h = mix64(0x5257_4e45_5431_0001 ^ topo_sig);
        let packed_nodes = ((src as u64) << 16) ^ (dst as u64);
        let packed_meta = (u64::from(fk.proto) << 40)
            | (u64::from(fk.src_port) << 24)
            | (u64::from(fk.dst_port) << 8)
            | u64::from(fk.flags_class);
        let packed_tail = (u64::from(fk.size_bucket) << 8) | u64::from(outcome);
        h = mix64(h ^ packed_nodes.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        h = mix64(h ^ packed_meta.wrapping_mul(0xbf58_476d_1ce4_e5b9));
        let sig = mix64(h ^ packed_tail.wrapping_mul(0x94d0_49bb_1331_11eb));
        let focus = src as u16;
        self.insert(sig, ns, focus);
        // Coarse transition key `(src, dst, proto, outcome, topo_sig)` avoids
        // quadratic 2-gram explosion from payload size variations while still
        // capturing cross-node protocol exchange transitions under faults.
        let coarse = mix64(
            0x5257_4e45_5433_0003
                ^ topo_sig
                ^ packed_nodes.wrapping_mul(0x9e37_79b9_7f4a_7c15)
                ^ ((u64::from(fk.proto) << 8) | u64::from(outcome)),
        );
        if let Some(prev) = self.last_sig
            && prev != coarse
        {
            let ngram = mix64(
                prev ^ 0x5257_4e45_5432_0002 ^ coarse.rotate_left(17) ^ topo_sig.rotate_right(11),
            );
            self.insert(ngram, ns, focus);
        }
        self.last_sig = Some(coarse);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FrameCoverageKey {
    proto: u8,
    src_port: u16,
    dst_port: u16,
    flags_class: u8,
    size_bucket: u8,
}

fn norm_port(port: u16) -> u16 {
    if port >= 32_768 { 0 } else { port }
}

fn payload_size_bucket(len: usize) -> u8 {
    match len {
        0 => 0,
        1..=32 => 1,
        33..=128 => 2,
        129..=512 => 3,
        513..=2048 => 4,
        _ => 5,
    }
}

fn tcp_flags_class(flags: u8) -> u8 {
    if flags & 0x04 != 0 {
        3 // RST
    } else if flags & 0x02 != 0 {
        if flags & 0x10 != 0 { 2 } else { 1 } // SYN+ACK vs SYN
    } else if flags & 0x01 != 0 {
        4 // FIN
    } else {
        5 // ACK / PSH / data
    }
}

/// Extracts a compact protocol key from an Ethernet frame for black-box switch
/// coverage. Validates IP version, declared packet/transport lengths, IPv4
/// fragmentation, and complete TCP/UDP headers so Ethernet padding, truncated
/// packets, and non-initial fragments never produce false switch features.
fn parse_frame_coverage_key(frame: &[u8]) -> Option<FrameCoverageKey> {
    if frame.len() < 14 {
        return None;
    }
    let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    let (proto, l4, l4_end) = match ethertype {
        0x0800 if frame.len() >= 34 => {
            if (frame[14] >> 4) != 4 {
                return None;
            }
            let ihl = usize::from(frame[14] & 0x0f) * 4;
            if ihl < 20 {
                return None;
            }
            let total_len = usize::from(u16::from_be_bytes([frame[16], frame[17]]));
            let l4_end = 14usize.checked_add(total_len)?;
            if total_len < ihl || l4_end > frame.len() {
                return None;
            }
            // Reject non-initial IPv4 fragments (fragment offset != 0), which
            // do not carry an L4 TCP/UDP header at `14 + ihl`.
            let frag = u16::from_be_bytes([frame[20], frame[21]]);
            if (frag & 0x1fff) != 0 {
                return None;
            }
            (frame[23], 14 + ihl, l4_end)
        }
        0x86dd if frame.len() >= 54 => {
            if (frame[14] >> 4) != 6 {
                return None;
            }
            let payload_len = usize::from(u16::from_be_bytes([frame[18], frame[19]]));
            let l4_end = 54usize.checked_add(payload_len)?;
            if l4_end > frame.len() {
                return None;
            }
            (frame[20], 54, l4_end)
        }
        _ => return None,
    };
    match proto {
        6 => {
            if l4.checked_add(20)? > l4_end {
                return None;
            }
            let sp = u16::from_be_bytes([frame[l4], frame[l4 + 1]]);
            let dp = u16::from_be_bytes([frame[l4 + 2], frame[l4 + 3]]);
            let data_off = usize::from(frame[l4 + 12] >> 4) * 4;
            if data_off < 20 || l4.checked_add(data_off)? > l4_end {
                return None;
            }
            let payload_len = l4_end - (l4 + data_off);
            Some(FrameCoverageKey {
                proto,
                src_port: norm_port(sp),
                dst_port: norm_port(dp),
                flags_class: tcp_flags_class(frame[l4 + 13]),
                size_bucket: payload_size_bucket(payload_len),
            })
        }
        17 => {
            if l4.checked_add(8)? > l4_end {
                return None;
            }
            let sp = u16::from_be_bytes([frame[l4], frame[l4 + 1]]);
            let dp = u16::from_be_bytes([frame[l4 + 2], frame[l4 + 3]]);
            let udp_len = usize::from(u16::from_be_bytes([frame[l4 + 4], frame[l4 + 5]]));
            if udp_len < 8 || l4.checked_add(udp_len)? > l4_end {
                return None;
            }
            let payload_len = udp_len - 8;
            Some(FrameCoverageKey {
                proto,
                src_port: norm_port(sp),
                dst_port: norm_port(dp),
                flags_class: 0,
                size_bucket: payload_size_bucket(payload_len),
            })
        }
        _ => None,
    }
}

/// Deterministic L2 Ethernet switch and fault injector.
#[derive(Clone, Debug)]
pub struct NetSwitch {
    config: NetSwitchConfig,
    macs: Vec<[u8; 6]>,
    /// Per-destination min-heaps of in-flight frames (`in_flight[dst]`).
    in_flight: Vec<BinaryHeap<Reverse<InFlightFrame>>>,
    blocked: BTreeSet<(usize, usize)>,
    crashed: BTreeSet<usize>,
    paused: BTreeSet<usize>,
    clogged_links: BTreeMap<(usize, usize), u64>,
    clogged_send: BTreeMap<usize, u64>,
    clogged_recv: BTreeMap<usize, u64>,
    nemesis_enabled: bool,
    links: BTreeMap<(usize, usize), LinkOverride>,
    /// Per-source monotonic TX sequence counters.
    src_tx_seq: Vec<u64>,
    timed_faults: Vec<ScheduledFault>,
    pinned_faults: Vec<ScheduledFault>,
    /// Branch-scheduled dynamic faults `(at_ns, kind)` sorted ascending by
    /// `at_ns` (preserved across in-RAM checkpoints, never persisted in `.ckf`).
    dynamic_faults: Vec<(u64, FaultKind)>,
    next_timed_fault_idx: usize,
    next_pinned_fault_idx: usize,
    next_nemesis_ns: u64,
    stats: NetStats,
    control_tx_seq: u64,
    control: crate::control::ControlPlane,
    last_control_released: usize,
    host_rx: Vec<(u64, usize, Vec<u8>)>,
    /// Opt-in black-box switch coverage (enabled during guided exploration).
    coverage: Option<NetSwitchCoverage>,
    /// Cached `(valid_from_ns, valid_until_ns, topo_sig)` invalidated whenever
    /// fault topology mutates or a query falls outside `[valid_from_ns, valid_until_ns)`
    /// (#1566, #1580).
    cached_topo: Option<(u64, u64, u64)>,
    /// Opt-in trace buffer capturing exact `(at_ns, FaultKind)` actions fired
    /// by stochastic nemesis ticks (used to materialize nemesis lineages for
    /// delta-debugging minimization; never persisted in snapshots).
    record_nemesis_faults: bool,
    recorded_nemesis_faults: Vec<(u64, FaultKind)>,
}

const PURPOSE_DROP: u64 = 1;
const PURPOSE_JITTER: u64 = 2;
const PURPOSE_DUP: u64 = 3;
const PURPOSE_DUP_DELAY: u64 = 4;

const NEMESIS_PART_ROLL: u64 = 1;
const NEMESIS_PART_VICTIM: u64 = 2;
const NEMESIS_HEAL_ROLL: u64 = 3;
const NEMESIS_RESTART_ROLL: u64 = 4;
const NEMESIS_RESTART_PICK: u64 = 5;
const NEMESIS_CRASH_ROLL: u64 = 6;
const NEMESIS_CRASH_PICK: u64 = 7;
const NEMESIS_CLOG_ROLL: u64 = 8;
const NEMESIS_CLOG_PICK: u64 = 9;
const NEMESIS_CLOG_DUR: u64 = 10;
const NEMESIS_PAUSE_ROLL: u64 = 11;
const NEMESIS_PAUSE_PICK: u64 = 12;
const NEMESIS_RESUME_ROLL: u64 = 13;
const NEMESIS_RESUME_PICK: u64 = 14;
const NEMESIS_ASYM_PART_ROLL: u64 = 15;
const NEMESIS_ASYM_PART_VICTIM: u64 = 16;
const NEMESIS_ASYM_PART_SHAPE: u64 = 17;
const NEMESIS_CLOCK_STEP_ROLL: u64 = 18;
const NEMESIS_CLOCK_STEP_PICK: u64 = 19;
const NEMESIS_CLOCK_STEP_DELTA: u64 = 20;
const NEMESIS_CLOCK_DRIFT_ROLL: u64 = 21;
const NEMESIS_CLOCK_DRIFT_PICK: u64 = 22;
const NEMESIS_CLOCK_DRIFT_PPM: u64 = 23;

fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Stateless, commit-order-independent deterministic draw for a single
/// `(src, tx_seq) -> dst` link decision.
fn link_draw(seed: u64, src: usize, tx_seq: u64, dst: usize, purpose: u64) -> u64 {
    let mut h = mix64(seed ^ 0x5257_4c49_4e4b_0001);
    h = mix64(h ^ (src as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    h = mix64(h ^ tx_seq.wrapping_mul(0xbf58_476d_1ce4_e5b9));
    h = mix64(h ^ (dst as u64).wrapping_mul(0x94d0_49bb_1331_11eb));
    mix64(h ^ purpose)
}

/// Stateless deterministic draw for a nemesis tick at `tick_ns`, independent
/// of earlier ticks or `fault_window` bounds.
fn nemesis_draw(seed: u64, tick_ns: u64, purpose: u64) -> u64 {
    let mut h = mix64(seed ^ 0x5257_4e45_4d45_0001);
    h = mix64(h ^ tick_ns);
    mix64(h ^ purpose)
}

fn split_faults(faults: &[ScheduledFault]) -> (Vec<ScheduledFault>, Vec<ScheduledFault>) {
    let mut timed = Vec::new();
    let mut pinned = Vec::new();
    for f in faults {
        if f.at_step.is_some() {
            pinned.push(f.clone());
        } else {
            timed.push(f.clone());
        }
    }
    timed.sort_by_key(|f| f.at_ns);
    pinned.sort_by_key(|f| (f.at_step.unwrap_or(0), f.at_ns));
    (timed, pinned)
}

impl NetSwitch {
    /// Creates a new virtual switch for `config`.
    pub fn new(config: NetSwitchConfig) -> NetSwitch {
        let (timed_faults, pinned_faults) = split_faults(&config.faults);
        let macs = (0..config.node_count).map(mac_for_node).collect();
        let mut links = BTreeMap::new();
        for l in &config.links {
            links.insert((l.from, l.to), l.clone());
        }
        let next_nemesis_ns = config
            .nemesis
            .as_ref()
            .map_or(u64::MAX, |n| n.tick_ns.max(1));
        let node_count = config.node_count;
        let control = crate::control::ControlPlane::new(
            config.control_ip,
            config.control_nodes.clone(),
            config.buggify_enabled,
            config.seed,
        );
        NetSwitch {
            config,
            macs,
            in_flight: (0..node_count).map(|_| BinaryHeap::new()).collect(),
            blocked: BTreeSet::new(),
            crashed: BTreeSet::new(),
            paused: BTreeSet::new(),
            clogged_links: BTreeMap::new(),
            clogged_send: BTreeMap::new(),
            clogged_recv: BTreeMap::new(),
            nemesis_enabled: true,
            links,
            src_tx_seq: vec![0; node_count],
            timed_faults,
            pinned_faults,
            dynamic_faults: Vec::new(),
            next_timed_fault_idx: 0,
            next_pinned_fault_idx: 0,
            next_nemesis_ns,
            stats: NetStats::default(),
            control_tx_seq: 0,
            control,
            last_control_released: 0,
            host_rx: Vec::new(),
            coverage: None,
            cached_topo: None,
            record_nemesis_faults: false,
            recorded_nemesis_faults: Vec::new(),
        }
    }

    /// Restores a switch from a keyframe snapshot.
    pub fn restore(config: NetSwitchConfig, state: NetSwitchState) -> NetSwitch {
        let (timed_faults, pinned_faults) = split_faults(&config.faults);
        let macs = (0..config.node_count).map(mac_for_node).collect();
        let node_count = config.node_count;
        let mut in_flight: Vec<BinaryHeap<Reverse<InFlightFrame>>> =
            (0..node_count).map(|_| BinaryHeap::new()).collect();
        for frame in state.in_flight {
            if frame.dst < node_count {
                in_flight[frame.dst].push(Reverse(frame));
            }
        }
        let links = if state.links.is_empty() && !config.links.is_empty() {
            config
                .links
                .iter()
                .map(|l| ((l.from, l.to), l.clone()))
                .collect()
        } else {
            state.links
        };
        let mut src_tx_seq = state.src_tx_seq;
        src_tx_seq.resize(node_count, 0);
        let control = crate::control::ControlPlane::restore(
            config.control_ip,
            config.control_nodes.clone(),
            config.seed,
            state.control,
        );
        NetSwitch {
            config,
            macs,
            in_flight,
            blocked: state.blocked,
            crashed: state.crashed,
            paused: state.paused,
            clogged_links: state.clogged_links,
            clogged_send: state.clogged_send,
            clogged_recv: state.clogged_recv,
            nemesis_enabled: state.nemesis_enabled,
            links,
            src_tx_seq,
            timed_faults,
            pinned_faults,
            dynamic_faults: Vec::new(),
            next_timed_fault_idx: state.next_timed_fault_idx,
            next_pinned_fault_idx: state.next_pinned_fault_idx,
            next_nemesis_ns: state.next_nemesis_ns,
            stats: state.stats,
            control_tx_seq: state.control_tx_seq,
            control,
            last_control_released: 0,
            host_rx: Vec::new(),
            coverage: None,
            cached_topo: None,
            record_nemesis_faults: false,
            recorded_nemesis_faults: Vec::new(),
        }
    }

    /// Enables or disables recording of concrete faults fired by nemesis ticks,
    /// clearing any previously buffered nemesis faults.
    pub fn set_record_nemesis_faults(&mut self, enabled: bool) {
        self.record_nemesis_faults = enabled;
        self.recorded_nemesis_faults.clear();
    }

    /// Drains and returns all concrete `(at_ns, FaultKind)` faults recorded from
    /// nemesis ticks since [`Self::set_record_nemesis_faults(true)`].
    pub fn take_recorded_nemesis_faults(&mut self) -> Vec<(u64, FaultKind)> {
        std::mem::take(&mut self.recorded_nemesis_faults)
    }

    /// Reconfigures the switch after rewinding to a checkpoint to explore a new
    /// branch with a fresh switch/buggify PRNG seed, fault window, jitter,
    /// nemesis profile, and optional directed link overrides (latency/loss).
    #[allow(clippy::too_many_arguments, reason = "branch mutation parameters")]
    pub fn reconfigure_for_branch(
        &mut self,
        now_ns: u64,
        seed: u64,
        fault_window: std::ops::Range<u64>,
        jitter_ns: Option<u64>,
        nemesis: Option<NemesisConfig>,
        buggify_enabled: bool,
        link_overrides: &[LinkOverride],
    ) {
        self.config.seed = seed;
        self.config.fault_window = fault_window;
        if let Some(j) = jitter_ns {
            self.config.jitter_ns = j;
        }
        self.config.buggify_enabled = buggify_enabled;
        self.control.reseed_buggify(seed, buggify_enabled);
        self.config.nemesis = nemesis;
        if let Some(nem) = &self.config.nemesis {
            self.nemesis_enabled = true;
            let tick = nem.tick_ns.max(1);
            if self.next_nemesis_ns == u64::MAX || self.next_nemesis_ns <= now_ns {
                self.next_nemesis_ns = now_ns.saturating_add(tick);
            }
        } else {
            self.next_nemesis_ns = u64::MAX;
        }
        for l in link_overrides {
            self.links.insert((l.from, l.to), l.clone());
        }
    }

    /// Current effective switch configuration (including any branch mutations).
    pub fn config(&self) -> &NetSwitchConfig {
        &self.config
    }

    /// Captures the switch's full state for a cluster keyframe.
    pub fn snapshot(&self) -> NetSwitchState {
        let mut in_flight: Vec<InFlightFrame> = self
            .in_flight
            .iter()
            .flat_map(|h| h.iter().map(|r| r.0.clone()))
            .collect();
        in_flight.sort();
        NetSwitchState {
            in_flight,
            blocked: self.blocked.clone(),
            crashed: self.crashed.clone(),
            paused: self.paused.clone(),
            clogged_links: self.clogged_links.clone(),
            clogged_send: self.clogged_send.clone(),
            clogged_recv: self.clogged_recv.clone(),
            nemesis_enabled: self.nemesis_enabled,
            links: self.links.clone(),
            src_tx_seq: self.src_tx_seq.clone(),
            next_timed_fault_idx: self.next_timed_fault_idx,
            next_pinned_fault_idx: self.next_pinned_fault_idx,
            next_nemesis_ns: self.next_nemesis_ns,
            stats: self.stats,
            control_tx_seq: self.control_tx_seq,
            control: self.control.snapshot(),
        }
    }

    pub fn control_enabled(&self) -> bool {
        self.control.enabled()
    }

    /// Number of nodes currently marked crashed on this switch.
    pub fn crashed_count(&self) -> usize {
        self.crashed.len()
    }

    /// Virtual IPv4 address of the switch-resident coordinator / host gateway.
    pub fn control_ip(&self) -> Option<[u8; 4]> {
        self.control.ip()
    }

    /// Enables live host-to-guest TCP bridging on non-80 ports of `CONTROL_MAC`
    /// (for read-only fork inspection via `rewind cluster forward`).
    pub fn enable_host_bridge(&mut self, fallback_ip: [u8; 4]) {
        self.control.enable_host_bridge(fallback_ip);
    }

    /// Injects a raw Ethernet frame from the host TCP bridge toward `dst_node`.
    pub fn inject_host_frame(&mut self, base_ns: u64, dst_node: usize, frame: Vec<u8>) {
        self.enqueue_control_frames(vec![(base_ns, dst_node, frame)]);
    }

    /// Drains all guest Ethernet frames received on the host TCP bridge since
    /// the last call.
    pub fn drain_host_rx(&mut self) -> Vec<(u64, usize, Vec<u8>)> {
        std::mem::take(&mut self.host_rx)
    }

    /// Pending branch-scheduled dynamic faults `(at_ns, kind)` sorted by `at_ns`.
    pub fn dynamic_faults(&self) -> &[(u64, FaultKind)] {
        &self.dynamic_faults
    }

    /// Enables black-box switch coverage tracking on this switch.
    pub fn enable_coverage(&mut self) {
        self.coverage.get_or_insert_with(NetSwitchCoverage::default);
    }

    /// Current black-box switch coverage, if enabled.
    pub fn coverage(&self) -> Option<&NetSwitchCoverage> {
        self.coverage.as_ref()
    }

    /// Replaces the switch coverage state (used when rewinding in-RAM checkpoints).
    pub fn set_coverage(&mut self, coverage: Option<NetSwitchCoverage>) {
        self.coverage = coverage;
    }

    /// Canonical 64-bit hash of the active fault topology at `now_ns`
    /// (`0` when no partition, crash, pause, or active clog is present),
    /// cached across unchanged packets within `[valid_from_ns, valid_until_ns)`.
    fn topology_signature(&mut self, now_ns: u64) -> u64 {
        if let Some((valid_from, valid_until, sig)) = self.cached_topo
            && now_ns >= valid_from
            && now_ns < valid_until
        {
            return sig;
        }
        let mut valid_from = 0u64;
        let mut valid_until = u64::MAX;
        let mut has_clog = false;
        for &u in self
            .clogged_links
            .values()
            .chain(self.clogged_send.values())
            .chain(self.clogged_recv.values())
        {
            if u > now_ns {
                has_clog = true;
                valid_until = valid_until.min(u);
            } else {
                valid_from = valid_from.max(u);
            }
        }
        let sig = if self.blocked.is_empty()
            && self.crashed.is_empty()
            && self.paused.is_empty()
            && !has_clog
        {
            0
        } else {
            let mut h = 0x5257_544f_504f_0001u64;
            for &(a, b) in &self.blocked {
                h = mix64(h ^ (((a as u64) << 16) | (b as u64)) ^ 0x1001);
            }
            for &n in &self.crashed {
                h = mix64(h ^ (n as u64) ^ 0x2002);
            }
            for &n in &self.paused {
                h = mix64(h ^ (n as u64) ^ 0x3003);
            }
            if has_clog {
                for (&(a, b), &u) in &self.clogged_links {
                    if u > now_ns {
                        h = mix64(h ^ (((a as u64) << 16) | (b as u64)) ^ 0x4004);
                    }
                }
                for (&n, &u) in &self.clogged_send {
                    if u > now_ns {
                        h = mix64(h ^ (n as u64) ^ 0x5005);
                    }
                }
                for (&n, &u) in &self.clogged_recv {
                    if u > now_ns {
                        h = mix64(h ^ (n as u64) ^ 0x6006);
                    }
                }
            }
            h
        };
        self.cached_topo = Some((valid_from, valid_until, sig));
        sig
    }

    /// Replaces pending dynamic faults (used when rewinding an in-RAM checkpoint).
    pub fn set_dynamic_faults(&mut self, mut faults: Vec<(u64, FaultKind)>) {
        faults.sort_by_key(|(at, _)| *at);
        self.dynamic_faults = faults;
    }

    /// Schedules a dynamic fault at virtual time `at_ns`, preserving FIFO order
    /// among faults sharing the same timestamp.
    pub fn schedule_dynamic_fault(&mut self, at_ns: u64, kind: FaultKind) {
        let pos = self.dynamic_faults.partition_point(|(t, _)| *t <= at_ns);
        self.dynamic_faults.insert(pos, (at_ns, kind));
    }

    /// Disarms all remaining future scheduled faults and nemesis ticks (used
    /// when turning a restored cluster into an interactive read-only fork).
    pub fn disarm_future_faults(&mut self) {
        self.next_timed_fault_idx = self.timed_faults.len();
        self.next_pinned_fault_idx = self.pinned_faults.len();
        self.dynamic_faults.clear();
        self.nemesis_enabled = false;
        self.next_nemesis_ns = u64::MAX;
    }

    /// Fixed one-way latency between a guest and the switch-resident `http://rewind`
    /// control endpoint (used as a causal self-loop lookahead bound).
    pub fn control_latency_ns(&self) -> u64 {
        self.config.latency_ns.max(MIN_LINK_LATENCY_NS)
    }

    /// Number of waiting barrier connections released by the most recent
    /// [`FaultKind::ControlRelease`].
    pub fn last_control_released(&self) -> usize {
        self.last_control_released
    }

    fn enqueue_control_frames(&mut self, frames: Vec<(u64, usize, Vec<u8>)>) {
        let latency = self.control_latency_ns();
        for (base_ns, dst, frame) in frames {
            if dst >= self.config.node_count || self.crashed.contains(&dst) {
                continue;
            }
            let tx_seq = self.control_tx_seq;
            self.control_tx_seq = tx_seq.wrapping_add(1);
            let deliver_at_ns = base_ns.saturating_add(latency);
            self.in_flight[dst].push(Reverse(InFlightFrame {
                deliver_at_ns,
                tx_at_ns: base_ns,
                src: crate::control::CONTROL_SRC_NODE,
                tx_seq,
                dst,
                dup: 0,
                frame,
            }));
        }
    }

    pub fn stats(&self) -> NetStats {
        self.stats
    }

    pub fn min_latency_ns(&self) -> u64 {
        let mut min = self.config.latency_ns;
        for link in self.links.values() {
            if let Some(l) = link.latency_ns {
                min = min.min(l);
            }
        }
        min.max(MIN_LINK_LATENCY_NS)
    }

    /// Minimum delivery latency of directed link `src -> dst`, clamped to at
    /// least [`MIN_LINK_LATENCY_NS`].
    pub fn link_min_latency_ns(&self, src: usize, dst: usize) -> u64 {
        self.links
            .get(&(src, dst))
            .and_then(|l| l.latency_ns)
            .unwrap_or(self.config.latency_ns)
            .max(MIN_LINK_LATENCY_NS)
    }

    /// Maximum base delivery latency across the default link and all link
    /// overrides, clamped to at least [`MIN_LINK_LATENCY_NS`].
    pub fn max_link_latency_ns(&self) -> u64 {
        let mut max = self.config.latency_ns;
        for link in self.links.values() {
            if let Some(l) = link.latency_ns {
                max = max.max(l);
            }
        }
        max.max(MIN_LINK_LATENCY_NS)
    }

    pub fn active_partitions(&self) -> Vec<(usize, usize)> {
        self.blocked.iter().copied().collect()
    }

    pub fn is_crashed(&self, node: usize) -> bool {
        self.crashed.contains(&node)
    }

    pub fn is_paused(&self, node: usize) -> bool {
        self.paused.contains(&node)
    }

    pub fn nemesis_enabled(&self) -> bool {
        self.nemesis_enabled
    }

    pub fn buggify_enabled(&self) -> bool {
        self.control.buggify_enabled()
    }

    /// BUGGIFY's settings, which every node's coverage region holds: on or
    /// off, drawn from the switch's seed, which a branch replaces, so a
    /// branch draws other sites.
    pub fn buggify(&self) -> crate::coverage::BuggifyConfig {
        crate::coverage::BuggifyConfig {
            enabled: self.control.buggify_enabled(),
            seed: self.config.seed,
            ..crate::coverage::BuggifyConfig::default()
        }
    }

    /// BUGGIFY site states drawn through the legacy HTTP `/buggify/<name>`
    /// coordinator endpoint.
    pub fn legacy_buggify_sites(&self) -> &BTreeMap<String, bool> {
        self.control.legacy_buggify_sites()
    }

    /// Probe counts recorded through the legacy HTTP `/probe/<name>`
    /// coordinator endpoint.
    pub fn legacy_probes(&self) -> &BTreeMap<String, u64> {
        self.control.legacy_probes()
    }

    #[cfg(test)]
    pub(crate) fn control_mut(&mut self) -> &mut crate::control::ControlPlane {
        &mut self.control
    }

    fn clog_until(&self, src: usize, dst: usize) -> u64 {
        let mut until = 0u64;
        if let Some(&u) = self.clogged_links.get(&(src, dst)) {
            until = until.max(u);
        }
        if let Some(&u) = self.clogged_send.get(&src) {
            until = until.max(u);
        }
        if let Some(&u) = self.clogged_recv.get(&dst) {
            until = until.max(u);
        }
        until
    }

    fn reschedule_unclogged(&mut self, at_ns: u64, filter: impl Fn(usize, usize) -> bool) {
        for dst in 0..self.in_flight.len() {
            let mut frames: Vec<InFlightFrame> =
                self.in_flight[dst].drain().map(|r| r.0).collect();
            for f in &mut frames {
                if f.src == crate::control::CONTROL_SRC_NODE || !filter(f.src, dst) {
                    continue;
                }
                let base = self.link_min_latency_ns(f.src, dst);
                let min_deliver = at_ns
                    .saturating_add(base)
                    .max(f.tx_at_ns.saturating_add(base))
                    .max(self.clog_until(f.src, dst));
                if f.deliver_at_ns > min_deliver {
                    f.deliver_at_ns = min_deliver;
                }
            }
            for f in frames {
                self.in_flight[dst].push(Reverse(f));
            }
        }
    }

    /// Removes pending vsock barrier waiters for connections closed via
    /// `VSOCK_OP_RST` or device reset on `src`.
    pub fn on_vsock_closed(&mut self, src: usize, closed_conns: &[u64]) {
        if src < self.config.node_count && !closed_conns.is_empty() {
            self.control.prune_vsock_conns(src, closed_conns);
        }
    }

    /// Dispatches one HTTP request received over `virtio-vsock` from `src`.
    pub fn on_vsock_http(
        &mut self,
        now_ns: u64,
        src: usize,
        conn_id: u64,
        req_bytes: &[u8],
    ) -> VsockHttpOutcome {
        if src >= self.config.node_count {
            return (Vec::new(), Vec::new());
        }
        let ctrl_out = self.control.on_vsock_http(now_ns, src, conn_id, req_bytes);
        (ctrl_out.signals, ctrl_out.vsock_responses)
    }

    /// Routes one frame transmitted by `src` at cluster time `now_ns`, returning
    /// any guest signals emitted to the switch's virtual `http://rewind` control
    /// endpoint.
    pub fn on_tx(
        &mut self,
        now_ns: u64,
        src: usize,
        frame: Vec<u8>,
        events: &mut Vec<NetEvent>,
    ) -> Vec<crate::control::ControlSignal> {
        if frame.len() < 14 || src >= self.config.node_count {
            return Vec::new();
        }
        let tx_seq = self.src_tx_seq[src];
        self.src_tx_seq[src] = tx_seq.wrapping_add(1);
        self.stats.tx_frames += 1;
        let dst_mac: [u8; 6] = [frame[0], frame[1], frame[2], frame[3], frame[4], frame[5]];
        events.push(NetEvent::Tx {
            ns: now_ns,
            src,
            dst_mac: format_mac(dst_mac),
            len: frame.len(),
            frame_hash: hash_frame(&frame),
            summary: summarize_frame(&frame),
        });

        let mut signals = Vec::new();
        if self.control.enabled() {
            let ctrl_out = self.control.on_frame(now_ns, src, &frame);
            if !ctrl_out.frames.is_empty() {
                self.enqueue_control_frames(ctrl_out.frames);
            }
            if !ctrl_out.host_rx.is_empty() {
                self.host_rx.extend(ctrl_out.host_rx);
            }
            signals = ctrl_out.signals;
            if dst_mac == crate::control::CONTROL_MAC {
                return signals;
            }
        }

        let is_broadcast_or_multicast = dst_mac == [0xff; 6] || (dst_mac[0] & 1) != 0;
        let destinations: Vec<usize> = if is_broadcast_or_multicast {
            (0..self.config.node_count)
                .filter(|&i| i != src)
                .collect()
        } else {
            self.macs
                .iter()
                .enumerate()
                .filter(|&(i, m)| i != src && *m == dst_mac)
                .map(|(i, _)| i)
                .collect()
        };

        let in_window = self.config.fault_window.contains(&now_ns);
        let seed = self.config.seed;
        let cov_key = self
            .coverage
            .as_ref()
            .and_then(|_| parse_frame_coverage_key(&frame));
        let topo_sig = if cov_key.is_some() {
            self.topology_signature(now_ns)
        } else {
            0
        };

        for dst in destinations {
            if self.crashed.contains(&dst) {
                self.stats.dropped_frames += 1;
                if let (Some(cov), Some(fk)) = (&mut self.coverage, cov_key) {
                    cov.record(now_ns, src, dst, fk, 1, topo_sig);
                }
                events.push(NetEvent::Drop {
                    ns: now_ns,
                    src,
                    dst,
                    len: frame.len(),
                    reason: DropReason::NodeCrashed,
                });
                continue;
            }
            if self.blocked.contains(&(src, dst)) {
                self.stats.dropped_frames += 1;
                if let (Some(cov), Some(fk)) = (&mut self.coverage, cov_key) {
                    cov.record(now_ns, src, dst, fk, 2, topo_sig);
                }
                events.push(NetEvent::Drop {
                    ns: now_ns,
                    src,
                    dst,
                    len: frame.len(),
                    reason: DropReason::Partitioned,
                });
                continue;
            }

            let link = self.links.get(&(src, dst));
            let base_latency = link
                .and_then(|l| l.latency_ns)
                .unwrap_or(self.config.latency_ns)
                .max(MIN_LINK_LATENCY_NS);
            let jitter = if in_window {
                link.and_then(|l| l.jitter_ns)
                    .unwrap_or(self.config.jitter_ns)
            } else {
                0
            };
            let drop_ppm = if in_window {
                link.and_then(|l| l.drop_ppm)
                    .unwrap_or(self.config.drop_ppm)
            } else {
                0
            };
            let dup_ppm = if in_window {
                link.and_then(|l| l.duplicate_ppm)
                    .unwrap_or(self.config.duplicate_ppm)
            } else {
                0
            };

            if drop_ppm > 0 {
                let draw = (link_draw(seed, src, tx_seq, dst, PURPOSE_DROP)
                    % u64::from(PPM_SCALE)) as u32;
                if draw < drop_ppm {
                    self.stats.dropped_frames += 1;
                    if let (Some(cov), Some(fk)) = (&mut self.coverage, cov_key) {
                        cov.record(now_ns, src, dst, fk, 3, topo_sig);
                    }
                    events.push(NetEvent::Drop {
                        ns: now_ns,
                        src,
                        dst,
                        len: frame.len(),
                        reason: DropReason::RandomDrop,
                    });
                    continue;
                }
            }

            let jitter_draw = if jitter > 0 {
                link_draw(seed, src, tx_seq, dst, PURPOSE_JITTER) % (jitter + 1)
            } else {
                0
            };
            let raw_deliver_ns = now_ns
                .saturating_add(base_latency)
                .saturating_add(jitter_draw);
            let clog_until = self.clog_until(src, dst);
            let deliver_at_ns = raw_deliver_ns.max(clog_until);
            if let (Some(cov), Some(fk)) = (&mut self.coverage, cov_key) {
                let outcome = if clog_until > raw_deliver_ns { 4 } else { 0 };
                cov.record(now_ns, src, dst, fk, outcome, topo_sig);
            }
            self.in_flight[dst].push(Reverse(InFlightFrame {
                deliver_at_ns,
                tx_at_ns: now_ns,
                src,
                tx_seq,
                dst,
                dup: 0,
                frame: frame.clone(),
            }));

            if dup_ppm > 0 {
                let draw = (link_draw(seed, src, tx_seq, dst, PURPOSE_DUP)
                    % u64::from(PPM_SCALE)) as u32;
                if draw < dup_ppm {
                    let extra = if jitter > 0 {
                        (link_draw(seed, src, tx_seq, dst, PURPOSE_DUP_DELAY) % (jitter + 1))
                            .max(1)
                    } else {
                        base_latency
                    };
                    self.stats.duplicated_frames += 1;
                    events.push(NetEvent::Duplicate {
                        ns: now_ns,
                        src,
                        dst,
                        len: frame.len(),
                        extra_delay_ns: extra,
                    });
                    self.in_flight[dst].push(Reverse(InFlightFrame {
                        deliver_at_ns: deliver_at_ns.saturating_add(extra),
                        tx_at_ns: now_ns,
                        src,
                        tx_seq,
                        dst,
                        dup: 1,
                        frame: frame.clone(),
                    }));
                }
            }
        }
        signals
    }

    /// Earliest delivery timestamp of any in-flight frame across all destinations.
    pub fn next_delivery_ns(&self) -> Option<u64> {
        self.in_flight
            .iter()
            .filter_map(|h| h.peek().map(|r| r.0.deliver_at_ns))
            .min()
    }

    /// Earliest delivery timestamp of any in-flight frame addressed to `dst` ($O(1)$).
    pub fn next_delivery_for(&self, dst: usize) -> Option<u64> {
        self.in_flight.get(dst)?.peek().map(|r| r.0.deliver_at_ns)
    }

    /// Pops all frames addressed to `dst` whose `deliver_at_ns <= up_to_ns`,
    /// in canonical [`InFlightFrame`] order.
    pub fn pop_due_frames_for(&mut self, dst: usize, up_to_ns: u64) -> Vec<InFlightFrame> {
        let mut due = Vec::new();
        let Some(heap) = self.in_flight.get_mut(dst) else {
            return due;
        };
        while let Some(Reverse(top)) = heap.peek() {
            if top.deliver_at_ns > up_to_ns {
                break;
            }
            if let Some(Reverse(frame)) = heap.pop() {
                due.push(frame);
            }
        }
        due
    }

    /// Pops all frames across all destinations whose `deliver_at_ns <= up_to_ns`,
    /// sorted in canonical [`InFlightFrame`] order.
    pub fn pop_due_frames(&mut self, up_to_ns: u64) -> Vec<InFlightFrame> {
        let mut due = Vec::new();
        for heap in &mut self.in_flight {
            while let Some(Reverse(top)) = heap.peek() {
                if top.deliver_at_ns > up_to_ns {
                    break;
                }
                if let Some(Reverse(frame)) = heap.pop() {
                    due.push(frame);
                }
            }
        }
        due.sort();
        due
    }

    /// Records a successful delivery at `delivered_at_ns` in stats & events.
    pub fn note_delivered_at(
        &mut self,
        delivered_at_ns: u64,
        frame: &InFlightFrame,
        events: &mut Vec<NetEvent>,
    ) {
        self.stats.delivered_frames += 1;
        events.push(NetEvent::Deliver {
            ns: delivered_at_ns,
            src: frame.src,
            dst: frame.dst,
            len: frame.frame.len(),
            latency_ns: delivered_at_ns.saturating_sub(frame.tx_at_ns),
        });
    }

    /// Records a successful delivery at the frame's scheduled timestamp.
    pub fn note_delivered(&mut self, frame: &InFlightFrame, events: &mut Vec<NetEvent>) {
        self.note_delivered_at(frame.deliver_at_ns, frame, events);
    }

    /// Records a drop of an already in-flight frame (e.g., destination crashed
    /// or was partitioned after transmission, or RX ring overflowed).
    pub fn note_dropped(
        &mut self,
        now_ns: u64,
        frame: &InFlightFrame,
        reason: DropReason,
        events: &mut Vec<NetEvent>,
    ) {
        self.stats.dropped_frames += 1;
        events.push(NetEvent::Drop {
            ns: now_ns,
            src: frame.src,
            dst: frame.dst,
            len: frame.frame.len(),
            reason,
        });
    }

    /// Whether a frame from `src` to `dst` is currently blocked by a partition.
    pub fn is_blocked(&self, src: usize, dst: usize) -> bool {
        self.blocked.contains(&(src, dst))
    }

    /// Deterministically sorted `(node_idx, barrier_name)` pairs for every
    /// guest currently blocked on `http://rewind/barrier/<name>`.
    pub fn waiting_barriers(&self) -> Vec<(usize, String)> {
        self.control.waiting_barriers()
    }

    /// Whether any Ethernet frame is currently in flight on the switch.
    pub fn has_in_flight_frames(&self) -> bool {
        self.in_flight.iter().any(|h| !h.is_empty())
    }

    /// Whether any timed fault, nemesis tick, or ready pinned fault is pending.
    pub fn has_pending_faults(&self, cluster_step: u64) -> bool {
        self.next_timed_fault_ns().is_some()
            || self.next_ready_pinned_fault_ns(cluster_step).is_some()
    }

    /// Earliest timestamp of any upcoming time-scheduled fault (`at_step.is_none()`)
    /// or active nemesis tick. Step-pinned interactive faults are tracked on a
    /// separate cursor so they never alter replay horizons.
    pub fn next_timed_fault_ns(&self) -> Option<u64> {
        let scripted = self
            .timed_faults
            .get(self.next_timed_fault_idx)
            .map(|f| f.at_ns);
        let dynamic = self.dynamic_faults.first().map(|(at, _)| *at);
        let nemesis = self
            .config
            .nemesis
            .as_ref()
            .filter(|_| self.nemesis_enabled && self.next_nemesis_ns < self.config.fault_window.end)
            .map(|_| self.next_nemesis_ns);
        [scripted, dynamic, nemesis].into_iter().flatten().min()
    }

    /// Timestamp of the next step-pinned interactive fault whose step
    /// prerequisite (`cluster_step >= at_step`) is already satisfied.
    pub fn next_ready_pinned_fault_ns(&self, cluster_step: u64) -> Option<u64> {
        self.pinned_faults
            .get(self.next_pinned_fault_idx)
            .filter(|f| f.at_step.is_some_and(|s| cluster_step >= s))
            .map(|f| f.at_ns)
    }

    /// Whether the next step-pinned interactive fault is due at
    /// `(cluster_ns, cluster_step)`.
    pub fn has_due_pinned_fault(&self, cluster_ns: u64, cluster_step: u64) -> bool {
        self.peek_next_due_pinned_fault(cluster_ns, cluster_step)
            .is_some()
    }

    /// Returns the next due step-pinned interactive fault without consuming it,
    /// so cluster-wide faults like [`FaultKind::ApplyBranch`] can execute
    /// transactionally before advancing `next_pinned_fault_idx`.
    pub fn peek_next_due_pinned_fault(
        &self,
        cluster_ns: u64,
        cluster_step: u64,
    ) -> Option<&ScheduledFault> {
        self.pinned_faults
            .get(self.next_pinned_fault_idx)
            .filter(|f| f.at_step.is_some_and(|s| cluster_step >= s) && cluster_ns >= f.at_ns)
    }

    /// Marks the currently peeked step-pinned interactive fault as consumed.
    pub fn consume_next_pinned_fault(&mut self) {
        if self.next_pinned_fault_idx < self.pinned_faults.len() {
            self.next_pinned_fault_idx += 1;
        }
    }

    /// Fires at most one due step-pinned interactive fault at
    /// `(cluster_ns, cluster_step)`, running `hooks` inline before committing
    /// any `FaultKind::Crash` or `FaultKind::Restart` to switch state.
    pub fn fire_next_pinned_fault_with<H: FaultHooks>(
        &mut self,
        cluster_ns: u64,
        cluster_step: u64,
        events: &mut Vec<NetEvent>,
        hooks: &mut H,
    ) -> Result<Option<(u64, Vec<FaultAction>)>, H::Error> {
        let Some(fault) = self.pinned_faults.get(self.next_pinned_fault_idx).cloned() else {
            return Ok(None);
        };
        let Some(step) = fault.at_step else {
            return Ok(None);
        };
        if cluster_step < step || cluster_ns < fault.at_ns {
            return Ok(None);
        }
        let mut actions = Vec::new();
        self.apply_fault(fault.at_ns, &fault.kind, events, &mut actions, hooks)?;
        self.next_pinned_fault_idx += 1;
        Ok(Some((fault.at_ns, actions)))
    }

    /// Fires at most one due step-pinned interactive fault at
    /// `(cluster_ns, cluster_step)`, returning its timestamp and any VM actions.
    pub fn fire_next_pinned_fault(
        &mut self,
        cluster_ns: u64,
        cluster_step: u64,
        events: &mut Vec<NetEvent>,
    ) -> Option<(u64, Vec<FaultAction>)> {
        let Ok(res) =
            self.fire_next_pinned_fault_with(cluster_ns, cluster_step, events, &mut NoopFaultHooks);
        res
    }

    /// Returns the next due scripted timed fault if it is a
    /// [`FaultKind::ApplyBranch`], without consuming it, so the cluster can
    /// execute the branch inline before advancing `next_timed_fault_idx` or
    /// running later faults at `<= up_to_ns`.
    pub fn peek_next_due_timed_apply_branch(&self, up_to_ns: u64) -> Option<Box<BranchConfig>> {
        self.timed_faults
            .get(self.next_timed_fault_idx)
            .filter(|f| f.at_ns <= up_to_ns)
            .and_then(|f| match &f.kind {
                FaultKind::ApplyBranch { branch } => Some(branch.clone()),
                _ => None,
            })
    }

    /// Marks the currently peeked scripted timed fault as consumed.
    pub fn consume_next_timed_fault(&mut self) {
        if self.next_timed_fault_idx < self.timed_faults.len() {
            self.next_timed_fault_idx += 1;
        }
    }

    /// Fires all time-scheduled faults and nemesis ticks due at or before
    /// `up_to_ns`, running `hooks` inline before committing each fault to
    /// switch state and appending committed `(at_ns, FaultAction)` pairs into
    /// `actions` so an error on a later fault preserves the completed prefix.
    /// Stops immediately (without advancing `next_timed_fault_idx` or running
    /// dynamic faults/nemesis) upon encountering a due
    /// [`FaultKind::ApplyBranch`], so the cluster executes the branch in exact
    /// timeline order before any subsequent fault at `<= up_to_ns`.
    pub fn fire_due_timed_faults_with<H: FaultHooks>(
        &mut self,
        up_to_ns: u64,
        events: &mut Vec<NetEvent>,
        actions: &mut Vec<(u64, FaultAction)>,
        hooks: &mut H,
    ) -> Result<(), H::Error> {
        // 1. Time-scheduled scripted faults
        while let Some(fault) = self.timed_faults.get(self.next_timed_fault_idx).cloned() {
            if fault.at_ns > up_to_ns {
                break;
            }
            if matches!(fault.kind, FaultKind::ApplyBranch { .. }) {
                return Ok(());
            }
            let mut fault_actions = Vec::new();
            self.apply_fault(fault.at_ns, &fault.kind, events, &mut fault_actions, hooks)?;
            self.next_timed_fault_idx += 1;
            for a in fault_actions {
                actions.push((fault.at_ns, a));
            }
        }

        // 1b. Branch-scheduled dynamic faults
        let max_crashed = self.config.nemesis.as_ref().map(|n| n.max_crashed);
        while let Some((at_ns, kind)) = self.dynamic_faults.first().cloned() {
            if at_ns > up_to_ns {
                break;
            }
            if matches!(kind, FaultKind::Crash { .. })
                && max_crashed.is_some_and(|cap| self.crashed.len() >= cap)
            {
                self.dynamic_faults.remove(0);
                continue;
            }
            let mut fault_actions = Vec::new();
            self.apply_fault(at_ns, &kind, events, &mut fault_actions, hooks)?;
            self.dynamic_faults.remove(0);
            for a in fault_actions {
                actions.push((at_ns, a));
            }
        }

        // 2. Schedule-driven nemesis ticks (skipped while disabled via SetNemesis)
        if self.nemesis_enabled
            && let Some(nem) = self.config.nemesis.clone()
        {
            let tick = nem.tick_ns.max(1);
            while self.nemesis_enabled && self.next_nemesis_ns <= up_to_ns {
                let t = self.next_nemesis_ns;
                if t >= self.config.fault_window.end {
                    self.next_nemesis_ns = u64::MAX;
                    break;
                }
                if !self.config.fault_window.contains(&t) {
                    self.next_nemesis_ns = t.saturating_add(tick);
                    continue;
                }
                let mut tick_actions = Vec::new();
                self.run_nemesis_tick(t, &nem, events, &mut tick_actions, hooks)?;
                self.next_nemesis_ns = t.saturating_add(tick);
                for a in tick_actions {
                    actions.push((t, a));
                }
                if self.next_nemesis_ns == u64::MAX {
                    break;
                }
            }
        }

        Ok(())
    }

    /// Fires all time-scheduled faults and nemesis ticks due at or before
    /// `up_to_ns`, returning `(at_ns, FaultAction)` pairs for VM actions.
    pub fn fire_due_timed_faults(
        &mut self,
        up_to_ns: u64,
        events: &mut Vec<NetEvent>,
    ) -> Vec<(u64, FaultAction)> {
        let mut actions = Vec::new();
        let Ok(()) =
            self.fire_due_timed_faults_with(up_to_ns, events, &mut actions, &mut NoopFaultHooks);
        actions
    }

    /// Immediately applies an interactive fault at virtual time `at_ns`,
    /// running `hooks` inline before committing any `FaultKind::Crash` or
    /// `FaultKind::Restart` to switch state.
    pub fn apply_immediate_fault_with<H: FaultHooks>(
        &mut self,
        at_ns: u64,
        kind: &FaultKind,
        events: &mut Vec<NetEvent>,
        hooks: &mut H,
    ) -> Result<Vec<FaultAction>, H::Error> {
        let mut actions = Vec::new();
        self.apply_fault(at_ns, kind, events, &mut actions, hooks)?;
        Ok(actions)
    }

    /// Immediately applies an interactive fault at virtual time `at_ns`.
    pub fn apply_immediate_fault(
        &mut self,
        at_ns: u64,
        kind: &FaultKind,
        events: &mut Vec<NetEvent>,
    ) -> Vec<FaultAction> {
        let Ok(res) = self.apply_immediate_fault_with(at_ns, kind, events, &mut NoopFaultHooks);
        res
    }

    fn apply_fault<H: FaultHooks>(
        &mut self,
        at_ns: u64,
        kind: &FaultKind,
        events: &mut Vec<NetEvent>,
        actions: &mut Vec<FaultAction>,
        hooks: &mut H,
    ) -> Result<(), H::Error> {
        self.cached_topo = None;
        match kind {
            FaultKind::Partition { groups } => {
                self.blocked.clear();
                for (gi, g1) in groups.iter().enumerate() {
                    for (gj, g2) in groups.iter().enumerate() {
                        if gi == gj {
                            continue;
                        }
                        for &a in g1 {
                            for &b in g2 {
                                self.blocked.insert((a, b));
                            }
                        }
                    }
                }
                self.stats.partitions += 1;
                events.push(NetEvent::Partition {
                    ns: at_ns,
                    blocked_pairs: self.blocked.len(),
                    asymmetric: false,
                });
            }
            FaultKind::AsymmetricPartition { blocked } => {
                self.blocked.clear();
                for &(a, b) in blocked {
                    if a != b && a < self.config.node_count && b < self.config.node_count {
                        self.blocked.insert((a, b));
                    }
                }
                self.stats.partitions += 1;
                events.push(NetEvent::Partition {
                    ns: at_ns,
                    blocked_pairs: self.blocked.len(),
                    asymmetric: true,
                });
            }
            FaultKind::Heal => {
                if !self.blocked.is_empty() {
                    self.blocked.clear();
                    events.push(NetEvent::Heal { ns: at_ns });
                }
            }
            FaultKind::HealLinks { links } => {
                let mut changed = false;
                for &(a, b) in links {
                    if self.blocked.remove(&(a, b)) {
                        changed = true;
                    }
                }
                if changed {
                    events.push(NetEvent::Heal { ns: at_ns });
                }
            }
            FaultKind::SetLink {
                from,
                to,
                latency_ns,
                jitter_ns,
                drop_ppm,
                duplicate_ppm,
            } => {
                if *from < self.config.node_count && *to < self.config.node_count && from != to {
                    let entry = self
                        .links
                        .entry((*from, *to))
                        .or_insert_with(|| LinkOverride {
                            from: *from,
                            to: *to,
                            latency_ns: None,
                            jitter_ns: None,
                            drop_ppm: None,
                            duplicate_ppm: None,
                        });
                    if let Some(l) = latency_ns {
                        entry.latency_ns = Some((*l).max(MIN_LINK_LATENCY_NS));
                    }
                    if let Some(j) = jitter_ns {
                        entry.jitter_ns = Some(*j);
                    }
                    if let Some(d) = drop_ppm {
                        entry.drop_ppm = Some((*d).min(PPM_SCALE));
                    }
                    if let Some(dup) = duplicate_ppm {
                        entry.duplicate_ppm = Some((*dup).min(PPM_SCALE));
                    }
                    events.push(NetEvent::LinkUpdated {
                        ns: at_ns,
                        from: *from,
                        to: *to,
                        latency_ns: entry.latency_ns.unwrap_or(self.config.latency_ns),
                        jitter_ns: entry.jitter_ns.unwrap_or(self.config.jitter_ns),
                        drop_ppm: entry.drop_ppm.unwrap_or(self.config.drop_ppm),
                        duplicate_ppm: entry.duplicate_ppm.unwrap_or(self.config.duplicate_ppm),
                    });
                }
            }
            FaultKind::ClogLink { from, to, until_ns } => {
                if *from < self.config.node_count && *to < self.config.node_count && from != to {
                    self.clogged_links.insert((*from, *to), *until_ns);
                    self.stats.clogs += 1;
                    events.push(NetEvent::Clog {
                        ns: at_ns,
                        from: Some(*from),
                        to: Some(*to),
                        until_ns: *until_ns,
                        mode: ClogMode::All,
                    });
                }
            }
            FaultKind::UnclogLink { from, to } => {
                if self.clogged_links.remove(&(*from, *to)).is_some() {
                    let f = *from;
                    let t = *to;
                    self.reschedule_unclogged(at_ns, |src, dst| src == f && dst == t);
                    events.push(NetEvent::Unclog {
                        ns: at_ns,
                        from: Some(f),
                        to: Some(t),
                    });
                }
            }
            FaultKind::ClogNode {
                node,
                until_ns,
                mode,
            } => {
                if *node < self.config.node_count {
                    match mode {
                        ClogMode::All => {
                            self.clogged_send.insert(*node, *until_ns);
                            self.clogged_recv.insert(*node, *until_ns);
                        }
                        ClogMode::Send => {
                            self.clogged_send.insert(*node, *until_ns);
                        }
                        ClogMode::Recv => {
                            self.clogged_recv.insert(*node, *until_ns);
                        }
                    }
                    self.stats.clogs += 1;
                    events.push(NetEvent::Clog {
                        ns: at_ns,
                        from: Some(*node),
                        to: None,
                        until_ns: *until_ns,
                        mode: *mode,
                    });
                }
            }
            FaultKind::UnclogNode { node } => {
                let n = *node;
                let mut changed = false;
                if self.clogged_send.remove(&n).is_some() {
                    changed = true;
                }
                if self.clogged_recv.remove(&n).is_some() {
                    changed = true;
                }
                let prev_len = self.clogged_links.len();
                self.clogged_links.retain(|&(src, dst), _| src != n && dst != n);
                if self.clogged_links.len() != prev_len {
                    changed = true;
                }
                if changed {
                    self.reschedule_unclogged(at_ns, |src, dst| src == n || dst == n);
                    events.push(NetEvent::Unclog {
                        ns: at_ns,
                        from: Some(n),
                        to: None,
                    });
                }
            }
            FaultKind::UnclogAll => {
                if !self.clogged_links.is_empty()
                    || !self.clogged_send.is_empty()
                    || !self.clogged_recv.is_empty()
                {
                    self.clogged_links.clear();
                    self.clogged_send.clear();
                    self.clogged_recv.clear();
                    self.reschedule_unclogged(at_ns, |_, _| true);
                    events.push(NetEvent::Unclog {
                        ns: at_ns,
                        from: None,
                        to: None,
                    });
                }
            }
            FaultKind::Crash { node } => {
                if *node < self.config.node_count && !self.crashed.contains(node) {
                    let power_loss = hooks.on_crash(*node)?;
                    self.crashed.insert(*node);
                    self.paused.remove(node);
                    self.control.drop_node(*node);
                    self.stats.crashes += 1;
                    events.push(NetEvent::NodeCrash {
                        ns: at_ns,
                        node: *node,
                    });
                    if let Some(pl) = power_loss
                        && pl.has_effect()
                    {
                        events.push(NetEvent::DiskPowerLoss {
                            ns: at_ns,
                            node: *node,
                            dirty_dropped: pl.dirty_dropped,
                            partial_flushed: pl.partial_flushed,
                            torn_sectors: pl.torn_sectors,
                        });
                    }
                }
            }
            FaultKind::Restart { node } => {
                if *node < self.config.node_count && self.crashed.contains(node) {
                    let boot_count = hooks.on_restart(at_ns, *node, self.buggify())?;
                    self.crashed.remove(node);
                    self.paused.remove(node);
                    self.stats.restarts += 1;
                    events.push(NetEvent::NodeRestart {
                        ns: at_ns,
                        node: *node,
                        boot_count,
                    });
                }
            }
            FaultKind::Pause { node } => {
                if *node < self.config.node_count
                    && !self.crashed.contains(node)
                    && self.paused.insert(*node)
                {
                    self.stats.pauses += 1;
                    events.push(NetEvent::NodePause {
                        ns: at_ns,
                        node: *node,
                    });
                    actions.push(FaultAction::Pause(*node));
                }
            }
            FaultKind::Resume { node } => {
                if *node < self.config.node_count
                    && !self.crashed.contains(node)
                    && self.paused.remove(node)
                {
                    events.push(NetEvent::NodeResume {
                        ns: at_ns,
                        node: *node,
                    });
                    actions.push(FaultAction::Resume(*node));
                }
            }
            FaultKind::StepClock { node, delta_ns } => {
                if *node < self.config.node_count && !self.crashed.contains(node) && *delta_ns > 0 {
                    events.push(NetEvent::ClockStep {
                        ns: at_ns,
                        node: *node,
                        delta_ns: *delta_ns,
                    });
                    actions.push(FaultAction::StepClock(*node, *delta_ns));
                }
            }
            FaultKind::SetClockDrift { node, drift_ppm } => {
                if *node < self.config.node_count && !self.crashed.contains(node) {
                    events.push(NetEvent::ClockDrift {
                        ns: at_ns,
                        node: *node,
                        drift_ppm: *drift_ppm,
                    });
                    actions.push(FaultAction::SetClockDrift(*node, *drift_ppm));
                }
            }
            FaultKind::SetNemesis { enabled } => {
                if self.nemesis_enabled != *enabled {
                    self.nemesis_enabled = *enabled;
                    if *enabled
                        && let Some(nem) = &self.config.nemesis
                    {
                        let tick = nem.tick_ns.max(1);
                        if self.next_nemesis_ns <= at_ns {
                            self.next_nemesis_ns = at_ns.saturating_add(tick);
                        }
                    }
                    events.push(NetEvent::NemesisToggled {
                        ns: at_ns,
                        enabled: *enabled,
                    });
                }
            }
            FaultKind::SetBuggify { enabled } => {
                if self.control.buggify_enabled() != *enabled {
                    self.control.set_buggify(*enabled);
                    events.push(NetEvent::BuggifyToggled {
                        ns: at_ns,
                        enabled: *enabled,
                    });
                    actions.push(FaultAction::Buggify);
                }
            }
            FaultKind::SetDiskFaults { node, faults } => {
                if *node < self.config.node_count {
                    hooks.on_set_disk_faults(*node, *faults)?;
                }
            }
            FaultKind::SendInput { node, data } => {
                if *node < self.config.node_count
                    && !self.crashed.contains(node)
                    && !data.is_empty()
                {
                    actions.push(FaultAction::SendInput(*node, data.clone()));
                }
            }
            FaultKind::HidEvents { node, events } => {
                if *node < self.config.node_count
                    && !self.crashed.contains(node)
                    && !events.is_empty()
                {
                    actions.push(FaultAction::HidEvents(*node, events.clone()));
                }
            }
            FaultKind::ControlRelease {
                name,
                node,
                status,
                content_type,
                body,
            } => {
                let ctype = content_type
                    .as_deref()
                    .unwrap_or("text/plain; charset=utf-8");
                let out = self
                    .control
                    .release_barrier(at_ns, name, *node, *status, ctype, body);
                self.last_control_released = out.released;
                self.enqueue_control_frames(out.frames);
                for (target, conn_id, resp) in out.vsock_responses {
                    actions.push(FaultAction::VsockResponse(target, conn_id, resp));
                }
            }
            FaultKind::ApplyBranch { .. } => {
                // Handled inline by `Cluster` before invoking `NetSwitch::apply_fault`.
            }
        }
        Ok(())
    }

    fn apply_nemesis_fault<H: FaultHooks>(
        &mut self,
        at_ns: u64,
        kind: FaultKind,
        events: &mut Vec<NetEvent>,
        actions: &mut Vec<FaultAction>,
        hooks: &mut H,
    ) -> Result<(), H::Error> {
        self.apply_fault(at_ns, &kind, events, actions, hooks)?;
        if self.record_nemesis_faults {
            self.recorded_nemesis_faults.push((at_ns, kind));
        }
        Ok(())
    }

    fn run_nemesis_tick<H: FaultHooks>(
        &mut self,
        at_ns: u64,
        nem: &NemesisConfig,
        events: &mut Vec<NetEvent>,
        actions: &mut Vec<FaultAction>,
        hooks: &mut H,
    ) -> Result<(), H::Error> {
        let seed = self.config.seed;
        // Partition (symmetric or asymmetric) or heal
        if self.blocked.is_empty() {
            let mut partitioned = false;
            if nem.partition_prob_ppm > 0 && self.config.node_count >= 2 {
                let draw = (nemesis_draw(seed, at_ns, NEMESIS_PART_ROLL) % u64::from(PPM_SCALE))
                    as u32;
                if draw < nem.partition_prob_ppm {
                    // Isolate one random node from the rest (classic minority/majority split).
                    let victim = (nemesis_draw(seed, at_ns, NEMESIS_PART_VICTIM) as usize)
                        % self.config.node_count;
                    let others: Vec<usize> = (0..self.config.node_count)
                        .filter(|&i| i != victim)
                        .collect();
                    self.apply_nemesis_fault(
                        at_ns,
                        FaultKind::Partition {
                            groups: vec![vec![victim], others],
                        },
                        events,
                        actions,
                        hooks,
                    )?;
                    partitioned = true;
                }
            }
            if !partitioned
                && nem.asymmetric_partition_prob_ppm > 0
                && nem.eligible_nodes.len() >= 2
            {
                let draw = (nemesis_draw(seed, at_ns, NEMESIS_ASYM_PART_ROLL)
                    % u64::from(PPM_SCALE)) as u32;
                if draw < nem.asymmetric_partition_prob_ppm {
                    let v_idx = (nemesis_draw(seed, at_ns, NEMESIS_ASYM_PART_VICTIM) as usize)
                        % nem.eligible_nodes.len();
                    let victim = nem.eligible_nodes[v_idx];
                    let peers: Vec<usize> = nem
                        .eligible_nodes
                        .iter()
                        .copied()
                        .filter(|&n| n != victim)
                        .collect();
                    let shape = nemesis_draw(seed, at_ns, NEMESIS_ASYM_PART_SHAPE);
                    let blocked: Vec<(usize, usize)> =
                        if peers.len() >= 2 && shape.is_multiple_of(3) {
                            // Bridge partition: block one pair while leaving a third
                            // node able to talk to both sides.
                            let peer = peers[((shape / 3) as usize) % peers.len()];
                            vec![(victim, peer), (peer, victim)]
                        } else if shape.is_multiple_of(2) {
                            // One-way drop: victim -> peers blocked, peers -> victim open.
                            peers.into_iter().map(|p| (victim, p)).collect()
                        } else {
                            // One-way drop: peers -> victim blocked, victim -> peers open.
                            peers.into_iter().map(|p| (p, victim)).collect()
                        };
                    self.apply_nemesis_fault(
                        at_ns,
                        FaultKind::AsymmetricPartition { blocked },
                        events,
                        actions,
                        hooks,
                    )?;
                }
            }
        } else if nem.heal_prob_ppm > 0 {
            let draw =
                (nemesis_draw(seed, at_ns, NEMESIS_HEAL_ROLL) % u64::from(PPM_SCALE)) as u32;
            if draw < nem.heal_prob_ppm {
                self.apply_nemesis_fault(at_ns, FaultKind::Heal, events, actions, hooks)?;
            }
        }

        // Crash or restart eligible nodes
        if !nem.eligible_nodes.is_empty() {
            let live_eligible: Vec<usize> = nem
                .eligible_nodes
                .iter()
                .copied()
                .filter(|n| !self.crashed.contains(n))
                .collect();
            let crashed_eligible: Vec<usize> = nem
                .eligible_nodes
                .iter()
                .copied()
                .filter(|n| self.crashed.contains(n))
                .collect();

            if !crashed_eligible.is_empty() && nem.restart_prob_ppm > 0 {
                let draw = (nemesis_draw(seed, at_ns, NEMESIS_RESTART_ROLL)
                    % u64::from(PPM_SCALE)) as u32;
                if draw < nem.restart_prob_ppm {
                    let pick = crashed_eligible[(nemesis_draw(seed, at_ns, NEMESIS_RESTART_PICK)
                        as usize)
                        % crashed_eligible.len()];
                    self.apply_nemesis_fault(
                        at_ns,
                        FaultKind::Restart { node: pick },
                        events,
                        actions,
                        hooks,
                    )?;
                    return Ok(());
                }
            }

            if self.crashed.len() < nem.max_crashed
                && !live_eligible.is_empty()
                && nem.crash_prob_ppm > 0
            {
                let draw = (nemesis_draw(seed, at_ns, NEMESIS_CRASH_ROLL) % u64::from(PPM_SCALE))
                    as u32;
                if draw < nem.crash_prob_ppm {
                    let pick = live_eligible[(nemesis_draw(seed, at_ns, NEMESIS_CRASH_PICK)
                        as usize)
                        % live_eligible.len()];
                    self.apply_nemesis_fault(
                        at_ns,
                        FaultKind::Crash { node: pick },
                        events,
                        actions,
                        hooks,
                    )?;
                }
            }

            // Clog an eligible live node's interface for 1..=4 nemesis ticks.
            if nem.clog_prob_ppm > 0 && !live_eligible.is_empty() {
                let draw =
                    (nemesis_draw(seed, at_ns, NEMESIS_CLOG_ROLL) % u64::from(PPM_SCALE)) as u32;
                if draw < nem.clog_prob_ppm {
                    let pick = live_eligible[(nemesis_draw(seed, at_ns, NEMESIS_CLOG_PICK)
                        as usize)
                        % live_eligible.len()];
                    let ticks = 1 + (nemesis_draw(seed, at_ns, NEMESIS_CLOG_DUR) % 4);
                    let until_ns = at_ns.saturating_add(nem.tick_ns.max(1).saturating_mul(ticks));
                    self.apply_nemesis_fault(
                        at_ns,
                        FaultKind::ClogNode {
                            node: pick,
                            until_ns,
                            mode: ClogMode::All,
                        },
                        events,
                        actions,
                        hooks,
                    )?;
                }
            }

            // Pause or resume an eligible node (GC / hypervisor stall modeling).
            if nem.pause_prob_ppm > 0 {
                let paused_eligible: Vec<usize> = nem
                    .eligible_nodes
                    .iter()
                    .copied()
                    .filter(|n| !self.crashed.contains(n) && self.paused.contains(n))
                    .collect();
                if !paused_eligible.is_empty() {
                    let resume_prob = nem
                        .heal_prob_ppm
                        .max(nem.restart_prob_ppm)
                        .max(nem.pause_prob_ppm);
                    let draw = (nemesis_draw(seed, at_ns, NEMESIS_RESUME_ROLL)
                        % u64::from(PPM_SCALE)) as u32;
                    if draw < resume_prob {
                        let pick = paused_eligible[(nemesis_draw(seed, at_ns, NEMESIS_RESUME_PICK)
                            as usize)
                            % paused_eligible.len()];
                        self.apply_nemesis_fault(
                            at_ns,
                            FaultKind::Resume { node: pick },
                            events,
                            actions,
                            hooks,
                        )?;
                    }
                } else {
                    let unpaused_live: Vec<usize> = live_eligible
                        .iter()
                        .copied()
                        .filter(|n| !self.paused.contains(n))
                        .collect();
                    let max_paused = nem.max_crashed.max(1);
                    if self.paused.len() < max_paused && !unpaused_live.is_empty() {
                        let draw = (nemesis_draw(seed, at_ns, NEMESIS_PAUSE_ROLL)
                            % u64::from(PPM_SCALE)) as u32;
                        if draw < nem.pause_prob_ppm {
                            let pick = unpaused_live[(nemesis_draw(seed, at_ns, NEMESIS_PAUSE_PICK)
                                as usize)
                                % unpaused_live.len()];
                            self.apply_nemesis_fault(
                                at_ns,
                                FaultKind::Pause { node: pick },
                                events,
                                actions,
                                hooks,
                            )?;
                        }
                    }
                }
            }

            // Inject a forward clock jump on an eligible live node.
            if nem.clock_step_prob_ppm > 0 && !live_eligible.is_empty() {
                let draw = (nemesis_draw(seed, at_ns, NEMESIS_CLOCK_STEP_ROLL)
                    % u64::from(PPM_SCALE)) as u32;
                if draw < nem.clock_step_prob_ppm {
                    let pick = live_eligible[(nemesis_draw(seed, at_ns, NEMESIS_CLOCK_STEP_PICK)
                        as usize)
                        % live_eligible.len()];
                    let max_step = if nem.max_clock_step_ns == 0 {
                        DEFAULT_NEMESIS_MAX_CLOCK_STEP_NS
                    } else {
                        nem.max_clock_step_ns
                    };
                    let delta_ns =
                        1 + (nemesis_draw(seed, at_ns, NEMESIS_CLOCK_STEP_DELTA) % max_step);
                    self.apply_nemesis_fault(
                        at_ns,
                        FaultKind::StepClock {
                            node: pick,
                            delta_ns,
                        },
                        events,
                        actions,
                        hooks,
                    )?;
                }
            }

            // Adjust clock drift rate on an eligible live node.
            if nem.clock_drift_prob_ppm > 0 && !live_eligible.is_empty() {
                let draw = (nemesis_draw(seed, at_ns, NEMESIS_CLOCK_DRIFT_ROLL)
                    % u64::from(PPM_SCALE)) as u32;
                if draw < nem.clock_drift_prob_ppm {
                    let pick = live_eligible[(nemesis_draw(seed, at_ns, NEMESIS_CLOCK_DRIFT_PICK)
                        as usize)
                        % live_eligible.len()];
                    let max_drift = if nem.max_clock_drift_ppm == 0 {
                        DEFAULT_NEMESIS_MAX_CLOCK_DRIFT_PPM
                    } else {
                        nem.max_clock_drift_ppm.min(500_000)
                    };
                    let span = u64::from(max_drift) * 2 + 1;
                    let raw = (nemesis_draw(seed, at_ns, NEMESIS_CLOCK_DRIFT_PPM) % span) as i64;
                    let drift_ppm = (raw - i64::from(max_drift)) as i32;
                    self.apply_nemesis_fault(
                        at_ns,
                        FaultKind::SetClockDrift {
                            node: pick,
                            drift_ppm,
                        },
                        events,
                        actions,
                        hooks,
                    )?;
                }
            }
        }
        Ok(())
    }
}

/// Short human-readable summary of an Ethernet frame (ARP, IPv4/TCP/UDP/ICMP, IPv6).
fn summarize_frame(frame: &[u8]) -> String {
    if frame.len() < 14 {
        return "short".into();
    }
    let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    match ethertype {
        0x0806 => {
            if frame.len() >= 42 {
                let op = u16::from_be_bytes([frame[20], frame[21]]);
                let op_name = match op {
                    1 => "who-has",
                    2 => "is-at",
                    _ => "op",
                };
                format!(
                    "ARP {op_name} {}.{}.{}.{} -> {}.{}.{}.{}",
                    frame[28], frame[29], frame[30], frame[31],
                    frame[38], frame[39], frame[40], frame[41],
                )
            } else {
                "ARP".into()
            }
        }
        0x0800 if frame.len() >= 34 => {
            let ihl = usize::from(frame[14] & 0x0f) * 4;
            let proto = frame[23];
            let src = format!("{}.{}.{}.{}", frame[26], frame[27], frame[28], frame[29]);
            let dst = format!("{}.{}.{}.{}", frame[30], frame[31], frame[32], frame[33]);
            let l4 = 14 + ihl;
            match proto {
                1 => format!("ICMP {src} -> {dst}"),
                6 if frame.len() >= l4 + 14 => {
                    let sp = u16::from_be_bytes([frame[l4], frame[l4 + 1]]);
                    let dp = u16::from_be_bytes([frame[l4 + 2], frame[l4 + 3]]);
                    let flags = frame[l4 + 13];
                    let mut fl = String::new();
                    if flags & 0x02 != 0 { fl.push('S'); }
                    if flags & 0x10 != 0 { fl.push('A'); }
                    if flags & 0x08 != 0 { fl.push('P'); }
                    if flags & 0x01 != 0 { fl.push('F'); }
                    if flags & 0x04 != 0 { fl.push('R'); }
                    format!("TCP {src}:{sp} -> {dst}:{dp} [{fl}]")
                }
                17 if frame.len() >= l4 + 8 => {
                    let sp = u16::from_be_bytes([frame[l4], frame[l4 + 1]]);
                    let dp = u16::from_be_bytes([frame[l4 + 2], frame[l4 + 3]]);
                    format!("UDP {src}:{sp} -> {dst}:{dp}")
                }
                _ => format!("IPv4 proto={proto} {src} -> {dst}"),
            }
        }
        0x86dd => "IPv6".into(),
        other => format!("ethertype {other:#06x}"),
    }
}

/// Deterministic 64-bit hash of a raw Ethernet frame (FNV-1a mixed with
/// SplitMix64 finalizer) so `network.bin` catches any single-bit wire
/// divergence on replay without storing full payloads on disk.
pub fn hash_frame(frame: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in frame {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h ^= (frame.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eth_frame(dst: [u8; 6], src: [u8; 6], payload: &[u8]) -> Vec<u8> {
        let mut f = Vec::with_capacity(14 + payload.len());
        f.extend_from_slice(&dst);
        f.extend_from_slice(&src);
        f.extend_from_slice(&0x0800u16.to_be_bytes());
        f.extend_from_slice(payload);
        f
    }

    #[test]
    fn deterministic_routing_partitions_and_snapshot_roundtrip() {
        let cfg = NetSwitchConfig {
            node_count: 3,
            latency_ns: 1_000_000,
            jitter_ns: 500_000,
            drop_ppm: 100_000,
            duplicate_ppm: 100_000,
            seed: 42,
            fault_window: 0..u64::MAX,
            links: Vec::new(),
            faults: vec![
                ScheduledFault {
                    at_ns: 5_000_000,
                    at_step: None,
                    kind: FaultKind::Partition {
                        groups: vec![vec![0], vec![1, 2]],
                    },
                },
                ScheduledFault {
                    at_ns: 10_000_000,
                    at_step: None,
                    kind: FaultKind::Heal,
                },
            ],
            nemesis: None,
            control_ip: None,
            control_nodes: Vec::new(),
            buggify_enabled: false,
        };

        let mut a = NetSwitch::new(cfg.clone());
        let mut b = NetSwitch::new(cfg.clone());
        let mut ev_a = Vec::new();
        let mut ev_b = Vec::new();

        for i in 0..20u64 {
            let t = i * 600_000;
            a.fire_due_timed_faults(t, &mut ev_a);
            b.fire_due_timed_faults(t, &mut ev_b);
            let f = eth_frame(mac_for_node(1), mac_for_node(0), &[i as u8; 32]);
            a.on_tx(t, 0, f.clone(), &mut ev_a);
            b.on_tx(t, 0, f, &mut ev_b);
            if i == 10 {
                let snap = a.snapshot();
                a = NetSwitch::restore(cfg.clone(), snap);
            }
        }
        assert_eq!(ev_a, ev_b);
        assert_eq!(a.pop_due_frames(u64::MAX), b.pop_due_frames(u64::MAX));
    }

    #[test]
    fn binary_net_log_roundtrip_and_cutoff_safety() {
        let events = vec![
            NetEvent::Tx {
                ns: 1_000_000,
                src: 0,
                dst_mac: "02:52:57:00:00:02".into(),
                len: 74,
                frame_hash: hash_frame(b"hello-world-frame"),
                summary: "TCP 10.0.0.1:7000 -> 10.0.0.2:41234 [S]".into(),
            },
            NetEvent::Deliver {
                ns: 3_120_000,
                src: 0,
                dst: 1,
                len: 74,
                latency_ns: 2_120_000,
            },
            NetEvent::Drop {
                ns: 3_000_000, // intentionally out-of-order to test signed zigzag delta
                src: 1,
                dst: 2,
                len: 120,
                reason: DropReason::Partitioned,
            },
            NetEvent::Duplicate {
                ns: 4_000_000,
                src: 0,
                dst: 1,
                len: 64,
                extra_delay_ns: 500_000,
            },
            NetEvent::Partition {
                ns: 5_000_000,
                blocked_pairs: 2,
                asymmetric: true,
            },
            NetEvent::Heal { ns: 6_000_000 },
            NetEvent::NodeCrash {
                ns: 7_000_000,
                node: 2,
            },
            NetEvent::NodeRestart {
                ns: 8_000_000,
                node: 2,
                boot_count: 2,
            },
            NetEvent::LinkUpdated {
                ns: 9_000_000,
                from: 0,
                to: 1,
                latency_ns: 5_000_000,
                jitter_ns: 250_000,
                drop_ppm: 10_000,
                duplicate_ppm: 1_000,
            },
            NetEvent::Clog {
                ns: 10_000_000,
                from: Some(0),
                to: Some(1),
                until_ns: 20_000_000,
                mode: ClogMode::All,
            },
            NetEvent::Clog {
                ns: 10_500_000,
                from: Some(2),
                to: None,
                until_ns: 25_000_000,
                mode: ClogMode::Send,
            },
            NetEvent::Unclog {
                ns: 11_000_000,
                from: None,
                to: None,
            },
            NetEvent::NodePause {
                ns: 12_000_000,
                node: 1,
            },
            NetEvent::NodeResume {
                ns: 13_000_000,
                node: 1,
            },
            NetEvent::ClockStep {
                ns: 14_000_000,
                node: 0,
                delta_ns: 5_000_000_000,
            },
            NetEvent::ClockDrift {
                ns: 15_000_000,
                node: 0,
                drift_ppm: -5000,
            },
            NetEvent::NemesisToggled {
                ns: 16_000_000,
                enabled: false,
            },
            NetEvent::BuggifyToggled {
                ns: 17_000_000,
                enabled: true,
            },
            NetEvent::DiskPowerLoss {
                ns: 18_000_000,
                node: 0,
                dirty_dropped: 12,
                partial_flushed: 4,
                torn_sectors: 2,
            },
        ];

        let mut writer = NetLogWriter::new(Vec::new());
        for ev in &events {
            writer.record(ev).unwrap();
        }
        let bytes = writer.finish().unwrap();
        assert_eq!(&bytes[..NET_LOG_MAGIC.len()], NET_LOG_MAGIC);

        let decoded: Vec<NetEvent> = NetLogReader::new(std::io::Cursor::new(&bytes))
            .unwrap()
            .collect::<std::io::Result<_>>()
            .unwrap();
        assert_eq!(decoded, events);

        // Truncating mid-record yields all preceding complete records cleanly.
        let truncated = &bytes[..bytes.len() - 5];
        let partial: Vec<NetEvent> = NetLogReader::new(std::io::Cursor::new(truncated))
            .unwrap()
            .collect::<std::io::Result<_>>()
            .unwrap();
        assert_eq!(partial, events[..events.len() - 1]);

        // Bad magic is refused.
        assert!(NetLogReader::new(std::io::Cursor::new(b"notanetlog12")).is_err());
    }

    #[test]
    fn stateless_link_rng_is_independent_of_cross_link_commit_order() {
        let cfg = NetSwitchConfig {
            node_count: 3,
            latency_ns: 1_000_000,
            jitter_ns: 500_000,
            drop_ppm: 200_000,
            duplicate_ppm: 200_000,
            seed: 999,
            fault_window: 0..u64::MAX,
            links: Vec::new(),
            faults: Vec::new(),
            nemesis: None,
            control_ip: None,
            control_nodes: Vec::new(),
            buggify_enabled: false,
        };
        let mut ab = NetSwitch::new(cfg.clone());
        let mut ba = NetSwitch::new(cfg);
        let mut ev_ab = Vec::new();
        let mut ev_ba = Vec::new();

        let f0 = eth_frame(mac_for_node(2), mac_for_node(0), &[1u8; 32]);
        let f1 = eth_frame(mac_for_node(2), mac_for_node(1), &[2u8; 32]);

        // Commit node 0 then node 1 in `ab`, and reverse in `ba`.
        ab.on_tx(1_000_000, 0, f0.clone(), &mut ev_ab);
        ab.on_tx(1_000_000, 1, f1.clone(), &mut ev_ab);

        ba.on_tx(1_000_000, 1, f1, &mut ev_ba);
        ba.on_tx(1_000_000, 0, f0, &mut ev_ba);

        assert_eq!(ab.pop_due_frames(u64::MAX), ba.pop_due_frames(u64::MAX));
    }

    #[test]
    fn separate_timed_and_pinned_fault_cursors_do_not_block_each_other() {
        let cfg = NetSwitchConfig {
            node_count: 2,
            latency_ns: 1_000_000,
            faults: vec![
                // Scripted fault at 5ms
                ScheduledFault {
                    at_ns: 5_000_000,
                    at_step: None,
                    kind: FaultKind::Heal,
                },
                // Interactive pinned fault at 2ms, step 3
                ScheduledFault {
                    at_ns: 2_000_000,
                    at_step: Some(3),
                    kind: FaultKind::Partition {
                        groups: vec![vec![0], vec![1]],
                    },
                },
            ],
            ..NetSwitchConfig::default()
        };
        let mut sw = NetSwitch::new(cfg);
        let mut ev = Vec::new();
        assert_eq!(sw.next_timed_fault_ns(), Some(5_000_000));
        assert_eq!(sw.next_ready_pinned_fault_ns(2), None);
        assert_eq!(sw.next_ready_pinned_fault_ns(3), Some(2_000_000));
        assert!(sw.fire_next_pinned_fault(2_000_000, 3, &mut ev).is_some());
        assert!(sw.is_blocked(0, 1));
        assert_eq!(sw.next_timed_fault_ns(), Some(5_000_000));
        sw.fire_due_timed_faults(5_000_000, &mut ev);
        assert!(!sw.is_blocked(0, 1));
    }

    #[test]
    fn clog_queues_without_dropping_and_unclog_releases_early() {
        let cfg = NetSwitchConfig {
            node_count: 2,
            latency_ns: 1_000_000,
            ..NetSwitchConfig::default()
        };
        let mut sw = NetSwitch::new(cfg);
        let mut ev = Vec::new();
        sw.apply_immediate_fault(
            1_000_000,
            &FaultKind::ClogLink {
                from: 0,
                to: 1,
                until_ns: 100_000_000,
            },
            &mut ev,
        );
        let f = eth_frame(mac_for_node(1), mac_for_node(0), b"clogged");
        sw.on_tx(2_000_000, 0, f, &mut ev);
        assert_eq!(sw.next_delivery_for(1), Some(100_000_000));
        assert!(sw.pop_due_frames_for(1, 50_000_000).is_empty());

        // Manual unclog at 10ms reschedules the queued frame to 10ms + 1ms = 11ms.
        sw.apply_immediate_fault(10_000_000, &FaultKind::UnclogLink { from: 0, to: 1 }, &mut ev);
        assert_eq!(sw.next_delivery_for(1), Some(11_000_000));
        let due = sw.pop_due_frames_for(1, 11_000_000);
        assert_eq!(due.len(), 1);
        assert_eq!(sw.stats().dropped_frames, 0);
    }

    #[test]
    fn set_nemesis_pauses_and_resumes_ticks() {
        let cfg = NetSwitchConfig {
            node_count: 2,
            latency_ns: 1_000_000,
            nemesis: Some(NemesisConfig {
                tick_ns: 5_000_000,
                partition_prob_ppm: PPM_SCALE,
                heal_prob_ppm: 0,
                crash_prob_ppm: 0,
                restart_prob_ppm: 0,
                max_crashed: 0,
                eligible_nodes: vec![0, 1],
                ..NemesisConfig::default()
            }),
            ..NetSwitchConfig::default()
        };
        let mut sw = NetSwitch::new(cfg);
        let mut ev = Vec::new();
        assert_eq!(sw.next_timed_fault_ns(), Some(5_000_000));
        sw.apply_immediate_fault(1_000_000, &FaultKind::SetNemesis { enabled: false }, &mut ev);
        assert!(!sw.nemesis_enabled());
        assert_eq!(sw.next_timed_fault_ns(), None);
        sw.fire_due_timed_faults(50_000_000, &mut ev);
        assert!(sw.active_partitions().is_empty());
        // Re-enabling at 50ms schedules the next tick at 55ms, not a backlog.
        sw.apply_immediate_fault(50_000_000, &FaultKind::SetNemesis { enabled: true }, &mut ev);
        assert_eq!(sw.next_timed_fault_ns(), Some(55_000_000));
    }

    /// Finding #1416: same-timestamp `[SetBuggify, Restart, Crash]` must run
    /// `Restart` inline (observing the updated `BuggifyConfig`) BEFORE `Crash`,
    /// leaving the node dead with `is_crashed == true` and ordered events.
    #[test]
    fn timed_restart_then_crash_same_timestamp_executes_in_order() {
        struct MockVm {
            alive: bool,
            boot_count: u32,
            log: Vec<(&'static str, bool)>,
        }
        impl FaultHooks for MockVm {
            type Error = &'static str;

            fn on_crash(&mut self, _node: usize) -> Result<Option<crate::disk::PowerLossOutcome>, Self::Error> {
                assert!(self.alive, "crash hook must run on a live VM");
                self.alive = false;
                self.log.push(("crash", false));
                Ok(None)
            }

            fn on_restart(
                &mut self,
                _at_ns: u64,
                _node: usize,
                buggify: crate::coverage::BuggifyConfig,
            ) -> Result<u32, Self::Error> {
                assert!(!self.alive, "restart hook must run on a dead VM");
                self.alive = true;
                self.boot_count += 1;
                self.log.push(("restart", buggify.enabled));
                Ok(self.boot_count)
            }
        }

        let cfg = NetSwitchConfig {
            node_count: 1,
            latency_ns: 1_000_000,
            faults: vec![
                ScheduledFault {
                    at_ns: 1_000_000,
                    at_step: None,
                    kind: FaultKind::Crash { node: 0 },
                },
                ScheduledFault {
                    at_ns: 10_000_000,
                    at_step: None,
                    kind: FaultKind::SetBuggify { enabled: true },
                },
                ScheduledFault {
                    at_ns: 10_000_000,
                    at_step: None,
                    kind: FaultKind::Restart { node: 0 },
                },
                ScheduledFault {
                    at_ns: 10_000_000,
                    at_step: None,
                    kind: FaultKind::Crash { node: 0 },
                },
            ],
            ..NetSwitchConfig::default()
        };
        let mut sw = NetSwitch::new(cfg);
        let mut vm = MockVm {
            alive: true,
            boot_count: 1,
            log: Vec::new(),
        };
        let mut ev = Vec::new();

        let mut actions = Vec::new();
        sw.fire_due_timed_faults_with(1_000_000, &mut ev, &mut actions, &mut vm)
            .expect("initial crash");
        assert!(!vm.alive);
        assert!(sw.is_crashed(0));
        ev.clear();
        vm.log.clear();
        actions.clear();

        sw.fire_due_timed_faults_with(10_000_000, &mut ev, &mut actions, &mut vm)
            .expect("same-timestamp set_buggify + restart + crash");
        assert_eq!(actions, vec![(10_000_000, FaultAction::Buggify)]);
        assert!(!vm.alive, "VM must end dead after [Restart, Crash]");
        assert!(sw.is_crashed(0), "switch must report node 0 crashed");
        assert_eq!(vm.boot_count, 2);
        assert_eq!(vm.log, vec![("restart", true), ("crash", false)]);
        assert_eq!(
            ev,
            vec![
                NetEvent::BuggifyToggled {
                    ns: 10_000_000,
                    enabled: true,
                },
                NetEvent::NodeRestart {
                    ns: 10_000_000,
                    node: 0,
                    boot_count: 2,
                },
                NetEvent::NodeCrash {
                    ns: 10_000_000,
                    node: 0,
                },
            ]
        );
    }

    /// Finding #1416: a failed `on_restart` must leave `node` crashed with
    /// `stats.restarts` unchanged so a retry succeeds cleanly.
    #[test]
    fn failed_restart_leaves_node_crashed_and_retryable() {
        struct FlakyVm {
            fail_next_restart: bool,
            alive: bool,
            boot_count: u32,
        }
        impl FaultHooks for FlakyVm {
            type Error = &'static str;

            fn on_crash(&mut self, _node: usize) -> Result<Option<crate::disk::PowerLossOutcome>, Self::Error> {
                self.alive = false;
                Ok(None)
            }

            fn on_restart(
                &mut self,
                _at_ns: u64,
                _node: usize,
                _buggify: crate::coverage::BuggifyConfig,
            ) -> Result<u32, Self::Error> {
                if self.fail_next_restart {
                    self.fail_next_restart = false;
                    return Err("injected restart boot failure");
                }
                self.alive = true;
                self.boot_count += 1;
                Ok(self.boot_count)
            }
        }

        let cfg = NetSwitchConfig {
            node_count: 1,
            latency_ns: 1_000_000,
            faults: vec![ScheduledFault {
                at_ns: 5_000_000,
                at_step: None,
                kind: FaultKind::Restart { node: 0 },
            }],
            ..NetSwitchConfig::default()
        };
        let mut sw = NetSwitch::new(cfg);
        let mut vm = FlakyVm {
            fail_next_restart: true,
            alive: true,
            boot_count: 1,
        };
        let mut ev = Vec::new();

        sw.apply_immediate_fault_with(1_000_000, &FaultKind::Crash { node: 0 }, &mut ev, &mut vm)
            .expect("initial crash");
        assert!(sw.is_crashed(0));
        ev.clear();

        let mut actions = Vec::new();
        assert!(
            sw.fire_due_timed_faults_with(5_000_000, &mut ev, &mut actions, &mut vm)
                .is_err()
        );
        assert!(sw.is_crashed(0), "failed restart must keep node crashed");
        assert_eq!(sw.stats().restarts, 0);
        assert!(ev.is_empty(), "failed restart must emit no NodeRestart");
        assert!(!vm.alive);

        sw.fire_due_timed_faults_with(5_000_000, &mut ev, &mut actions, &mut vm)
            .expect("retry restart succeeds");
        assert!(!sw.is_crashed(0));
        assert!(vm.alive);
        assert_eq!(sw.stats().restarts, 1);
        assert_eq!(
            ev,
            vec![NetEvent::NodeRestart {
                ns: 5_000_000,
                node: 0,
                boot_count: 2,
            }]
        );
    }

    #[test]
    fn dynamic_faults_fire_in_order_and_respect_max_crashed() {
        let cfg = NetSwitchConfig {
            node_count: 3,
            latency_ns: 1_000_000,
            nemesis: Some(NemesisConfig {
                tick_ns: 100_000_000,
                partition_prob_ppm: 0,
                heal_prob_ppm: 0,
                crash_prob_ppm: 0,
                restart_prob_ppm: 0,
                max_crashed: 1,
                eligible_nodes: vec![0, 1, 2],
                ..NemesisConfig::default()
            }),
            ..NetSwitchConfig::default()
        };
        let mut sw = NetSwitch::new(cfg);
        let mut ev = Vec::new();
        // Schedule a Heal + Partition swap at 20ms, an earlier AsymmetricPartition at 10ms,
        // and two crashes at 30ms (only the first may fire under max_crashed = 1).
        sw.schedule_dynamic_fault(20_000_000, FaultKind::Heal);
        sw.schedule_dynamic_fault(
            20_000_000,
            FaultKind::Partition {
                groups: vec![vec![1], vec![0, 2]],
            },
        );
        sw.schedule_dynamic_fault(
            10_000_000,
            FaultKind::AsymmetricPartition {
                blocked: vec![(0, 1)],
            },
        );
        sw.schedule_dynamic_fault(30_000_000, FaultKind::Crash { node: 0 });
        sw.schedule_dynamic_fault(30_000_000, FaultKind::Crash { node: 1 });

        assert_eq!(sw.next_timed_fault_ns(), Some(10_000_000));
        sw.fire_due_timed_faults(10_000_000, &mut ev);
        assert!(sw.is_blocked(0, 1));
        assert!(!sw.is_blocked(1, 0));

        assert_eq!(sw.next_timed_fault_ns(), Some(20_000_000));
        sw.fire_due_timed_faults(20_000_000, &mut ev);
        assert!(!sw.is_blocked(0, 2));
        assert!(sw.is_blocked(1, 0));
        assert!(sw.is_blocked(1, 2));

        assert_eq!(sw.next_timed_fault_ns(), Some(30_000_000));
        sw.fire_due_timed_faults(30_000_000, &mut ev);
        assert_eq!(sw.crashed_count(), 1);
        assert!(sw.is_crashed(0));
        assert!(!sw.is_crashed(1));
        assert_eq!(sw.stats().crashes, 1);
        assert!(sw.dynamic_faults().is_empty());
    }

    fn udp_frame(src_node: usize, dst_node: usize, sp: u16, dp: u16, payload_len: usize) -> Vec<u8> {
        let udp_len = (8 + payload_len) as u16;
        let ip_len = 20 + udp_len;
        let mut f = vec![0u8; 14 + usize::from(ip_len)];
        f[0..6].copy_from_slice(&mac_for_node(dst_node));
        f[6..12].copy_from_slice(&mac_for_node(src_node));
        f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        f[14] = 0x45; // IPv4, IHL=5 (20 bytes)
        f[16..18].copy_from_slice(&ip_len.to_be_bytes());
        f[23] = 17; // UDP
        f[34..36].copy_from_slice(&sp.to_be_bytes());
        f[36..38].copy_from_slice(&dp.to_be_bytes());
        f[38..40].copy_from_slice(&udp_len.to_be_bytes());
        f
    }

    #[test]
    fn switch_coverage_tracks_topology_transitions_and_collapses_ephemeral_ports() {
        let cfg = NetSwitchConfig {
            node_count: 3,
            latency_ns: 1_000_000,
            ..NetSwitchConfig::default()
        };
        let mut sw = NetSwitch::new(cfg);
        assert!(sw.coverage().is_none(), "coverage is opt-in");
        sw.enable_coverage();
        let mut ev = Vec::new();

        // Non-IPv4/ARP frame is ignored.
        let mut arp = vec![0u8; 42];
        arp[0..6].copy_from_slice(&mac_for_node(1));
        arp[6..12].copy_from_slice(&mac_for_node(0));
        arp[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
        sw.on_tx(1_000, 0, arp, &mut ev);
        assert_eq!(sw.coverage().unwrap().len(), 0);

        // Two frames with different ephemeral source ports collapse to the same signature.
        sw.on_tx(2_000, 0, udp_frame(0, 1, 49_152, 5000, 16), &mut ev);
        assert_eq!(sw.coverage().unwrap().len(), 1);
        sw.on_tx(3_000, 0, udp_frame(0, 1, 51_000, 5000, 20), &mut ev);
        assert_eq!(
            sw.coverage().unwrap().len(),
            1,
            "ephemeral source port churn and same size bucket must not create new features"
        );

        // Reply from 1 -> 0 adds both a new exchange sig and a 2-gram transition.
        sw.on_tx(4_000, 1, udp_frame(1, 0, 5000, 49_152, 200), &mut ev);
        assert_eq!(sw.coverage().unwrap().len(), 3);

        // Partitioning node 2 changes topology signature and records Partitioned drop.
        sw.apply_immediate_fault(
            5_000,
            &FaultKind::Partition {
                groups: vec![vec![2], vec![0, 1]],
            },
            &mut ev,
        );
        let before = sw.coverage().unwrap().len();
        sw.on_tx(6_000, 0, udp_frame(0, 1, 49_152, 5000, 16), &mut ev);
        assert!(
            sw.coverage().unwrap().len() > before,
            "same exchange under a new fault topology must produce new coverage"
        );
        let before_drop = sw.coverage().unwrap().len();
        sw.on_tx(7_000, 0, udp_frame(0, 2, 49_152, 5000, 16), &mut ev);
        assert!(
            sw.coverage().unwrap().len() > before_drop,
            "partitioned drop must be recorded as distinct switch coverage"
        );
    }

    #[test]
    fn parse_frame_coverage_key_validates_lengths_fragments_options_and_padding() {
        // Ethernet trailing padding must not change the declared UDP payload bucket.
        let base_udp = udp_frame(0, 1, 7000, 7001, 4);
        let mut padded_udp = base_udp.clone();
        padded_udp.resize(base_udp.len() + 200, 0);
        assert_eq!(
            parse_frame_coverage_key(&base_udp),
            parse_frame_coverage_key(&padded_udp),
            "Ethernet padding past IPv4/UDP declared lengths must not alter size_bucket"
        );

        // Non-initial IPv4 fragment (frag_offset != 0) must be rejected.
        let mut non_initial_frag = base_udp.clone();
        non_initial_frag[20..22].copy_from_slice(&0x0001u16.to_be_bytes());
        assert_eq!(parse_frame_coverage_key(&non_initial_frag), None);

        // Truncated 14-byte TCP header (< 20 bytes) must be rejected.
        let mut short_tcp = vec![0u8; 14 + 20 + 14];
        short_tcp[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        short_tcp[14] = 0x45;
        short_tcp[16..18].copy_from_slice(&34u16.to_be_bytes());
        short_tcp[23] = 6;
        short_tcp[14 + 20 + 12] = 0x50;
        assert_eq!(parse_frame_coverage_key(&short_tcp), None);

        // Valid TCP with IPv4 options (IHL=6 -> 24B) and TCP options (data_off=6 -> 24B).
        let mut opt_tcp = vec![0u8; 14 + 24 + 24 + 40];
        opt_tcp[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        opt_tcp[14] = 0x46; // IPv4, IHL=24
        opt_tcp[16..18].copy_from_slice(&(24u16 + 24 + 40).to_be_bytes());
        opt_tcp[23] = 6;
        let l4 = 14 + 24;
        opt_tcp[l4..l4 + 2].copy_from_slice(&49_152u16.to_be_bytes());
        opt_tcp[l4 + 2..l4 + 4].copy_from_slice(&4222u16.to_be_bytes());
        opt_tcp[l4 + 12] = 0x60; // data_off=24
        opt_tcp[l4 + 13] = 0x18; // PSH+ACK
        let parsed = parse_frame_coverage_key(&opt_tcp).expect("valid options TCP");
        assert_eq!(parsed.src_port, 0);
        assert_eq!(parsed.dst_port, 4222);
        assert_eq!(parsed.size_bucket, payload_size_bucket(40));

        // TCP with bogus data_off (60B) exceeding L4 length (32B) must be rejected.
        let mut bogus_off_tcp = opt_tcp[..14 + 24 + 32].to_vec();
        bogus_off_tcp[16..18].copy_from_slice(&(24u16 + 32).to_be_bytes());
        bogus_off_tcp[l4 + 12] = 0xf0; // data_off=60 > 32
        assert_eq!(parse_frame_coverage_key(&bogus_off_tcp), None);
    }

    #[test]
    fn switch_coverage_updates_earlier_timestamp_when_saturated() {
        let mut cov = NetSwitchCoverage::default();
        let fk = FrameCoverageKey {
            proto: 17,
            src_port: 7000,
            dst_port: 7001,
            flags_class: 0,
            size_bucket: 1,
        };
        cov.record(50_000, 0, 1, fk, 0, 0);
        let first_sig = cov.entries().next().unwrap().0;
        for i in 1..=(MAX_SWITCH_COVERAGE_ENTRIES + 32) {
            cov.record(
                60_000 + i as u64,
                0,
                1,
                FrameCoverageKey {
                    dst_port: (i % 30_000) as u16,
                    ..fk
                },
                0,
                i as u64,
            );
        }
        assert_eq!(cov.len(), MAX_SWITCH_COVERAGE_ENTRIES);
        // Recording an earlier timestamp for an existing key must still update first_ns.
        cov.record(10_000, 0, 1, fk, 0, 0);
        let updated = cov
            .entries()
            .find(|&(sig, _, _)| sig == first_sig)
            .expect("first key retained");
        assert_eq!(updated.1, 10_000);
    }

    #[test]
    fn topology_signature_cache_respects_both_sides_of_clog_expiry() {
        let mut sw = NetSwitch::new(NetSwitchConfig {
            node_count: 2,
            ..NetSwitchConfig::default()
        });
        let mut evs = Vec::new();
        sw.apply_immediate_fault(
            50,
            &FaultKind::ClogLink {
                from: 0,
                to: 1,
                until_ns: 100,
            },
            &mut evs,
        );
        // Querying after expiry caches unclogged [100, u64::MAX).
        let after = sw.topology_signature(110);
        assert_eq!(after, 0);
        // Querying earlier than expiry must miss the cache and see the active clog.
        let before = sw.topology_signature(90);
        assert_ne!(
            before, 0,
            "clog active at t=90 must not reuse t=110 unclogged cache"
        );
        // Querying back at t=100 (expiry boundary) must return unclogged again.
        assert_eq!(sw.topology_signature(100), 0);
    }

    #[test]
    fn set_disk_faults_runs_inline_before_same_timestamp_crash_and_fails_atomically() {
        struct RecordingHooks {
            log: Vec<String>,
            fail_disk_faults: bool,
        }
        impl FaultHooks for RecordingHooks {
            type Error = &'static str;
            fn on_crash(&mut self, node: usize) -> Result<Option<crate::disk::PowerLossOutcome>, Self::Error> {
                self.log.push(format!("crash:{node}"));
                Ok(None)
            }
            fn on_restart(
                &mut self,
                _at_ns: u64,
                _node: usize,
                _buggify: crate::coverage::BuggifyConfig,
            ) -> Result<u32, Self::Error> {
                Ok(1)
            }
            fn on_set_disk_faults(
                &mut self,
                node: usize,
                faults: crate::disk::DiskFaultConfig,
            ) -> Result<(), Self::Error> {
                if self.fail_disk_faults {
                    return Err("no disk");
                }
                self.log.push(format!("disk:{node}:{}", faults.io_error_ppm));
                Ok(())
            }
        }

        let cfg = NetSwitchConfig {
            node_count: 2,
            faults: vec![
                ScheduledFault {
                    at_ns: 500,
                    at_step: None,
                    kind: FaultKind::SetDiskFaults {
                        node: 0,
                        faults: crate::disk::DiskFaultConfig {
                            io_error_ppm: 500_000,
                            ..Default::default()
                        },
                    },
                },
                ScheduledFault {
                    at_ns: 500,
                    at_step: None,
                    kind: FaultKind::Crash { node: 0 },
                },
            ],
            ..NetSwitchConfig::default()
        };

        // Failure on on_set_disk_faults must not consume the fault or crash the node.
        let mut sw = NetSwitch::new(cfg.clone());
        let mut evs = Vec::new();
        let mut actions = Vec::new();
        let mut fail_hooks = RecordingHooks {
            log: Vec::new(),
            fail_disk_faults: true,
        };
        assert_eq!(
            sw.fire_due_timed_faults_with(500, &mut evs, &mut actions, &mut fail_hooks),
            Err("no disk")
        );
        assert!(fail_hooks.log.is_empty());
        assert_eq!(sw.next_timed_fault_ns(), Some(500));

        // When disk faults succeed, they run strictly before Crash at the same timestamp.
        let mut ok_hooks = RecordingHooks {
            log: Vec::new(),
            fail_disk_faults: false,
        };
        sw.fire_due_timed_faults_with(500, &mut evs, &mut actions, &mut ok_hooks)
            .expect("apply timed faults");
        assert!(actions.is_empty());
        assert_eq!(ok_hooks.log, vec!["disk:0:500000", "crash:0"]);

        // An error on a later disk hook must preserve earlier committed VM
        // actions (like Pause) in `actions` instead of discarding them.
        let prefix_cfg = NetSwitchConfig {
            node_count: 2,
            faults: vec![
                ScheduledFault {
                    at_ns: 500,
                    at_step: None,
                    kind: FaultKind::Pause { node: 0 },
                },
                ScheduledFault {
                    at_ns: 500,
                    at_step: None,
                    kind: FaultKind::SetDiskFaults {
                        node: 1,
                        faults: crate::disk::DiskFaultConfig {
                            io_error_ppm: 1_000_000,
                            ..Default::default()
                        },
                    },
                },
            ],
            ..NetSwitchConfig::default()
        };
        let mut sw_prefix = NetSwitch::new(prefix_cfg);
        let mut prefix_evs = Vec::new();
        let mut prefix_actions = Vec::new();
        assert_eq!(
            sw_prefix.fire_due_timed_faults_with(
                500,
                &mut prefix_evs,
                &mut prefix_actions,
                &mut fail_hooks
            ),
            Err("no disk")
        );
        assert_eq!(prefix_actions, vec![(500, FaultAction::Pause(0))]);
        assert!(sw_prefix.is_paused(0));
        assert_eq!(sw_prefix.next_timed_fault_ns(), Some(500));
    }

    #[test]
    fn nemesis_tick_triggers_asymmetric_partition_clock_step_and_drift() {
        // 1. Asymmetric partition only (partition_prob_ppm = 0).
        let asym_cfg = NetSwitchConfig {
            node_count: 4,
            seed: 7,
            nemesis: Some(NemesisConfig {
                tick_ns: 10_000_000,
                asymmetric_partition_prob_ppm: 1_000_000,
                eligible_nodes: vec![0, 1, 2],
                ..NemesisConfig::default()
            }),
            ..NetSwitchConfig::default()
        };
        let mut sw = NetSwitch::new(asym_cfg);
        let mut ev = Vec::new();
        let mut actions = Vec::new();
        let mut noop = NoopFaultHooks;
        sw.fire_due_timed_faults_with(20_000_000, &mut ev, &mut actions, &mut noop)
            .expect("asymmetric nemesis tick");
        assert!(
            ev.iter().any(|e| matches!(
                e,
                NetEvent::Partition {
                    blocked_pairs,
                    asymmetric: true,
                    ..
                } if *blocked_pairs > 0
            )),
            "expected asymmetric NetEvent::Partition, got {ev:?}"
        );
        // Protected node 3 must never be blocked.
        for a in 0..4 {
            assert!(!sw.is_blocked(a, 3));
            assert!(!sw.is_blocked(3, a));
        }

        // 2. Clock step only: emits positive StepClock within max_clock_step_ns.
        let step_cfg = NetSwitchConfig {
            node_count: 4,
            seed: 7,
            nemesis: Some(NemesisConfig {
                tick_ns: 10_000_000,
                clock_step_prob_ppm: 1_000_000,
                max_clock_step_ns: 25_000_000,
                eligible_nodes: vec![0, 1, 2],
                ..NemesisConfig::default()
            }),
            ..NetSwitchConfig::default()
        };
        let mut sw = NetSwitch::new(step_cfg);
        ev.clear();
        actions.clear();
        sw.fire_due_timed_faults_with(20_000_000, &mut ev, &mut actions, &mut noop)
            .expect("clock step nemesis tick");
        assert!(
            actions.iter().any(|(_, a)| matches!(
                a,
                FaultAction::StepClock(node, delta_ns)
                if [0, 1, 2].contains(node) && *delta_ns >= 1 && *delta_ns <= 25_000_000
            )),
            "expected bounded StepClock action, got {actions:?}"
        );
        assert!(ev.iter().any(|e| matches!(e, NetEvent::ClockStep { .. })));

        // 3. Clock drift only: emits SetClockDrift within [-max_clock_drift_ppm, +max_clock_drift_ppm].
        let drift_cfg = NetSwitchConfig {
            node_count: 4,
            seed: 7,
            nemesis: Some(NemesisConfig {
                tick_ns: 10_000_000,
                clock_drift_prob_ppm: 1_000_000,
                max_clock_drift_ppm: 1_500,
                eligible_nodes: vec![0, 1, 2],
                ..NemesisConfig::default()
            }),
            ..NetSwitchConfig::default()
        };
        let mut sw = NetSwitch::new(drift_cfg);
        ev.clear();
        actions.clear();
        sw.fire_due_timed_faults_with(50_000_000, &mut ev, &mut actions, &mut noop)
            .expect("clock drift nemesis tick");
        let drifts: Vec<i32> = actions
            .iter()
            .filter_map(|(_, a)| match *a {
                FaultAction::SetClockDrift(node, drift_ppm) => {
                    assert!([0, 1, 2].contains(&node));
                    assert!((-1_500..=1_500).contains(&drift_ppm));
                    Some(drift_ppm)
                }
                _ => None,
            })
            .collect();
        assert!(!drifts.is_empty(), "expected SetClockDrift actions");
        assert!(ev.iter().any(|e| matches!(e, NetEvent::ClockDrift { .. })));
    }

    #[test]
    fn record_nemesis_faults_captures_exact_faults_and_clears_on_take() {
        let cfg = NetSwitchConfig {
            node_count: 3,
            seed: 11,
            nemesis: Some(NemesisConfig {
                tick_ns: 10_000_000,
                partition_prob_ppm: 1_000_000,
                clock_step_prob_ppm: 1_000_000,
                max_clock_step_ns: 5_000_000,
                eligible_nodes: vec![0, 1],
                ..NemesisConfig::default()
            }),
            ..NetSwitchConfig::default()
        };
        let mut sw = NetSwitch::new(cfg);
        let mut ev = Vec::new();
        let mut actions = Vec::new();
        let mut noop = NoopFaultHooks;

        // Disabled by default: nothing recorded.
        sw.fire_due_timed_faults_with(10_000_000, &mut ev, &mut actions, &mut noop)
            .expect("first tick");
        assert!(sw.take_recorded_nemesis_faults().is_empty());

        // Enabled: captures exact concrete FaultKinds with timestamps.
        sw.set_record_nemesis_faults(true);
        sw.fire_due_timed_faults_with(20_000_000, &mut ev, &mut actions, &mut noop)
            .expect("second tick");
        let captured = sw.take_recorded_nemesis_faults();
        assert!(
            captured
                .iter()
                .any(|(ns, k)| *ns == 20_000_000 && matches!(k, FaultKind::StepClock { .. })),
            "expected StepClock at 20ms, got {captured:?}"
        );
        // Draining clears the buffer.
        assert!(sw.take_recorded_nemesis_faults().is_empty());
    }
}
