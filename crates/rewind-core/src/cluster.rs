//! Multi-node deterministic cluster engine: spec parsing, recording,
//! replaying, cluster keyframes, node seeking, forking, and schedule/fault
//! exploration (`rewind cluster check`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, Write};
use std::net::Ipv4Addr;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rewind_init::{Job, JobFile, NetConfig, Output, Root, Sandbox};
use rewind_store::Store;
use rewind_trace::cluster::{
    CLUSTER_KEYFRAME_EXT, CLUSTER_KEYFRAMES_DIR, CLUSTER_MANIFEST, CLUSTER_MANIFEST_VERSION,
    CLUSTER_NETWORK_LOG, CLUSTER_NODES_DIR, ClusterManifest, ClusterNodeManifest,
    ClusterNodeResult, ClusterParent, ClusterRunOutcome, ClusterSpecFile, ClusterVerdict,
};
use rewind_trace::ending::ExitStatus;
use rewind_trace::manifest::{MANIFEST, MANIFEST_VERSION, Manifest, RunId, RunOutcome, Source, Spec};
use rewind_trace::schedule::StallMax;
use rewind_trace::stop::Stop as TraceStop;
use rewind_trace::verdict::{FailedAssertion, Reason, Verdict};
use rewind_trace::{Event, EventKind, Trace, TraceWriter};
use rewind_vmm::coverage::{Coverage, LegacyCoverageV11};
use rewind_vmm::cluster::{
    Cluster, ClusterConfig, ClusterKeyframe, ClusterNodeConfig, ClusterObserver, ClusterStop,
    DEFAULT_SLICE_NS, NodeRole, StopWhen,
};
use rewind_vmm::net::{
    DEFAULT_LATENCY_NS, FaultKind, LinkOverride, NemesisConfig, NetEvent, NetLogReader,
    NetLogWriter, NetSwitchConfig, ScheduledFault, mac_for_node,
};
use rewind_vmm::{
    ClockSource, CpuModel, DirtyLog, FramebufferConfig, Machine, NetDeviceConfig, Preemption,
};

use crate::home::{Guest, Home};
use crate::keyframes::{ReadPages, StorePages};
use crate::run::{
    BASE_CMDLINE, CompareMachine, DEFAULT_CORES, DEFAULT_QUANTUM, Keyframes, Run, SpecExt,
    default_epoch,
};

/// Default per-node RAM in MiB for cluster runs.
pub const DEFAULT_CLUSTER_MEM_MIB: u64 = 256;

/// Default maximum virtual time (60s) if the spec does not specify one.
pub const DEFAULT_MAX_VIRTUAL_MS: u64 = 60_000;

/// Virtual-time interval between recorded cluster keyframes (500 ms virtual time).
pub(crate) const CLUSTER_KEYFRAME_INTERVAL_NS: u64 = 500_000_000;

/// Magic header for `.ckf` cluster keyframe files.
const CKF_MAGIC: &[u8; 8] = b"rwckeyf\0";
const CKF_VERSION_V3: u32 = 3;
const CKF_VERSION_V4: u32 = 4;
const CKF_VERSION_V7: u32 = 7;
const CKF_VERSION_V8: u32 = 8;
const CKF_VERSION_V9: u32 = 9;
const CKF_VERSION_V10: u32 = 10;
const CKF_VERSION_V11: u32 = 11;
const CKF_VERSION_V12: u32 = 12;
/// The layout after the header. 3: pre-CoW-disk keyframe bincode. 4: CoW-disk
/// keyframe bincode, before coverage. 7: CoW-disk keyframe bincode followed by
/// each node's coverage carried from earlier boots in the v3 coverage layout
/// (edges, exact probe counts, bucket-crossing events). 8: v7 followed by
/// optional JSON-encoded effective [`rewind_vmm::net::NetSwitchConfig`] so
/// active branch network settings survive snapshot/keyframe round-trips. 9: v8
/// followed by [`ClusterVirtioExtensionV9`] carrying 6-device VirtIO-MMIO
/// snapshots and pending vsock barrier waiters. 10: v8 followed by
/// [`ClusterVirtioExtension`] adding `virtio-blk`, `virtio-console`, and
/// `virtio-rng` snapshots. 11: v10 followed by [`ClusterBranchExtension`]
/// preserving active per-node schedules, per-node reboot base seeds, and
/// pending delayed branch faults across keyframe and snapshot restores.
/// 12: v11 with [`Coverage`] carries including presence-only guest syscall
/// coverage (`syscalls`); v7..v11 decode pre-syscall [`LegacyCoverageV11`]
/// carries explicitly. 13: v12 followed by [`ClusterNestedStateExtension`]
/// carrying optional per-node x86_64 `kvm_nested_state` blobs. Unshipped dev
/// versions 5 and 6 are rejected fail-closed.
const CKF_VERSION: u32 = 13;

/// Error returned when a persisted cluster manifest, keyframe, or saved
/// snapshot carries a format version newer than this build supports.
///
/// Both `rewind gc` and `rewind cluster prune --invalid` check for this error
/// so an older binary advises upgrading `rewind` instead of deleting artifacts
/// created by a newer build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewerFormatVersionError {
    pub kind: &'static str,
    pub found: u32,
    pub max_supported: u32,
}

impl std::fmt::Display for NewerFormatVersionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} version {} is newer than this build supports (max {}); upgrade rewind",
            self.kind, self.found, self.max_supported
        )
    }
}

impl std::error::Error for NewerFormatVersionError {}

/// Returns `true` when `err` (or any cause in its chain) indicates a format
/// version newer than this build supports.
pub(crate) fn is_newer_format_error(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.downcast_ref::<NewerFormatVersionError>().is_some())
}

pub(crate) fn check_cluster_manifest_version(version: u32) -> Result<()> {
    if version > CLUSTER_MANIFEST_VERSION {
        return Err(NewerFormatVersionError {
            kind: "cluster manifest",
            found: version,
            max_supported: CLUSTER_MANIFEST_VERSION,
        }
        .into());
    }
    if version != CLUSTER_MANIFEST_VERSION {
        bail!("cluster manifest format {version}; this build reads format {CLUSTER_MANIFEST_VERSION}");
    }
    Ok(())
}

/// Peeks the `version` field of a JSON cluster manifest before full typed
/// deserialization so a newer-format manifest with incompatible schema changes
/// surfaces [`NewerFormatVersionError`] rather than a serde parse error.
fn peek_cluster_manifest_version(bytes: &[u8]) -> Result<()> {
    #[derive(serde::Deserialize)]
    struct VersionOnly {
        #[serde(default)]
        version: Option<u32>,
    }
    if let Ok(peek) = serde_json::from_slice::<VersionOnly>(bytes)
        && let Some(version) = peek.version
    {
        check_cluster_manifest_version(version)?;
    }
    Ok(())
}

/// Single authoritative decoder for persisted `cluster.json` manifests (and
/// embedded saved-snapshot manifests).
pub(crate) fn parse_cluster_manifest(bytes: &[u8]) -> Result<ClusterManifest> {
    peek_cluster_manifest_version(bytes)?;
    let manifest: ClusterManifest = serde_json::from_slice(bytes)?;
    check_cluster_manifest_version(manifest.version)?;
    Ok(manifest)
}

/// Historical `.ckf` v9 / saved snapshot v9 extension carrying the 6-device
/// [`rewind_vmm::virtio_mmio::VirtioDevicesSnapshotV1`] layout.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct ClusterVirtioExtensionV9 {
    pub(crate) node_virtio: Vec<Option<rewind_vmm::virtio_mmio::VirtioDevicesSnapshotV1>>,
    pub(crate) vsock_barriers: BTreeMap<(usize, u64), String>,
    pub(crate) pending_vsock_responses: Vec<Vec<(u64, Vec<u8>)>>,
}

impl From<ClusterVirtioExtensionV9> for ClusterVirtioExtension {
    fn from(v9: ClusterVirtioExtensionV9) -> Self {
        Self {
            node_virtio: v9.node_virtio.into_iter().map(|v| v.map(Into::into)).collect(),
            vsock_barriers: v9.vsock_barriers,
            pending_vsock_responses: v9.pending_vsock_responses,
        }
    }
}

/// Out-of-band VirtIO-MMIO device state and vsock barrier waiters appended in
/// `.ckf` v10 and saved cluster snapshot v10 so v3..v9 files keep their exact
/// bincode layout.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct ClusterVirtioExtension {
    pub(crate) node_virtio: Vec<Option<rewind_vmm::virtio_mmio::VirtioDevicesSnapshot>>,
    pub(crate) vsock_barriers: BTreeMap<(usize, u64), String>,
    pub(crate) pending_vsock_responses: Vec<Vec<(u64, Vec<u8>)>>,
}

pub(crate) fn extract_virtio_ext(ckf: &ClusterKeyframe) -> ClusterVirtioExtension {
    ClusterVirtioExtension {
        node_virtio: ckf
            .nodes
            .iter()
            .map(|n| n.keyframe.as_ref().map(|kf| kf.virtio_state().clone()))
            .collect(),
        vsock_barriers: ckf.switch.control.vsock_barriers().clone(),
        pending_vsock_responses: ckf
            .nodes
            .iter()
            .map(|n| n.pending_vsock_responses.clone())
            .collect(),
    }
}

pub(crate) fn restore_virtio_ext(
    ckf: &mut ClusterKeyframe,
    ext: ClusterVirtioExtension,
) -> Result<()> {
    if ext.node_virtio.len() != ckf.nodes.len() {
        bail!(
            "cluster keyframe VirtIO extension has {} nodes, expected {}",
            ext.node_virtio.len(),
            ckf.nodes.len()
        );
    }
    if ext.pending_vsock_responses.len() != ckf.nodes.len() {
        bail!(
            "cluster keyframe pending_vsock_responses has {} nodes, expected {}",
            ext.pending_vsock_responses.len(),
            ckf.nodes.len()
        );
    }
    for (i, ((node, virtio), pending)) in ckf
        .nodes
        .iter_mut()
        .zip(ext.node_virtio)
        .zip(ext.pending_vsock_responses)
        .enumerate()
    {
        if pending.len() > 512 {
            bail!(
                "cluster keyframe node {i} pending_vsock_responses count ({}) exceeds limit",
                pending.len()
            );
        }
        match (node.keyframe.as_mut(), virtio) {
            (Some(kf), Some(v)) => {
                v.validate()
                    .with_context(|| format!("cluster keyframe node {i} invalid VirtIO state"))?;
                kf.set_virtio_state(v);
            }
            (None, None) => {}
            _ => bail!("cluster keyframe node {i} VirtIO extension presence mismatch"),
        }
        node.pending_vsock_responses = pending;
    }
    for &(node_idx, _) in ext.vsock_barriers.keys() {
        if node_idx >= ckf.nodes.len() {
            bail!(
                "cluster keyframe vsock barrier references out-of-range node {node_idx} (nodes={})",
                ckf.nodes.len()
            );
        }
    }
    ckf.switch.control.set_vsock_barriers(ext.vsock_barriers);
    Ok(())
}

/// Out-of-band branch execution state appended in `.ckf` v11 and saved cluster
/// snapshot v11 so `branch_in_place` schedules, reboot base seeds, and pending
/// delayed dynamic faults survive keyframe and snapshot restores without
/// altering v3..v10 bincode layouts.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct ClusterBranchExtension {
    pub(crate) node_schedules: Vec<rewind_trace::schedule::Schedule>,
    pub(crate) node_base_seeds: Vec<u64>,
    /// JSON-encoded `Vec<(u64, FaultKind)>` (`FaultKind` uses tagged serde).
    pub(crate) dynamic_faults_json: String,
}

pub(crate) fn extract_branch_ext(ckf: &ClusterKeyframe) -> Result<ClusterBranchExtension> {
    let dynamic_faults_json = serde_json::to_string(&ckf.dynamic_faults)
        .context("encoding dynamic_faults for cluster keyframe")?;
    Ok(ClusterBranchExtension {
        node_schedules: ckf.node_schedules.clone(),
        node_base_seeds: ckf.node_base_seeds.clone(),
        dynamic_faults_json,
    })
}

pub(crate) fn restore_branch_ext(
    ckf: &mut ClusterKeyframe,
    ext: ClusterBranchExtension,
) -> Result<()> {
    if !ext.node_schedules.is_empty() && ext.node_schedules.len() != ckf.nodes.len() {
        bail!(
            "cluster keyframe branch extension has {} node_schedules, expected {}",
            ext.node_schedules.len(),
            ckf.nodes.len()
        );
    }
    if !ext.node_base_seeds.is_empty() && ext.node_base_seeds.len() != ckf.nodes.len() {
        bail!(
            "cluster keyframe branch extension has {} node_base_seeds, expected {}",
            ext.node_base_seeds.len(),
            ckf.nodes.len()
        );
    }
    let dynamic_faults: Vec<(u64, FaultKind)> =
        serde_json::from_str(&ext.dynamic_faults_json)
            .context("decoding dynamic_faults from cluster keyframe")?;
    for (_, kind) in &dynamic_faults {
        if matches!(kind, FaultKind::ApplyBranch { .. }) {
            bail!("cluster keyframe dynamic_faults may not contain nested ApplyBranch");
        }
    }
    ckf.node_schedules = ext.node_schedules;
    ckf.node_base_seeds = ext.node_base_seeds;
    ckf.dynamic_faults = dynamic_faults;
    Ok(())
}

/// Out-of-band per-node x86_64 `kvm_nested_state` bytes appended in `.ckf` v13
/// and saved cluster snapshot v13 so v3..v12 files keep their exact layouts.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct ClusterNestedStateExtension {
    pub(crate) node_nested_state: Vec<Option<Vec<u8>>>,
}

pub(crate) fn extract_nested_state_ext(ckf: &ClusterKeyframe) -> ClusterNestedStateExtension {
    ClusterNestedStateExtension {
        node_nested_state: ckf
            .nodes
            .iter()
            .map(|n| {
                n.keyframe
                    .as_ref()
                    .and_then(|kf| kf.nested_state().map(ToOwned::to_owned))
            })
            .collect(),
    }
}

pub(crate) fn restore_nested_state_ext(
    ckf: &mut ClusterKeyframe,
    ext: ClusterNestedStateExtension,
) -> Result<()> {
    if ext.node_nested_state.len() != ckf.nodes.len() {
        bail!(
            "cluster keyframe nested-state extension has {} nodes, expected {}",
            ext.node_nested_state.len(),
            ckf.nodes.len()
        );
    }
    for (i, (node, nested)) in ckf
        .nodes
        .iter_mut()
        .zip(ext.node_nested_state)
        .enumerate()
    {
        match (node.keyframe.as_mut(), nested) {
            (Some(kf), Some(bytes)) => {
                rewind_vmm::validate_x86_nested_state(&bytes).with_context(|| {
                    format!("cluster keyframe node {i} invalid x86 nested KVM state")
                })?;
                kf.set_nested_state(Some(bytes));
            }
            (Some(kf), None) => kf.set_nested_state(None),
            (None, None) => {}
            (None, Some(_)) => {
                bail!(
                    "cluster keyframe node {i} carries x86 nested KVM state without a VM keyframe"
                );
            }
        }
    }
    Ok(())
}

/// Whether multi-node parallel execution across host threads is enabled
/// (defaults to `true`; set `REWIND_CLUSTER_PARALLEL=0` to run the exact same
/// deterministic lookahead schedule sequentially on one thread).
pub fn cluster_parallel_enabled() -> bool {
    !matches!(
        std::env::var("REWIND_CLUSTER_PARALLEL").as_deref(),
        Ok("0" | "false" | "no" | "off")
    )
}

/// Options controlling how a cluster spec is resolved and executed.
#[derive(Clone, Debug)]
pub struct ClusterRunOptions {
    pub seed: u64,
    pub schedule: u64,
    pub fault_window_from_ns: u64,
    pub fault_window_until_ns: u64,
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
    pub keyframes: Keyframes,
    pub echo: bool,
    pub wall_timeout: Option<Duration>,
    pub parent: Option<ClusterParent>,
}

impl Default for ClusterRunOptions {
    fn default() -> ClusterRunOptions {
        ClusterRunOptions {
            seed: 0,
            schedule: 0,
            fault_window_from_ns: 0,
            fault_window_until_ns: u64::MAX,
            epoch: None,
            #[cfg(target_arch = "aarch64")]
            cpu: CpuModel::Host,
            #[cfg(not(target_arch = "aarch64"))]
            cpu: CpuModel::V3,
            clock: ClockSource::Exits,
            mem_mib_override: None,
            cores_override: None,
            max_virtual_ms_override: None,
            nemesis_enabled: false,
            buggify_enabled: false,
            jitter_ns: None,
            link_overrides: Vec::new(),
            keyframes: Keyframes::Take,
            echo: false,
            wall_timeout: None,
            parent: None,
        }
    }
}

/// Parses a JSON cluster spec file.
pub fn parse_spec_file(path: &Path) -> Result<ClusterSpecFile> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("reading cluster spec {}", path.display()))?;
    serde_json::from_str(&text)
        .with_context(|| format!("parsing JSON cluster spec {}", path.display()))
}

/// Encodes a [`ClusterKeyframe`] to bytes with its versioned magic header.
pub fn encode_keyframe(ckf: &ClusterKeyframe) -> Result<Vec<u8>> {
    let mut out = CKF_MAGIC.to_vec();
    out.extend_from_slice(&CKF_VERSION.to_le_bytes());
    out.extend_from_slice(&bincode::serialize(ckf)?);
    out.extend_from_slice(&bincode::serialize(&keyframe_carries(ckf))?);
    let switch_cfg_json: Option<String> = ckf
        .switch_config
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    out.extend_from_slice(&bincode::serialize(&switch_cfg_json)?);
    out.extend_from_slice(&bincode::serialize(&extract_virtio_ext(ckf))?);
    out.extend_from_slice(&bincode::serialize(&extract_branch_ext(ckf)?)?);
    out.extend_from_slice(&bincode::serialize(&extract_nested_state_ext(ckf))?);
    Ok(out)
}

/// Each node's coverage carried from its earlier boots, which a keyframe's
/// own bincode leaves out (see [`ClusterNodeKeyframe::coverage_carry`]).
pub(crate) fn keyframe_carries(ckf: &ClusterKeyframe) -> Vec<Option<Box<Coverage>>> {
    ckf.nodes.iter().map(|n| n.coverage_carry.clone()).collect()
}

/// Converts pre-v12 positional bincode crash carries into [`Coverage`].
pub(crate) fn convert_legacy_carries(
    carries: Vec<Option<Box<LegacyCoverageV11>>>,
) -> Vec<Option<Box<Coverage>>> {
    carries
        .into_iter()
        .map(|c| c.map(|old| Box::new(Coverage::from(*old))))
        .collect()
}

/// Puts `carries` back into `ckf`'s nodes.
pub(crate) fn restore_carries(
    ckf: &mut ClusterKeyframe,
    carries: Vec<Option<Box<Coverage>>>,
) -> Result<()> {
    if carries.len() != ckf.nodes.len() {
        bail!(
            "cluster keyframe carries coverage for {} nodes, has {}",
            carries.len(),
            ckf.nodes.len()
        );
    }
    for (node, carry) in ckf.nodes.iter_mut().zip(carries) {
        node.coverage_carry = carry;
    }
    Ok(())
}

/// Decodes a [`ClusterKeyframe`] from `.ckf` bytes (supports v7, v4, and diskless v3).
pub fn decode_keyframe(bytes: &[u8]) -> Result<ClusterKeyframe> {
    decode_keyframe_inner(bytes, None)
}

/// Decodes a [`ClusterKeyframe`] from `.ckf` bytes, migrating any legacy v3
/// inline disk blocks into `store` when present.
pub(crate) fn decode_keyframe_with_store(
    bytes: &[u8],
    store: &mut Store,
) -> Result<ClusterKeyframe> {
    decode_keyframe_inner(bytes, Some(store))
}

/// Deserializes a bincode payload and requires complete consumption of `slice`
/// so a damaged length prefix (such as a zeroed node count) never silently
/// drops trailing nodes or references (#1135).
pub(crate) fn bincode_deserialize_exact<T: serde::de::DeserializeOwned>(slice: &[u8]) -> Result<T> {
    let mut cur = slice;
    let val: T = bincode::deserialize_from(&mut cur)?;
    if !cur.is_empty() {
        bail!(
            "corrupt bincode payload: {} unexpected trailing byte(s)",
            cur.len()
        );
    }
    Ok(val)
}

enum DecodedKeyframeFile {
    Current(Box<ClusterKeyframe>),
    LegacyV3(Box<LegacyClusterKeyframeV3>),
}

/// Single authoritative decoder/validator shared by both keyframe restore and
/// `rewind gc` live-asset scanning.
fn parse_keyframe_file(bytes: &[u8]) -> Result<DecodedKeyframeFile> {
    let header_len = CKF_MAGIC.len() + 4;
    if bytes.len() < header_len || &bytes[..CKF_MAGIC.len()] != CKF_MAGIC {
        bail!("not a valid cluster keyframe file");
    }
    let version = u32::from_le_bytes(
        bytes[CKF_MAGIC.len()..header_len]
            .try_into()
            .expect("four bytes"),
    );
    match version {
        CKF_VERSION | CKF_VERSION_V12 | CKF_VERSION_V11 => {
            let mut rest = &bytes[header_len..];
            let mut ckf: ClusterKeyframe = bincode::deserialize_from(&mut rest)?;
            let carries: Vec<Option<Box<Coverage>>> = if version >= CKF_VERSION_V12 {
                bincode::deserialize_from(&mut rest)?
            } else {
                let legacy: Vec<Option<Box<LegacyCoverageV11>>> =
                    bincode::deserialize_from(&mut rest)?;
                convert_legacy_carries(legacy)
            };
            let switch_cfg_json: Option<String> = bincode::deserialize_from(&mut rest)?;
            let virtio_ext: ClusterVirtioExtension = bincode::deserialize_from(&mut rest)?;
            let (branch_ext, nested_ext) = if version == CKF_VERSION {
                let branch_ext: ClusterBranchExtension = bincode::deserialize_from(&mut rest)?;
                let nested_ext: ClusterNestedStateExtension = bincode_deserialize_exact(rest)?;
                (branch_ext, Some(nested_ext))
            } else {
                let branch_ext: ClusterBranchExtension = bincode_deserialize_exact(rest)?;
                (branch_ext, None)
            };
            ckf.switch_config = switch_cfg_json
                .map(|json| {
                    serde_json::from_str(&json)
                        .context("decoding switch_config from cluster keyframe")
                })
                .transpose()?;
            restore_carries(&mut ckf, carries)?;
            restore_virtio_ext(&mut ckf, virtio_ext)?;
            restore_branch_ext(&mut ckf, branch_ext)?;
            if let Some(nested_ext) = nested_ext {
                restore_nested_state_ext(&mut ckf, nested_ext)?;
            }
            validate_keyframe(&ckf)?;
            Ok(DecodedKeyframeFile::Current(Box::new(ckf)))
        }
        CKF_VERSION_V10 | CKF_VERSION_V9 => {
            let mut rest = &bytes[header_len..];
            let mut ckf: ClusterKeyframe = bincode::deserialize_from(&mut rest)?;
            let legacy_carries: Vec<Option<Box<LegacyCoverageV11>>> =
                bincode::deserialize_from(&mut rest)?;
            let carries = convert_legacy_carries(legacy_carries);
            let switch_cfg_json: Option<String> = bincode::deserialize_from(&mut rest)?;
            let virtio_ext: ClusterVirtioExtension = if version == CKF_VERSION_V9 {
                let v9: ClusterVirtioExtensionV9 = bincode_deserialize_exact(rest)?;
                v9.into()
            } else {
                bincode_deserialize_exact(rest)?
            };
            ckf.switch_config = switch_cfg_json
                .map(|json| {
                    serde_json::from_str(&json)
                        .context("decoding switch_config from cluster keyframe")
                })
                .transpose()?;
            restore_carries(&mut ckf, carries)?;
            restore_virtio_ext(&mut ckf, virtio_ext)?;
            validate_keyframe(&ckf)?;
            Ok(DecodedKeyframeFile::Current(Box::new(ckf)))
        }
        CKF_VERSION_V8 => {
            let mut rest = &bytes[header_len..];
            let mut ckf: ClusterKeyframe = bincode::deserialize_from(&mut rest)?;
            let legacy_carries: Vec<Option<Box<LegacyCoverageV11>>> =
                bincode::deserialize_from(&mut rest)?;
            let carries = convert_legacy_carries(legacy_carries);
            let switch_cfg_json: Option<String> = bincode_deserialize_exact(rest)?;
            ckf.switch_config = switch_cfg_json
                .map(|json| {
                    serde_json::from_str(&json)
                        .context("decoding switch_config from cluster keyframe")
                })
                .transpose()?;
            restore_carries(&mut ckf, carries)?;
            validate_keyframe(&ckf)?;
            Ok(DecodedKeyframeFile::Current(Box::new(ckf)))
        }
        CKF_VERSION_V7 => {
            let mut rest = &bytes[header_len..];
            let mut ckf: ClusterKeyframe = bincode::deserialize_from(&mut rest)?;
            let legacy_carries: Vec<Option<Box<LegacyCoverageV11>>> =
                bincode_deserialize_exact(rest)?;
            let carries = convert_legacy_carries(legacy_carries);
            restore_carries(&mut ckf, carries)?;
            validate_keyframe(&ckf)?;
            Ok(DecodedKeyframeFile::Current(Box::new(ckf)))
        }
        CKF_VERSION_V4 => {
            let ckf: ClusterKeyframe = bincode_deserialize_exact(&bytes[header_len..])?;
            validate_keyframe(&ckf)?;
            Ok(DecodedKeyframeFile::Current(Box::new(ckf)))
        }
        CKF_VERSION_V3 => {
            let ckf: LegacyClusterKeyframeV3 = bincode_deserialize_exact(&bytes[header_len..])?;
            validate_v3_keyframe(&ckf)?;
            Ok(DecodedKeyframeFile::LegacyV3(Box::new(ckf)))
        }
        v if v > CKF_VERSION => Err(NewerFormatVersionError {
            kind: "cluster keyframe",
            found: v,
            max_supported: CKF_VERSION,
        }
        .into()),
        _ => bail!("cluster keyframe version {version} is not supported (expected {CKF_VERSION})"),
    }
}

/// Restores each node keyframe's skipped `monitor_idle` flag from the
/// authoritative `ClusterNodeKeyframe::idle` field stored in every `.ckf` and
/// saved cluster snapshot version.
pub(crate) fn hydrate_node_monitor_idle(ckf: &mut ClusterKeyframe) {
    for node in &mut ckf.nodes {
        if let Some(kf) = node.keyframe.as_mut() {
            kf.set_monitor_idle(node.idle);
        }
    }
}

fn decode_keyframe_inner(
    bytes: &[u8],
    store: Option<&mut Store>,
) -> Result<ClusterKeyframe> {
    let mut ckf = match parse_keyframe_file(bytes)? {
        DecodedKeyframeFile::Current(ckf) => *ckf,
        DecodedKeyframeFile::LegacyV3(legacy) => convert_v3_keyframe(*legacy, store)?,
    };
    hydrate_node_monitor_idle(&mut ckf);
    Ok(ckf)
}

/// Legacy v3 `DiskStats` layout (without `backing_file_bytes`) for decoding
/// pre-v4 `.ckf` and saved snapshot files.
#[derive(serde::Deserialize)]
#[cfg_attr(test, derive(Clone, Default, serde::Serialize))]
pub(crate) struct LegacyDiskStatsV3 {
    pub(crate) capacity_bytes: u64,
    pub(crate) reads: u64,
    pub(crate) writes: u64,
    pub(crate) fua_writes: u64,
    pub(crate) flushes: u64,
    pub(crate) bytes_read: u64,
    pub(crate) bytes_written: u64,
    pub(crate) committed_blocks: u64,
    pub(crate) dirty_sectors: u64,
    pub(crate) dirty_dropped_on_crash: u64,
    pub(crate) power_losses: u64,
    pub(crate) partial_flushed_on_crash: u64,
    pub(crate) torn_sectors_on_crash: u64,
    pub(crate) io_errors_injected: u64,
    pub(crate) total_delay_ns: u64,
}

#[derive(serde::Deserialize)]
#[cfg_attr(test, derive(Clone, serde::Serialize))]
pub(crate) struct LegacyDiskSnapshotV3 {
    pub(crate) capacity_bytes: u64,
    pub(crate) committed: Vec<(u64, Vec<u8>)>,
    pub(crate) dirty: Vec<(u64, Vec<u8>)>,
    pub(crate) stats: LegacyDiskStatsV3,
    pub(crate) faults: rewind_vmm::disk::DiskFaultConfig,
    pub(crate) rng_state: u64,
}

#[derive(serde::Deserialize)]
#[cfg_attr(test, derive(Clone, serde::Serialize))]
pub(crate) struct LegacyClusterNodeKeyframeV3 {
    pub(crate) keyframe: Option<rewind_vmm::snapshot::Keyframe>,
    pub(crate) idle: bool,
    pub(crate) net_rx_pending: bool,
    pub(crate) cluster_ns: u64,
    pub(crate) boot_cluster_ns: u64,
    pub(crate) local_base_ns: u64,
    pub(crate) boot_count: u32,
    pub(crate) step_base: u64,
    pub(crate) exited: bool,
    pub(crate) paused: bool,
    pub(crate) clock_drift_ppm: Option<i32>,
    pub(crate) reset_switches_next: bool,
    pub(crate) reset_io_next: bool,
    pub(crate) disk: Option<LegacyDiskSnapshotV3>,
    pub(crate) pending_rx: Vec<rewind_vmm::net::InFlightFrame>,
}

#[derive(serde::Deserialize)]
#[cfg_attr(test, derive(Clone, serde::Serialize))]
pub(crate) struct LegacyClusterKeyframeV3 {
    pub(crate) cluster_step: u64,
    pub(crate) cluster_ns: u64,
    pub(crate) parent: Option<u64>,
    pub(crate) switch: rewind_vmm::net::NetSwitchState,
    pub(crate) nodes: Vec<LegacyClusterNodeKeyframeV3>,
}

/// Single authoritative read-only validator for current (v4/v7/v8) cluster
/// keyframes, shared by keyframe/snapshot restore and `rewind gc`.
pub(crate) fn validate_keyframe(ckf: &ClusterKeyframe) -> Result<()> {
    if let Some(sc) = &ckf.switch_config {
        if sc.node_count != ckf.nodes.len() {
            bail!(
                "cluster keyframe switch_config has {} nodes, keyframe has {}",
                sc.node_count,
                ckf.nodes.len()
            );
        }
        for link in &sc.links {
            if link.from >= sc.node_count || link.to >= sc.node_count {
                bail!(
                    "cluster keyframe switch_config link ({}, {}) out of range for {} nodes",
                    link.from,
                    link.to,
                    sc.node_count
                );
            }
        }
        if let Some(nem) = &sc.nemesis {
            for &n in &nem.eligible_nodes {
                if n >= sc.node_count {
                    bail!(
                        "cluster keyframe switch_config nemesis eligible node {n} out of range for {} nodes",
                        sc.node_count
                    );
                }
            }
        }
        for f in &sc.faults {
            if let FaultKind::ApplyBranch { branch } = &f.kind {
                branch
                    .validate_no_nested_apply_branch()
                    .map_err(|msg| anyhow::anyhow!("cluster keyframe switch_config: {msg}"))?;
            }
        }
    }
    if !ckf.node_schedules.is_empty() && ckf.node_schedules.len() != ckf.nodes.len() {
        bail!(
            "cluster keyframe has {} node_schedules, expected {}",
            ckf.node_schedules.len(),
            ckf.nodes.len()
        );
    }
    if !ckf.node_base_seeds.is_empty() && ckf.node_base_seeds.len() != ckf.nodes.len() {
        bail!(
            "cluster keyframe has {} node_base_seeds, expected {}",
            ckf.node_base_seeds.len(),
            ckf.nodes.len()
        );
    }
    for (_, kind) in &ckf.dynamic_faults {
        if matches!(kind, FaultKind::ApplyBranch { .. }) {
            bail!("cluster keyframe dynamic_faults may not contain nested ApplyBranch");
        }
    }
    for node in &ckf.nodes {
        if let Some(disk) = &node.disk {
            disk.validate_structure()?;
        }
    }
    Ok(())
}

/// Single authoritative read-only validator for legacy v3 cluster keyframes,
/// shared by keyframe/snapshot restore and `rewind gc` (#1356).
///
/// Enforces every inline disk block and sector invariant required by
/// [`convert_v3_keyframe`] before returning a decoded v3 keyframe.
pub(crate) fn validate_v3_keyframe(ckf: &LegacyClusterKeyframeV3) -> Result<()> {
    for ln in &ckf.nodes {
        let Some(ld) = &ln.disk else {
            continue;
        };
        let cap_blocks = ld
            .capacity_bytes
            .div_ceil(rewind_vmm::disk::BLOCK_SIZE as u64);
        let cap_sectors = ld
            .capacity_bytes
            .div_ceil(rewind_vmm::disk::SECTOR_SIZE as u64);
        let mut seen_committed: HashSet<u64> = HashSet::with_capacity(ld.committed.len());
        for (blk_idx, bytes) in &ld.committed {
            if bytes.len() != rewind_vmm::disk::BLOCK_SIZE {
                bail!(
                    "v3 disk snapshot committed block {blk_idx} has invalid length {} (expected {})",
                    bytes.len(),
                    rewind_vmm::disk::BLOCK_SIZE
                );
            }
            if *blk_idx >= cap_blocks {
                bail!(
                    "v3 disk snapshot committed block {blk_idx} exceeds capacity ({cap_blocks} blocks)"
                );
            }
            if !seen_committed.insert(*blk_idx) {
                bail!("v3 disk snapshot contains duplicate committed block {blk_idx}");
            }
        }
        let mut seen_dirty: HashSet<u64> = HashSet::with_capacity(ld.dirty.len());
        for (sec_idx, sec_bytes) in &ld.dirty {
            if sec_bytes.len() != rewind_vmm::disk::SECTOR_SIZE {
                bail!(
                    "v3 disk snapshot dirty sector {sec_idx} has invalid length {} (expected {})",
                    sec_bytes.len(),
                    rewind_vmm::disk::SECTOR_SIZE
                );
            }
            if *sec_idx >= cap_sectors {
                bail!(
                    "v3 disk snapshot dirty sector {sec_idx} exceeds capacity ({cap_sectors} sectors)"
                );
            }
            if !seen_dirty.insert(*sec_idx) {
                bail!("v3 disk snapshot contains duplicate dirty sector {sec_idx}");
            }
        }
    }
    Ok(())
}

pub(crate) fn convert_v3_keyframe(
    legacy: LegacyClusterKeyframeV3,
    mut store: Option<&mut Store>,
) -> Result<ClusterKeyframe> {
    validate_v3_keyframe(&legacy)?;
    let mut nodes = Vec::with_capacity(legacy.nodes.len());
    let mut wrote_pages = false;
    for ln in legacy.nodes {
        let disk = match ln.disk {
            None => None,
            Some(ld) => {
                let mut committed_hashes = Vec::with_capacity(ld.committed.len());
                for (blk_idx, bytes) in ld.committed {
                    if bytes.iter().all(|&b| b == 0) {
                        committed_hashes.push((blk_idx, rewind_vmm::snapshot::ZERO_PAGE));
                    } else {
                        let s = store.as_deref_mut().context(
                            "migrating v3 inline disk blocks requires an open page store",
                        )?;
                        let h = s.put(&bytes)?;
                        wrote_pages = true;
                        committed_hashes.push((blk_idx, h));
                    }
                }
                committed_hashes.sort_unstable_by_key(|&(blk, _)| blk);

                // In v3, `dirty` stored `(sector_idx, 512B)` entries; coalesce by 4 KiB block.
                let mut dirty_blocks: BTreeMap<u64, (u8, [u8; rewind_vmm::disk::BLOCK_SIZE])> =
                    BTreeMap::new();
                for (sec_idx, sec_bytes) in ld.dirty {
                    let blk_idx = sec_idx / 8;
                    let sub = (sec_idx % 8) as usize;
                    let entry = dirty_blocks
                        .entry(blk_idx)
                        .or_insert_with(|| (0, [0u8; rewind_vmm::disk::BLOCK_SIZE]));
                    entry.0 |= 1u8 << sub;
                    let off = sub * rewind_vmm::disk::SECTOR_SIZE;
                    entry.1[off..off + rewind_vmm::disk::SECTOR_SIZE].copy_from_slice(&sec_bytes);
                }
                let mut dirty_hashes = Vec::with_capacity(dirty_blocks.len());
                for (blk_idx, (mask, block)) in dirty_blocks {
                    if mask == 0xFF && block.iter().all(|&b| b == 0) {
                        dirty_hashes.push((blk_idx, 0xFF, rewind_vmm::snapshot::ZERO_PAGE));
                    } else {
                        let s = store.as_deref_mut().context(
                            "migrating v3 inline dirty disk blocks requires an open page store",
                        )?;
                        let h = s.put(&block)?;
                        wrote_pages = true;
                        dirty_hashes.push((blk_idx, mask, h));
                    }
                }
                Some(rewind_vmm::disk::DiskSnapshot {
                    capacity_bytes: ld.capacity_bytes,
                    base_image: None,
                    base_image_hash: None,
                    committed_hashes,
                    dirty_hashes,
                    stats: rewind_vmm::disk::DiskStats {
                        capacity_bytes: ld.stats.capacity_bytes,
                        reads: ld.stats.reads,
                        writes: ld.stats.writes,
                        fua_writes: ld.stats.fua_writes,
                        flushes: ld.stats.flushes,
                        bytes_read: ld.stats.bytes_read,
                        bytes_written: ld.stats.bytes_written,
                        committed_blocks: ld.stats.committed_blocks,
                        dirty_sectors: ld.stats.dirty_sectors,
                        dirty_dropped_on_crash: ld.stats.dirty_dropped_on_crash,
                        power_losses: ld.stats.power_losses,
                        partial_flushed_on_crash: ld.stats.partial_flushed_on_crash,
                        torn_sectors_on_crash: ld.stats.torn_sectors_on_crash,
                        io_errors_injected: ld.stats.io_errors_injected,
                        total_delay_ns: ld.stats.total_delay_ns,
                        backing_file_bytes: 0,
                    },
                    faults: ld.faults,
                    rng_state: ld.rng_state,
                })
            }
        };
        nodes.push(rewind_vmm::cluster::ClusterNodeKeyframe {
            keyframe: ln.keyframe,
            idle: ln.idle,
            net_rx_pending: ln.net_rx_pending,
            cluster_ns: ln.cluster_ns,
            boot_cluster_ns: ln.boot_cluster_ns,
            local_base_ns: ln.local_base_ns,
            boot_count: ln.boot_count,
            step_base: ln.step_base,
            exited: ln.exited,
            paused: ln.paused,
            clock_drift_ppm: ln.clock_drift_ppm,
            reset_switches_next: ln.reset_switches_next,
            reset_io_next: ln.reset_io_next,
            disk,
            pending_rx: ln.pending_rx,
            pending_vsock_responses: Vec::new(),
            coverage_carry: None,
        });
    }
    if wrote_pages
        && let Some(s) = store
    {
        s.sync()?;
    }
    Ok(ClusterKeyframe {
        cluster_step: legacy.cluster_step,
        cluster_ns: legacy.cluster_ns,
        parent: legacy.parent,
        switch: legacy.switch,
        nodes,
        switch_config: None,
        node_schedules: Vec::new(),
        node_base_seeds: Vec::new(),
        dynamic_faults: Vec::new(),
    })
}

/// Single authoritative validator for the `(disk_image, disk_image_hash)` pair
/// in a cluster node manifest, shared by GC and restore (#1134, #1161).
///
/// Older manifests that omit both fields are valid (`Ok(None)`). Any partial
/// pair (only `disk_image` or only `disk_image_hash`) or malformed hex digest
/// fails closed.
pub(crate) fn validate_manifest_disk_image_pair<'a>(
    node_label: &str,
    disk_image: Option<&'a Path>,
    disk_image_hash: Option<&'a str>,
) -> Result<Option<(&'a Path, [u8; 32])>> {
    match (disk_image, disk_image_hash) {
        (None, None) => Ok(None),
        (None, Some(_)) => bail!(
            "cluster node {node_label} manifest has `disk_image_hash` without `disk_image`"
        ),
        (Some(_), None) => bail!(
            "cluster node {node_label} manifest has `disk_image` without `disk_image_hash`"
        ),
        (Some(img), Some(hex)) => {
            let parsed = blake3::Hash::from_hex(hex).with_context(|| {
                format!("invalid recorded disk_image_hash {hex:?} for node {node_label}")
            })?;
            Ok(Some((img, *parsed.as_bytes())))
        }
    }
}

/// Single authoritative extractor for image paths (`spec.image` and
/// `disk_image`) named by a cluster manifest JSON blob (recorded `cluster.json`
/// or embedded inside an exported snapshot). Fails closed if `nodes` is missing
/// or the JSON is malformed.
pub(crate) fn extract_cluster_manifest_images(bytes: &[u8]) -> Result<Vec<PathBuf>> {
    peek_cluster_manifest_version(bytes)?;
    #[derive(serde::Deserialize)]
    struct MinNode {
        #[serde(default)]
        name: Option<String>,
        spec: serde_json::Map<String, serde_json::Value>,
        #[serde(default)]
        disk_image: Option<PathBuf>,
        #[serde(default)]
        disk_image_hash: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct MinManifest {
        nodes: Vec<MinNode>,
    }
    let manifest: MinManifest = serde_json::from_slice(bytes)?;
    let mut images = Vec::new();
    for (idx, node) in manifest.nodes.into_iter().enumerate() {
        let label = node
            .name
            .as_deref()
            .map(|n| format!("{n:?}"))
            .unwrap_or_else(|| format!("#{idx}"));
        let image_val = node
            .spec
            .get("image")
            .context("cluster node spec is missing required `image` field")?;
        if let Some(img) = serde_json::from_value::<Option<PathBuf>>(image_val.clone())
            .context("decoding cluster node `spec.image`")?
        {
            images.push(img);
        }
        if let Some((disk_img, _)) = validate_manifest_disk_image_pair(
            &label,
            node.disk_image.as_deref(),
            node.disk_image_hash.as_deref(),
        )? {
            images.push(disk_img.to_path_buf());
        }
    }
    Ok(images)
}

/// Computes the exact guest RAM page count for every node in `manifest`,
/// sharing [`rewind_vmm::ram_pages_for_mem_bytes`] with [`Machine::create`]
/// and [`Machine::restore`].
pub(crate) fn manifest_node_ram_pages(manifest: &ClusterManifest) -> Result<Vec<usize>> {
    manifest
        .nodes
        .iter()
        .map(|node| {
            let mem_bytes = node
                .spec
                .mem_mib
                .checked_shl(20)
                .with_context(|| format!("node {:?} memory size {} MiB overflows", node.name, node.spec.mem_mib))?;
            rewind_vmm::ram_pages_for_mem_bytes(mem_bytes)
                .with_context(|| format!("node {:?} configured memory is invalid", node.name))
        })
        .collect()
}

/// Validates every live node's per-boot RAM keyframe chains across a sequence
/// of decoded keyframes against `manifest`, sharing
/// [`rewind_vmm::snapshot::validate_keyframe_chain`] with [`Machine::restore`].
fn validate_node_ram_chains<'a, T>(
    kfs: &'a [T],
    manifest: &ClusterManifest,
    node_count_of: impl Fn(&T) -> usize,
    node_kf_of: impl Fn(&'a T, usize) -> (u32, Option<&'a rewind_vmm::snapshot::Keyframe>),
) -> Result<()> {
    let ram_pages = manifest_node_ram_pages(manifest)?;
    let node_count = ram_pages.len();
    for (kf_idx, kf) in kfs.iter().enumerate() {
        let actual = node_count_of(kf);
        if actual != node_count {
            bail!(
                "cluster keyframe {kf_idx} has {actual} nodes, manifest has {node_count}"
            );
        }
    }
    for (idx, &node_ram_pages) in ram_pages.iter().enumerate() {
        let mut by_boot: BTreeMap<u32, Vec<&rewind_vmm::snapshot::Keyframe>> = BTreeMap::new();
        for kf in kfs {
            let (boot_count, opt_kf) = node_kf_of(kf, idx);
            if let Some(node_kf) = opt_kf {
                let chain = by_boot.entry(boot_count).or_default();
                if node_kf.parent.is_none() && !chain.is_empty() {
                    rewind_vmm::snapshot::validate_keyframe_chain(chain, node_ram_pages)
                        .with_context(|| {
                            format!(
                                "validating RAM keyframe chain for node {:?} boot {boot_count}",
                                manifest.nodes[idx].name
                            )
                        })?;
                    chain.clear();
                }
                chain.push(node_kf);
            }
        }
        for (boot_count, chain) in by_boot {
            rewind_vmm::snapshot::validate_keyframe_chain(&chain, node_ram_pages)
                .with_context(|| {
                    format!(
                        "validating RAM keyframe chain for node {:?} boot {boot_count}",
                        manifest.nodes[idx].name
                    )
                })?;
        }
    }
    Ok(())
}

/// Validates per-boot RAM keyframe chains, page bounds, and VirtIO v2 device
/// topology for current (v4/v7/v8/v9/v10) cluster keyframes against `manifest` (#1422).
pub(crate) fn validate_cluster_keyframe_ram(
    kfs: &[ClusterKeyframe],
    manifest: &ClusterManifest,
) -> Result<()> {
    validate_node_ram_chains(
        kfs,
        manifest,
        |kf| kf.nodes.len(),
        |kf, idx| (kf.nodes[idx].boot_count, kf.nodes[idx].keyframe.as_ref()),
    )?;
    validate_cluster_keyframe_virtio(kfs, manifest)
}

/// Validates that every live keyframe's VirtIO v2 device set agrees with the
/// node's boot manifest (`virtio_devices && virtio_devices_v2` and disk
/// attachment), shared by restore and `rewind gc`.
pub(crate) fn validate_cluster_keyframe_virtio(
    kfs: &[ClusterKeyframe],
    manifest: &ClusterManifest,
) -> Result<()> {
    for (kf_idx, kf) in kfs.iter().enumerate() {
        for (node_idx, (node_kf, node_m)) in kf.nodes.iter().zip(manifest.nodes.iter()).enumerate() {
            let Some(vkf) = node_kf.keyframe.as_ref() else {
                continue;
            };
            if node_m.x86_nested_kvm && !node_m.nested_kvm {
                bail!(
                    "cluster keyframe {kf_idx} node {node_idx} ({:?}) manifest enables \
                     x86_nested_kvm without nested_kvm",
                    node_m.name
                );
            }
            match (node_m.x86_nested_kvm, vkf.nested_state()) {
                (true, Some(ns)) => {
                    rewind_vmm::validate_x86_nested_state(ns).with_context(|| {
                        format!(
                            "cluster keyframe {kf_idx} node {node_idx} ({:?}) invalid x86 nested KVM state",
                            node_m.name
                        )
                    })?;
                }
                (true, None) => {
                    bail!(
                        "cluster keyframe {kf_idx} node {node_idx} ({:?}) is missing required \
                         x86 nested KVM state for an x86_nested_kvm node",
                        node_m.name
                    );
                }
                (false, Some(_)) => {
                    bail!(
                        "cluster keyframe {kf_idx} node {node_idx} ({:?}) contains x86 nested KVM \
                         state while manifest disables x86_nested_kvm",
                        node_m.name
                    );
                }
                (false, None) => {}
            }
            let v = vkf.virtio_state();
            let v2_expected = node_m.virtio_devices && node_m.virtio_devices_v2;
            if !v2_expected {
                if v.has_v2_devices() {
                    bail!(
                        "cluster keyframe {kf_idx} node {node_idx} ({:?}) contains v2 VirtIO \
                         device state while manifest disables virtio_devices_v2",
                        node_m.name
                    );
                }
                continue;
            }
            if v.console.is_none() || v.rng.is_none() {
                bail!(
                    "cluster keyframe {kf_idx} node {node_idx} ({:?}) is missing required \
                     virtio-console/virtio-rng state for a virtio_devices_v2 node",
                    node_m.name
                );
            }
            if v.blk.is_some() != node_kf.disk.is_some() {
                bail!(
                    "cluster keyframe {kf_idx} node {node_idx} ({:?}) virtio-blk presence ({}) \
                     disagrees with node disk presence ({})",
                    node_m.name,
                    v.blk.is_some(),
                    node_kf.disk.is_some()
                );
            }
        }
    }
    Ok(())
}

/// Validates per-boot RAM keyframe chains and page bounds for legacy v3
/// cluster keyframes against `manifest` (#1422).
pub(crate) fn validate_v3_cluster_keyframe_ram(
    kfs: &[LegacyClusterKeyframeV3],
    manifest: &ClusterManifest,
) -> Result<()> {
    validate_node_ram_chains(
        kfs,
        manifest,
        |kf| kf.nodes.len(),
        |kf, idx| (kf.nodes[idx].boot_count, kf.nodes[idx].keyframe.as_ref()),
    )
}

/// Scans a recorded cluster run directory's sorted `.ckf` keyframe sequence,
/// validating every keyframe (including per-boot RAM chains and page bounds
/// against the run's `cluster.json` manifest) and returning every referenced
/// non-zero page hash and `disk.base_image` path (#1422).
pub(crate) fn scan_cluster_dir_keyframes(dir: &Path) -> Result<(Vec<[u8; 32]>, Vec<PathBuf>)> {
    let kf_dir = dir.join(CLUSTER_KEYFRAMES_DIR);
    let entries = match fs::read_dir(&kf_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(e) => return Err(e).with_context(|| format!("reading {}", kf_dir.display())),
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|e| e == CLUSTER_KEYFRAME_EXT)
        {
            files.push(path);
        }
    }
    if files.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    files.sort();
    let mut decoded = Vec::with_capacity(files.len());
    for path in &files {
        let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let kf = parse_keyframe_file(&bytes).with_context(|| {
            format!(
                "decoding recorded cluster keyframe {} (repair or remove the cluster before running gc)",
                path.display()
            )
        })?;
        decoded.push(kf);
    }
    let manifest_path = dir.join(CLUSTER_MANIFEST);
    let manifest_bytes = fs::read(&manifest_path).with_context(|| {
        format!(
            "reading {} to validate recorded cluster keyframes (repair or remove the cluster before running gc)",
            manifest_path.display()
        )
    })?;
    let manifest: ClusterManifest = parse_cluster_manifest(&manifest_bytes).with_context(|| {
        format!(
            "decoding {} to validate recorded cluster keyframes (repair or remove the cluster before running gc)",
            manifest_path.display()
        )
    })?;
    let _ = validate_manifest_and_collect_images(&manifest).with_context(|| {
        format!(
            "validating {} for recorded cluster keyframes",
            manifest_path.display()
        )
    })?;
    validate_node_ram_chains(
        &decoded,
        &manifest,
        |kf| match kf {
            DecodedKeyframeFile::Current(c) => c.nodes.len(),
            DecodedKeyframeFile::LegacyV3(c) => c.nodes.len(),
        },
        |kf, idx| match kf {
            DecodedKeyframeFile::Current(c) => {
                (c.nodes[idx].boot_count, c.nodes[idx].keyframe.as_ref())
            }
            DecodedKeyframeFile::LegacyV3(c) => {
                (c.nodes[idx].boot_count, c.nodes[idx].keyframe.as_ref())
            }
        },
    )
    .with_context(|| {
        format!(
            "validating recorded cluster keyframes under {} (repair or remove the cluster before running gc)",
            kf_dir.display()
        )
    })?;

    let mut hashes = Vec::new();
    let mut images = Vec::new();
    for kf in &decoded {
        match kf {
            DecodedKeyframeFile::Current(c) => {
                validate_cluster_keyframe_virtio(std::slice::from_ref(c), &manifest)
                    .with_context(|| {
                        format!(
                            "validating recorded cluster VirtIO topology under {} (repair or remove the cluster before running gc)",
                            kf_dir.display()
                        )
                    })?;
                collect_keyframe_live_assets(c, &mut hashes, &mut images)?;
            }
            DecodedKeyframeFile::LegacyV3(c) => {
                collect_v3_keyframe_live_assets(c, &mut hashes);
            }
        }
    }
    Ok((hashes, images))
}

/// Validates the pure-data manifest invariants enforced by
/// [`config_from_manifest`] (format version, network config JSON, `stop_when`,
/// per-node `role`, memory bounds, and `(disk_image, disk_image_hash)` pairs)
/// and returns every image path (`spec.image` and `disk_image`) named by
/// `manifest`.
pub(crate) fn validate_manifest_and_collect_images(
    manifest: &ClusterManifest,
) -> Result<Vec<PathBuf>> {
    check_cluster_manifest_version(manifest.version)?;
    let _: NetSwitchConfig = serde_json::from_value(manifest.network_json.clone())
        .context("decoding cluster network configuration from manifest")?;
    parse_stop_when(Some(&manifest.stop_when), false)?;
    let _ = manifest_node_ram_pages(manifest)?;
    let mut images = Vec::new();
    for node in &manifest.nodes {
        parse_role(Some(&node.role))?;
        if let Some(img) = &node.spec.image {
            images.push(img.clone());
        }
        let label = format!("{:?}", node.name);
        if let Some((disk_img, _)) = validate_manifest_disk_image_pair(
            &label,
            node.disk_image.as_deref(),
            node.disk_image_hash.as_deref(),
        )? {
            images.push(disk_img.to_path_buf());
        }
    }
    Ok(images)
}

/// Collects every non-zero content-addressed page hash (guest RAM and disk
/// blocks) and `disk.base_image` path referenced by a v4/v7 [`ClusterKeyframe`],
/// enforcing the same structural invariants as
/// [`rewind_vmm::disk::VirtualDisk::from_snapshot`] via [`validate_keyframe`] (#1207).
pub(crate) fn collect_keyframe_live_assets(
    ckf: &ClusterKeyframe,
    hashes: &mut Vec<[u8; 32]>,
    images: &mut Vec<PathBuf>,
) -> Result<()> {
    validate_keyframe(ckf)?;
    for node in &ckf.nodes {
        if let Some(kf) = &node.keyframe {
            hashes.extend(
                kf.pages
                    .iter()
                    .map(|&(_, h)| h)
                    .filter(|h| *h != rewind_vmm::snapshot::ZERO_PAGE),
            );
        }
        if let Some(disk) = &node.disk {
            if let Some(base) = &disk.base_image {
                images.push(base.clone());
            }
            hashes.extend(disk.referenced_hashes());
        }
    }
    Ok(())
}

/// Collects every non-zero guest RAM page hash referenced by a legacy v3
/// [`LegacyClusterKeyframeV3`] (v3 disk blocks were stored inline).
pub(crate) fn collect_v3_keyframe_live_assets(
    ckf: &LegacyClusterKeyframeV3,
    hashes: &mut Vec<[u8; 32]>,
) {
    for node in &ckf.nodes {
        if let Some(kf) = &node.keyframe {
            hashes.extend(
                kf.pages
                    .iter()
                    .map(|&(_, h)| h)
                    .filter(|h| *h != rewind_vmm::snapshot::ZERO_PAGE),
            );
        }
    }
}

/// Extracts every non-zero content-addressed page hash (guest RAM and disk
/// blocks) and every `disk.base_image` path referenced by a `.ckf` file,
/// sharing [`parse_keyframe_file`] with restore so `rewind gc` validates
/// identically and fails closed on corrupt or unsupported keyframes.
#[cfg(test)]
pub(crate) fn decode_keyframe_live_assets(bytes: &[u8]) -> Result<(Vec<[u8; 32]>, Vec<PathBuf>)> {
    let mut hashes = Vec::new();
    let mut images = Vec::new();
    match parse_keyframe_file(bytes)? {
        DecodedKeyframeFile::Current(ckf) => {
            collect_keyframe_live_assets(&ckf, &mut hashes, &mut images)?;
        }
        DecodedKeyframeFile::LegacyV3(ckf) => {
            collect_v3_keyframe_live_assets(&ckf, &mut hashes);
        }
    }
    Ok((hashes, images))
}

/// Prepared, deterministic cluster ready to boot and execute.
#[derive(Clone, Debug)]
pub struct PreparedCluster {
    pub id: RunId,
    pub manifest: ClusterManifest,
    pub cluster_config: ClusterConfig,
}

/// Reusable prepared cluster template for high-throughput schedule/seed
/// exploration (`check_cluster`). Resolves root images, Nix closures, `initrd`
/// bytes, and job archives once up front so each trial only updates RNG seeds,
/// schedules, and fault-window settings in memory.
#[derive(Clone, Debug)]
pub struct PreparedClusterTemplate {
    base: PreparedCluster,
    base_latency_ns: u64,
    base_jitter_ns: u64,
    spec_nemesis: Option<NemesisConfig>,
    default_nemesis: NemesisConfig,
}

impl PreparedClusterTemplate {
    /// Prepares a reusable template once from `spec_file`.
    pub fn prepare(
        home: &Home,
        guest: &Guest,
        spec_file: &ClusterSpecFile,
        spec_dir: &Path,
        spec_source: &str,
        base_opts: &ClusterRunOptions,
    ) -> Result<Self> {
        let mut init_opts = base_opts.clone();
        init_opts.schedule = 0;
        init_opts.nemesis_enabled = false;
        let base = prepare_cluster(home, guest, spec_file, spec_dir, spec_source, &init_opts)?;

        let base_latency_ns = spec_file
            .network
            .latency_us
            .map(|us| us * 1_000)
            .or_else(|| spec_file.network.latency_ms.map(|ms| ms * 1_000_000))
            .unwrap_or(DEFAULT_LATENCY_NS);
        let base_jitter_ns = spec_file
            .network
            .jitter_us
            .map(|us| us * 1_000)
            .or_else(|| spec_file.network.jitter_ms.map(|ms| ms * 1_000_000))
            .unwrap_or(0);

        let name_to_idx: HashMap<&str, usize> = base
            .manifest
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.name.as_str(), i))
            .collect();
        let eligible_service_nodes: Vec<usize> = base
            .cluster_config
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.role == NodeRole::Service)
            .map(|(i, _)| i)
            .collect();
        let spec_nemesis = if let Some(n) = &spec_file.nemesis {
            let mut protected = std::collections::BTreeSet::new();
            for pname in &n.protect_nodes {
                let &idx = name_to_idx.get(pname.as_str()).with_context(|| {
                    format!("nemesis.protect_nodes references unknown node {pname:?}")
                })?;
                protected.insert(idx);
            }
            let eligible_nodes: Vec<usize> = eligible_service_nodes
                .iter()
                .copied()
                .filter(|i| !protected.contains(i))
                .collect();
            Some(NemesisConfig {
                tick_ns: n.tick_ms.saturating_mul(1_000_000).max(1_000_000),
                partition_prob_ppm: n.partition_prob_ppm,
                heal_prob_ppm: n.heal_prob_ppm,
                crash_prob_ppm: n.crash_prob_ppm,
                restart_prob_ppm: n.restart_prob_ppm,
                max_crashed: n.max_crashed,
                eligible_nodes,
                clog_prob_ppm: n.clog_prob_ppm,
                pause_prob_ppm: n.pause_prob_ppm,
                asymmetric_partition_prob_ppm: n.asymmetric_partition_prob_ppm,
                clock_step_prob_ppm: n.clock_step_prob_ppm,
                max_clock_step_ns: n.max_clock_step_ms.saturating_mul(1_000_000),
                clock_drift_prob_ppm: n.clock_drift_prob_ppm,
                max_clock_drift_ppm: n.max_clock_drift_ppm,
            })
        } else {
            None
        };
        let default_nemesis = NemesisConfig {
            tick_ns: 100_000_000,
            partition_prob_ppm: 100_000,
            heal_prob_ppm: 250_000,
            crash_prob_ppm: 40_000,
            restart_prob_ppm: 300_000,
            max_crashed: 1,
            eligible_nodes: eligible_service_nodes,
            ..NemesisConfig::default()
        };

        Ok(Self {
            base,
            base_latency_ns,
            base_jitter_ns,
            spec_nemesis,
            default_nemesis,
        })
    }

    /// Prepared base manifest (resolved epoch, node image hashes, and run ID).
    pub fn base_manifest(&self) -> &ClusterManifest {
        &self.base.manifest
    }

    /// Prepared base cluster ID hashing all resolved node specs and images.
    pub fn base_id(&self) -> &RunId {
        &self.base.id
    }

    fn effective_nemesis(&self, schedule: u64, nemesis_enabled: bool) -> Option<NemesisConfig> {
        if let Some(n) = &self.spec_nemesis {
            if schedule != 0 || nemesis_enabled {
                Some(n.clone())
            } else {
                None
            }
        } else if nemesis_enabled && schedule != 0 {
            Some(self.default_nemesis.clone())
        } else {
            None
        }
    }

    /// Materializes only the [`ClusterConfig`] for an in-memory trial without
    /// rebuilding manifests, hashing IDs, or re-reading `initrd` / images.
    pub fn materialize_config(
        &self,
        seed: u64,
        schedule: u64,
        fault_window: Range<u64>,
        nemesis_enabled: bool,
        buggify_enabled: bool,
        parallel: bool,
    ) -> ClusterConfig {
        let mut cfg = self.base.cluster_config.clone();
        cfg.parallel = parallel;
        cfg.network.seed = mix64(seed ^ schedule.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        cfg.network.jitter_ns = if schedule != 0 && self.base_jitter_ns == 0 {
            self.base_latency_ns / 4
        } else {
            self.base_jitter_ns
        };
        cfg.network.fault_window = fault_window;
        cfg.network.nemesis = self.effective_nemesis(schedule, nemesis_enabled);
        cfg.network.buggify_enabled = buggify_enabled;

        for (idx, (node_cfg, node_manifest)) in cfg
            .nodes
            .iter_mut()
            .zip(self.base.manifest.nodes.iter())
            .enumerate()
        {
            let node_seed = mix64(seed ^ (idx as u64).wrapping_add(1));
            let node_schedule = if schedule == 0 {
                0
            } else {
                mix64(schedule ^ ((idx as u64 + 1).wrapping_mul(0x517c_c1b7_2722_0a95))).max(1)
            };
            let mut spec = node_manifest.spec.clone();
            spec.seed = node_seed;
            spec.schedule = node_schedule;
            node_cfg.config.seed = spec.rng_seed();
            node_cfg.config.schedule = spec.schedule();
            node_cfg.base_seed = node_seed;
        }
        cfg
    }

    /// Materializes a full [`PreparedCluster`] (including manifest & cluster ID)
    /// for recording a run on disk without re-reading `initrd` / images.
    pub fn materialize(
        &self,
        seed: u64,
        schedule: u64,
        fault_window: Range<u64>,
        nemesis_enabled: bool,
        buggify_enabled: bool,
        parallel: bool,
    ) -> Result<PreparedCluster> {
        let cfg = self.materialize_config(
            seed,
            schedule,
            fault_window.clone(),
            nemesis_enabled,
            buggify_enabled,
            parallel,
        );
        let mut manifest = self.base.manifest.clone();
        for (idx, nm) in manifest.nodes.iter_mut().enumerate() {
            nm.spec.seed = mix64(seed ^ (idx as u64).wrapping_add(1));
            nm.spec.schedule = if schedule == 0 {
                0
            } else {
                mix64(schedule ^ ((idx as u64 + 1).wrapping_mul(0x517c_c1b7_2722_0a95))).max(1)
            };
        }
        let network_json = serde_json::to_value(&cfg.network)?;
        let id = compute_cluster_id(
            &manifest.nodes,
            &network_json,
            cfg.stop_when,
            cfg.max_virtual_ns,
            cfg.slice_ns,
        );
        manifest.id = id.clone();
        manifest.seed = seed;
        manifest.schedule = schedule;
        manifest.fault_window_from_ns = fault_window.start;
        manifest.fault_window_until_ns = fault_window.end;
        manifest.network_json = network_json;
        manifest.created = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_secs();
        Ok(PreparedCluster {
            id,
            manifest,
            cluster_config: cfg,
        })
    }
}

fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn parse_cidr(cidr: &str) -> Result<(Ipv4Addr, u8)> {
    let (ip_str, prefix_str) = cidr
        .split_once('/')
        .with_context(|| format!("subnet {cidr:?} must be CIDR like 10.0.0.0/24"))?;
    let ip: Ipv4Addr = ip_str
        .parse()
        .with_context(|| format!("invalid subnet IP {ip_str:?}"))?;
    let prefix: u8 = prefix_str
        .parse()
        .with_context(|| format!("invalid subnet prefix {prefix_str:?}"))?;
    if prefix > 30 {
        bail!("subnet prefix /{prefix} is too narrow for a multi-node cluster");
    }
    Ok((ip, prefix))
}

pub(crate) fn parse_role(s: Option<&str>) -> Result<NodeRole> {
    match s.unwrap_or("service") {
        "service" => Ok(NodeRole::Service),
        "driver" => Ok(NodeRole::Driver),
        other => bail!("unknown node role {other:?}; expected \"service\" or \"driver\""),
    }
}

fn role_str(r: NodeRole) -> &'static str {
    match r {
        NodeRole::Service => "service",
        NodeRole::Driver => "driver",
    }
}

pub(crate) fn parse_stop_when(s: Option<&str>, has_driver: bool) -> Result<StopWhen> {
    match s {
        None => Ok(if has_driver {
            StopWhen::Driver
        } else {
            StopWhen::All
        }),
        Some("all") => Ok(StopWhen::All),
        Some("any") => Ok(StopWhen::Any),
        Some("driver") => Ok(StopWhen::Driver),
        Some(other) => bail!("unknown stop_when {other:?}; expected \"all\", \"any\", or \"driver\""),
    }
}

fn stop_when_str(s: StopWhen) -> &'static str {
    match s {
        StopWhen::All => "all",
        StopWhen::Any => "any",
        StopWhen::Driver => "driver",
    }
}

/// Resolves a node root path (directory, `.erofs`, or `.tar`) into a cached
/// EROFS image in `home`, identical to `rewind run --root`.
fn resolve_root_image(home: &Home, root: &Path) -> Result<(PathBuf, String)> {
    if root.is_dir() {
        let key = crate::image::dir_key(root)?;
        let out = home.images().join(format!("dir-{}.erofs", &key[..32]));
        if !out.exists() {
            let tmp = crate::image::temp_beside(&out);
            crate::image::from_dir(root, &tmp)?;
            crate::image::place(&tmp, &out)?;
        }
        let hash = crate::image::hash_file(&out)?;
        return Ok((out, hash));
    }
    if root.extension().is_some_and(|e| e == "erofs") {
        let hash = crate::image::hash_file(root)?;
        return Ok((root.to_path_buf(), hash));
    }
    let key = crate::image::hash_file(root)?;
    let out = home.images().join(format!("tar-{}.erofs", &key[..32]));
    if !out.exists() {
        let tmp = crate::image::temp_beside(&out);
        crate::image::from_tar(root, &tmp)?;
        crate::image::place(&tmp, &out)?;
    }
    let hash = crate::image::hash_file(&out)?;
    Ok((out, hash))
}

/// Resolves Nix installables or `/nix/store/...` paths into a cached EROFS
/// store image in `home` and returns `(image_path, image_hash, bin_dirs)`.
fn resolve_nix_packages(
    home: &Home,
    installables: &[String],
    cache: &mut HashMap<Vec<String>, (PathBuf, String, Vec<String>)>,
) -> Result<(PathBuf, String, Vec<String>)> {
    let mut cache_key = installables.to_vec();
    cache_key.sort();
    cache_key.dedup();
    if let Some(hit) = cache.get(&cache_key) {
        return Ok(hit.clone());
    }

    let (outputs, closure) = crate::nix::packages(installables)?;
    let bins: Vec<String> = outputs
        .iter()
        .map(|o| o.join("bin"))
        .filter(|b| b.is_dir())
        .map(|b| b.display().to_string())
        .collect();

    let key = blake3::hash(
        closure
            .iter()
            .map(|p| p.to_string_lossy())
            .collect::<Vec<_>>()
            .join("\n")
            .as_bytes(),
    )
    .to_hex();
    let out = home.images().join(format!("nix-{}.erofs", &key[..32]));
    if !out.exists() {
        let tmp = crate::image::temp_beside(&out);
        let store = Path::new(crate::nix::STORE);
        crate::image::from_store_paths(store, &closure, &tmp)?;
        crate::image::place(&tmp, &out)?;
    }
    let hash = crate::image::hash_file(&out)?;
    let resolved = (out, hash, bins);
    cache.insert(cache_key, resolved.clone());
    Ok(resolved)
}

fn merge_packages(cluster_pkgs: &[String], node_pkgs: &[String]) -> Vec<String> {
    let mut merged = Vec::with_capacity(cluster_pkgs.len() + node_pkgs.len());
    for p in cluster_pkgs.iter().chain(node_pkgs.iter()) {
        if !merged.contains(p) {
            merged.push(p.clone());
        }
    }
    merged
}

fn apply_path_env(env: &mut Vec<(String, String)>, extra_bins: &[String]) {
    const DEFAULT_PATH: &str =
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/rewind/tools/bin";
    if let Some((_, val)) = env.iter_mut().find(|(k, _)| k == "PATH") {
        if !extra_bins.is_empty() {
            let prefix = extra_bins.join(":");
            *val = format!("{prefix}:{val}");
        }
    } else if extra_bins.is_empty() {
        env.push(("PATH".into(), DEFAULT_PATH.into()));
    } else {
        env.push(("PATH".into(), format!("{}:{DEFAULT_PATH}", extra_bins.join(":"))));
    }
}

fn parse_env_list(items: &[String]) -> Result<Vec<(String, String)>> {
    items
        .iter()
        .map(|item| {
            let (k, v) = item
                .split_once('=')
                .with_context(|| format!("env entry {item:?} must be KEY=VALUE"))?;
            Ok((k.to_string(), v.to_string()))
        })
        .collect()
}

/// Resolves a [`ClusterSpecFile`] into a deterministic [`PreparedCluster`].
pub fn prepare_cluster(
    home: &Home,
    guest: &Guest,
    spec_file: &ClusterSpecFile,
    spec_dir: &Path,
    spec_source: &str,
    opts: &ClusterRunOptions,
) -> Result<PreparedCluster> {
    if spec_file.nodes.is_empty() {
        bail!("cluster spec {:?} defines no nodes", spec_file.name);
    }

    let subnet = spec_file
        .network
        .subnet
        .as_deref()
        .unwrap_or("10.0.0.0/24");
    let (base_ip, prefix_len) = parse_cidr(subnet)?;
    let base_ip_u32 = u32::from(base_ip);

    // 1. Resolve unique names, IPs, MACs, roles, and /etc/hosts table.
    let mut name_to_idx: HashMap<String, usize> = HashMap::new();
    let mut resolved_ips: Vec<String> = Vec::with_capacity(spec_file.nodes.len());
    let mut hosts: Vec<(String, String)> = Vec::with_capacity(spec_file.nodes.len());
    let mut roles: Vec<NodeRole> = Vec::with_capacity(spec_file.nodes.len());

    for (idx, n) in spec_file.nodes.iter().enumerate() {
        if n.name.is_empty()
            || !n
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            bail!(
                "invalid node name {:?}; use ASCII letters, digits, '-' or '_'",
                n.name
            );
        }
        if name_to_idx.insert(n.name.clone(), idx).is_some() {
            bail!("duplicate node name {:?}", n.name);
        }
        if n.command.is_empty() {
            bail!("node {:?} has an empty command", n.name);
        }
        let ip = match &n.ip {
            Some(ip) => {
                let _: Ipv4Addr = ip
                    .parse()
                    .with_context(|| format!("invalid IPv4 {ip:?} on node {}", n.name))?;
                ip.clone()
            }
            None => Ipv4Addr::from(base_ip_u32 + (idx as u32) + 1).to_string(),
        };
        hosts.push((ip.clone(), n.name.clone()));
        resolved_ips.push(ip);
        roles.push(parse_role(n.role.as_deref())?);
    }

    let has_driver = roles.contains(&NodeRole::Driver);
    let stop_when = parse_stop_when(spec_file.stop_when.as_deref(), has_driver)?;
    let epoch = opts.epoch.unwrap_or_else(default_epoch);
    let extras = rewind_vmm::extras_for(opts.cpu)?;
    let default_mem = opts
        .mem_mib_override
        .or(spec_file.mem_mib)
        .unwrap_or(DEFAULT_CLUSTER_MEM_MIB);
    let default_cores = opts
        .cores_override
        .or(spec_file.cores)
        .unwrap_or(DEFAULT_CORES);
    let max_virtual_ns = opts
        .max_virtual_ms_override
        .or(spec_file.max_virtual_ms)
        .or(Some(DEFAULT_MAX_VIRTUAL_MS))
        .map(|ms| ms.saturating_mul(1_000_000));
    let slice_ns = spec_file
        .slice_us
        .map_or(DEFAULT_SLICE_NS, |us| us.saturating_mul(1_000));

    // 2. Build network & fault config.
    let latency_ns = spec_file
        .network
        .latency_us
        .map(|us| us * 1_000)
        .or_else(|| spec_file.network.latency_ms.map(|ms| ms * 1_000_000))
        .unwrap_or(DEFAULT_LATENCY_NS);
    let jitter_ns = spec_file
        .network
        .jitter_us
        .map(|us| us * 1_000)
        .or_else(|| spec_file.network.jitter_ms.map(|ms| ms * 1_000_000))
        .unwrap_or(0);
    // When schedule != 0 and no explicit jitter was set, introduce mild deterministic
    // jitter (25% of base latency) so schedule exploration reorders packets too!
    let effective_jitter_ns = opts.jitter_ns.unwrap_or(if opts.schedule != 0 && jitter_ns == 0 {
        latency_ns / 4
    } else {
        jitter_ns
    });

    let mut links = Vec::new();
    for l in &spec_file.network.links {
        let &from = name_to_idx
            .get(&l.from)
            .with_context(|| format!("link references unknown node {:?}", l.from))?;
        let &to = name_to_idx
            .get(&l.to)
            .with_context(|| format!("link references unknown node {:?}", l.to))?;
        links.push(LinkOverride {
            from,
            to,
            latency_ns: l
                .latency_us
                .map(|us| us * 1_000)
                .or_else(|| l.latency_ms.map(|ms| ms * 1_000_000)),
            jitter_ns: l
                .jitter_us
                .map(|us| us * 1_000)
                .or_else(|| l.jitter_ms.map(|ms| ms * 1_000_000)),
            drop_ppm: l.drop_ppm,
            duplicate_ppm: None,
        });
    }
    for l in &opts.link_overrides {
        if l.from >= spec_file.nodes.len() || l.to >= spec_file.nodes.len() {
            bail!(
                "link override ({} -> {}) references out-of-range node index",
                l.from,
                l.to
            );
        }
        if let Some(existing) = links.iter_mut().find(|e| e.from == l.from && e.to == l.to) {
            *existing = l.clone();
        } else {
            links.push(l.clone());
        }
    }

    let mut faults = Vec::new();
    for f in &spec_file.faults {
        let at_ns = f.at_ms.saturating_mul(1_000_000);
        let kind = match f.kind.as_str() {
            "partition" => {
                let mut groups = Vec::new();
                for g in &f.groups {
                    let mut idxs = Vec::new();
                    for name in g {
                        let &i = name_to_idx.get(name).with_context(|| {
                            format!("partition fault references unknown node {name:?}")
                        })?;
                        idxs.push(i);
                    }
                    groups.push(idxs);
                }
                FaultKind::Partition { groups }
            }
            "asymmetric_partition" => {
                let mut blocked = Vec::new();
                for (a, b) in &f.blocked {
                    let &ai = name_to_idx
                        .get(a)
                        .with_context(|| format!("fault references unknown node {a:?}"))?;
                    let &bi = name_to_idx
                        .get(b)
                        .with_context(|| format!("fault references unknown node {b:?}"))?;
                    blocked.push((ai, bi));
                }
                FaultKind::AsymmetricPartition { blocked }
            }
            "heal" => FaultKind::Heal,
            "crash" => {
                let name = f
                    .node
                    .as_deref()
                    .context("crash fault requires `node = \"...\"`")?;
                let &i = name_to_idx
                    .get(name)
                    .with_context(|| format!("crash fault references unknown node {name:?}"))?;
                FaultKind::Crash { node: i }
            }
            "restart" => {
                let name = f
                    .node
                    .as_deref()
                    .context("restart fault requires `node = \"...\"`")?;
                let &i = name_to_idx
                    .get(name)
                    .with_context(|| format!("restart fault references unknown node {name:?}"))?;
                FaultKind::Restart { node: i }
            }
            other => bail!("unknown fault kind {other:?}"),
        };
        faults.push(ScheduledFault {
            at_ns,
            at_step: None,
            kind,
        });
    }

    let eligible_service_nodes: Vec<usize> = roles
        .iter()
        .enumerate()
        .filter(|(_, r)| **r == NodeRole::Service)
        .map(|(i, _)| i)
        .collect();
    let nemesis = if let Some(n) = &spec_file.nemesis {
        if opts.schedule != 0 || opts.nemesis_enabled {
            let mut protected = std::collections::BTreeSet::new();
            for pname in &n.protect_nodes {
                let &idx = name_to_idx.get(pname).with_context(|| {
                    format!("nemesis.protect_nodes references unknown node {pname:?}")
                })?;
                protected.insert(idx);
            }
            let eligible_nodes: Vec<usize> = eligible_service_nodes
                .iter()
                .copied()
                .filter(|i| !protected.contains(i))
                .collect();
            Some(NemesisConfig {
                tick_ns: n.tick_ms.saturating_mul(1_000_000).max(1_000_000),
                partition_prob_ppm: n.partition_prob_ppm,
                heal_prob_ppm: n.heal_prob_ppm,
                crash_prob_ppm: n.crash_prob_ppm,
                restart_prob_ppm: n.restart_prob_ppm,
                max_crashed: n.max_crashed,
                eligible_nodes,
                clog_prob_ppm: n.clog_prob_ppm,
                pause_prob_ppm: n.pause_prob_ppm,
                asymmetric_partition_prob_ppm: n.asymmetric_partition_prob_ppm,
                clock_step_prob_ppm: n.clock_step_prob_ppm,
                max_clock_step_ns: n.max_clock_step_ms.saturating_mul(1_000_000),
                clock_drift_prob_ppm: n.clock_drift_prob_ppm,
                max_clock_drift_ppm: n.max_clock_drift_ppm,
            })
        } else {
            None
        }
    } else if opts.nemesis_enabled && opts.schedule != 0 {
        // Default nemesis profile when `--nemesis` is passed on CLI without a `[nemesis]` block.
        Some(NemesisConfig {
            tick_ns: 100_000_000,
            partition_prob_ppm: 100_000,
            heal_prob_ppm: 250_000,
            crash_prob_ppm: 40_000,
            restart_prob_ppm: 300_000,
            max_crashed: 1,
            eligible_nodes: eligible_service_nodes,
            ..NemesisConfig::default()
        })
    } else {
        None
    };

    let mut control_nodes: Vec<rewind_vmm::control::ControlNodeMeta> =
        Vec::with_capacity(spec_file.nodes.len());
    for (idx, n) in spec_file.nodes.iter().enumerate() {
        control_nodes.push(rewind_vmm::control::ControlNodeMeta {
            name: n.name.clone(),
            ip: resolved_ips[idx].clone(),
            zone: n.zone.clone(),
            rack: n.rack.clone(),
            dc: n.dc.clone(),
        });
    }
    // Reserve the last usable host IP in the subnet (e.g. 10.0.0.254 for /24)
    // for the switch-resident `http://rewind` coordinator endpoint unless a
    // user explicitly assigned that exact IP to a node.
    let host_mask: u32 = if prefix_len == 0 {
        u32::MAX
    } else {
        !0u32 >> prefix_len
    };
    let network_u32 = base_ip_u32 & !host_mask;
    let candidate_ctrl_ip = Ipv4Addr::from((network_u32 | host_mask).saturating_sub(1));
    let candidate_ctrl_str = candidate_ctrl_ip.to_string();
    let control_ip = if !resolved_ips.iter().any(|ip| ip == &candidate_ctrl_str) {
        hosts.push((
            candidate_ctrl_str,
            rewind_vmm::control::CONTROL_HOST.to_string(),
        ));
        Some(candidate_ctrl_ip.octets())
    } else {
        None
    };

    let switch_seed = mix64(opts.seed ^ opts.schedule.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let net_config = NetSwitchConfig {
        node_count: spec_file.nodes.len(),
        latency_ns,
        jitter_ns: effective_jitter_ns,
        drop_ppm: spec_file.network.drop_ppm.unwrap_or(0),
        duplicate_ppm: spec_file.network.duplicate_ppm.unwrap_or(0),
        seed: switch_seed,
        fault_window: opts.fault_window_from_ns..opts.fault_window_until_ns,
        links,
        faults,
        nemesis,
        control_ip,
        control_nodes,
        buggify_enabled: opts.buggify_enabled,
    };

    // 3. Build each node's Spec + Config.
    let mut node_manifests = Vec::with_capacity(spec_file.nodes.len());
    let mut node_configs = Vec::with_capacity(spec_file.nodes.len());
    let mut nix_cache: HashMap<Vec<String>, (PathBuf, String, Vec<String>)> = HashMap::new();

    for (idx, n) in spec_file.nodes.iter().enumerate() {
        let mac = mac_for_node(idx);
        let merged_pkgs = merge_packages(&spec_file.packages, &n.packages);
        if n.root.is_some() && !merged_pkgs.is_empty() {
            bail!(
                "node {:?} cannot specify both `root` and Nix `packages`",
                n.name
            );
        }
        let (image, image_hash, root_kind, nix_bins) = if !merged_pkgs.is_empty() {
            let (img, hash, bins) = resolve_nix_packages(home, &merged_pkgs, &mut nix_cache)?;
            (Some(img), Some(hash), Root::Store, bins)
        } else if let Some(p) = &n.root {
            let resolved = if p.is_absolute() {
                p.clone()
            } else {
                spec_dir.join(p)
            };
            let (img, hash) = resolve_root_image(home, &resolved)?;
            (Some(img), Some(hash), Root::Image, Vec::new())
        } else {
            (None, None, Root::Initramfs, Vec::new())
        };
        let mut env = parse_env_list(&n.env)?;
        apply_path_env(&mut env, &nix_bins);
        let files: Vec<JobFile> = n
            .files
            .iter()
            .map(|f| JobFile {
                path: f.path.clone(),
                contents: f.contents.clone(),
            })
            .collect();
        let default_cwd = if root_kind == Root::Store {
            crate::nix::BUILD_DIR
        } else {
            "/"
        };
        let job = Job {
            program: None,
            argv: n.command.clone(),
            env,
            cwd: n.cwd.clone().unwrap_or_else(|| default_cwd.into()),
            uid: n.uid.unwrap_or(0),
            gid: n.gid.unwrap_or(0),
            hostname: n.name.clone(),
            root: root_kind,
            files,
            outputs: Vec::new(),
            output: Output::Plain,
            sandbox: Sandbox::Shared,
            layers: 0,
            boot: None,
            net: Some(NetConfig {
                interface: "eth0".into(),
                ip: resolved_ips[idx].clone(),
                prefix_len,
                gateway: None,
                hosts: hosts.clone(),
            }),
            disk_mount: if n.disk_mib.is_some() || n.disk_image.is_some() {
                match n.disk_mount.as_deref() {
                    Some("") => None,
                    Some(m) => Some(m.to_string()),
                    None => Some("/data".into()),
                }
            } else {
                None
            },
        };

        let (resolved_disk_image, disk_image_hash_bytes, disk_image_hash) = match &n.disk_image {
            Some(raw) => {
                let path = if raw.is_absolute() {
                    raw.clone()
                } else {
                    spec_dir.join(raw)
                };
                if !path.is_file() {
                    bail!(
                        "node {:?} disk_image {} does not exist or is not a regular file",
                        n.name,
                        path.display()
                    );
                }
                let canonical = fs::canonicalize(&path).with_context(|| {
                    format!(
                        "canonicalizing node {:?} disk_image {}",
                        n.name,
                        path.display()
                    )
                })?;
                let hash = rewind_vmm::disk::hash_file(&canonical)?;
                let hex = blake3::Hash::from(hash).to_hex().to_string();
                (Some(canonical), Some(hash), Some(hex))
            }
            None => (None, None, None),
        };

        let node_seed = mix64(opts.seed ^ (idx as u64).wrapping_add(1));
        let node_schedule = if opts.schedule == 0 {
            0
        } else {
            mix64(opts.schedule ^ ((idx as u64 + 1).wrapping_mul(0x517c_c1b7_2722_0a95))).max(1)
        };
        let spec = Spec {
            kernel: guest.kernel.clone(),
            initrd: guest.initrd.clone(),
            kernel_debug: guest.kernel_debug.clone(),
            image,
            image_hash,
            layers: Vec::new(),
            mem_mib: n.mem_mib.unwrap_or(default_mem),
            cores: n.cores.unwrap_or(default_cores),
            seed: node_seed,
            epoch,
            quantum: DEFAULT_QUANTUM,
            schedule: node_schedule,
            schedule_from: 0,
            schedule_until: u64::MAX,
            stall_max: StallMax::default(),
            inherited_schedules: Vec::new(),
            reseeds: Vec::new(),
            cpu: opts.cpu,
            clock: opts.clock,
            preemption: Preemption::AtExits,
            extras,
            virtio_devices: false,
            cmdline: BASE_CMDLINE.to_string(),
            job,
        };
        let skew_ns = n.clock_skew_ms.saturating_mul(1_000_000);
        node_manifests.push(ClusterNodeManifest {
            name: n.name.clone(),
            ip: resolved_ips[idx].clone(),
            mac,
            role: role_str(roles[idx]).to_string(),
            zone: n.zone.clone(),
            rack: n.rack.clone(),
            dc: n.dc.clone(),
            clock_skew_ns: skew_ns,
            clock_drift_ppm: n.clock_drift_ppm,
            display: n.display,
            display_width: n.display_width,
            display_height: n.display_height,
            disk_mib: n.disk_mib,
            disk_image: resolved_disk_image,
            disk_image_hash,
            disk_mount: n.disk_mount.clone(),
            nested_kvm: n.nested_kvm,
            x86_nested_kvm: cfg!(target_arch = "x86_64") && n.nested_kvm,
            // Every new cluster node has a coverage region: its probes,
            // BUGGIFY sites and sanitizer counters are what exploration reads.
            coverage: true,
            virtio_devices: true,
            virtio_devices_v2: true,
            fast_cluster_exits: opts.clock == ClockSource::Exits,
            spec,
        });
        let cfg = node_machine_config(
            home,
            node_manifests.last().expect("pushed above"),
            disk_image_hash_bytes,
        )?;
        node_configs.push(ClusterNodeConfig {
            name: n.name.clone(),
            config: cfg,
            role: roles[idx],
            clock_skew_ns: skew_ns,
            clock_drift_ppm: n.clock_drift_ppm,
            base_seed: node_seed,
        });
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if node_manifests.iter().any(|n| n.x86_nested_kvm) {
        let kvm = rewind_vmm::kvm::open()?;
        rewind_vmm::cpu::check_with_nested(&kvm, opts.cpu, true)?;
    }

    let network_json = serde_json::to_value(&net_config)?;
    let id = compute_cluster_id(&node_manifests, &network_json, stop_when, max_virtual_ns, slice_ns);
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs();

    let manifest = ClusterManifest {
        version: CLUSTER_MANIFEST_VERSION,
        id: id.clone(),
        name: spec_file.name.clone(),
        created,
        spec_source: spec_source.to_string(),
        seed: opts.seed,
        schedule: opts.schedule,
        fault_window_from_ns: opts.fault_window_from_ns,
        fault_window_until_ns: opts.fault_window_until_ns,
        epoch,
        cpu: opts.cpu,
        clock: opts.clock,
        stop_when: stop_when_str(stop_when).to_string(),
        max_virtual_ns,
        stop_at_step: None,
        slice_ns,
        network_json,
        nodes: node_manifests,
        parent: opts.parent.clone(),
        outcome: None,
        verdict: ClusterVerdict::Unfinished,
        trace_hash: None,
        probes: BTreeMap::new(),
        buggify_sites: BTreeMap::new(),
        recorded_by: crate::VERSION.to_string(),
    };

    let cluster_config = ClusterConfig {
        nodes: node_configs,
        network: net_config,
        stop_when,
        max_virtual_ns,
        stop_at_step: None,
        slice_ns,
        parallel: cluster_parallel_enabled(),
    };

    Ok(PreparedCluster {
        id,
        manifest,
        cluster_config,
    })
}

pub(crate) fn compute_cluster_id(
    nodes: &[ClusterNodeManifest],
    network_json: &serde_json::Value,
    stop_when: StopWhen,
    max_virtual_ns: Option<u64>,
    slice_ns: u64,
) -> RunId {
    let mut hasher = blake3::Hasher::new();
    for n in nodes {
        hasher.update(n.name.as_bytes());
        hasher.update(n.ip.as_bytes());
        hasher.update(&n.mac);
        hasher.update(n.role.as_bytes());
        hasher.update(&n.clock_skew_ns.to_le_bytes());
        hasher.update(&n.clock_drift_ppm.to_le_bytes());
        if n.display {
            hasher.update(b"fb");
            hasher.update(
                &n.display_width
                    .unwrap_or(rewind_vmm::pv::FB_DEFAULT_WIDTH)
                    .to_le_bytes(),
            );
            hasher.update(
                &n.display_height
                    .unwrap_or(rewind_vmm::pv::FB_DEFAULT_HEIGHT)
                    .to_le_bytes(),
            );
        }
        if n.disk_mib.is_some() || n.disk_image.is_some() {
            hasher.update(b"disk");
            if let Some(mib) = n.disk_mib {
                hasher.update(&mib.to_le_bytes());
            }
            if let Some(img) = &n.disk_image {
                hasher.update(img.to_string_lossy().as_bytes());
            }
            if let Some(h) = &n.disk_image_hash {
                hasher.update(h.as_bytes());
            }
            if let Some(m) = &n.disk_mount {
                hasher.update(m.as_bytes());
            }
        }
        if n.coverage {
            hasher.update(b"coverage=1");
        }
        if n.nested_kvm {
            hasher.update(b"nested_kvm=1");
        }
        if n.x86_nested_kvm {
            hasher.update(b"x86_nested_kvm=1");
        }
        if n.virtio_devices {
            hasher.update(b"virtio_devices=1");
        }
        if n.virtio_devices_v2 {
            hasher.update(b"virtio_devices_v2=1");
        }
        if n.fast_cluster_exits {
            hasher.update(b"fast_cluster_exits=1");
        }
        hasher.update(n.spec.id().as_bytes());
    }
    hasher.update(network_json.to_string().as_bytes());
    hasher.update(stop_when_str(stop_when).as_bytes());
    if let Some(m) = max_virtual_ns {
        hasher.update(&m.to_le_bytes());
    }
    hasher.update(&slice_ns.to_le_bytes());
    let hex = hasher.finalize().to_hex();
    RunId::of_hash(&hex).expect("BLAKE3 hex is longer than RunId")
}

/// Verifies that a node's base `disk_image` still matches its recorded BLAKE3
/// digest and returns the parsed 32-byte digest so `VirtualDisk::open` also
/// validates the exact open file descriptor attached to the guest.
fn verify_and_parse_disk_image_hash(
    node_name: &str,
    disk_image: Option<&Path>,
    expected_hex: Option<&str>,
) -> Result<Option<[u8; 32]>> {
    let label = format!("{node_name:?}");
    let Some((img, expected_bytes)) =
        validate_manifest_disk_image_pair(&label, disk_image, expected_hex)?
    else {
        return Ok(None);
    };
    let actual = rewind_vmm::disk::hash_file(img)?;
    if actual != expected_bytes {
        bail!(
            "node {:?} base disk image {} changed on disk (expected {}, got {})",
            node_name,
            img.display(),
            blake3::Hash::from(expected_bytes).to_hex(),
            blake3::Hash::from(actual).to_hex()
        );
    }
    Ok(Some(expected_bytes))
}

/// A node's machine as its manifest describes it. A node recorded before
/// coverage regions existed has none, so it keeps the memory map it was
/// recorded with.
fn node_machine_config(
    home: &Home,
    n: &ClusterNodeManifest,
    preverified_disk_hash: Option<[u8; 32]>,
) -> Result<rewind_vmm::Config> {
    let mut cfg = n.spec.config()?;
    cfg.net = Some(NetDeviceConfig { mac: n.mac });
    cfg.fb = n.display.then(|| FramebufferConfig {
        width: n.display_width.unwrap_or(rewind_vmm::pv::FB_DEFAULT_WIDTH),
        height: n.display_height.unwrap_or(rewind_vmm::pv::FB_DEFAULT_HEIGHT),
    });
    let disk_image_hash = match preverified_disk_hash {
        Some(hash) => Some(hash),
        None => verify_and_parse_disk_image_hash(
            &n.name,
            n.disk_image.as_deref(),
            n.disk_image_hash.as_deref(),
        )?,
    };
    cfg.disk_mib = n.disk_mib;
    cfg.disk_image = n.disk_image.clone();
    cfg.disk_image_hash = disk_image_hash;
    cfg.disk_dir = Some(home.disks());
    #[cfg(target_arch = "x86_64")]
    {
        if n.x86_nested_kvm && !n.nested_kvm {
            bail!(
                "node {:?} manifest enables x86_nested_kvm without nested_kvm",
                n.name
            );
        }
        cfg.nested_kvm = n.nested_kvm && n.x86_nested_kvm;
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        cfg.nested_kvm = n.nested_kvm;
    }
    cfg.coverage = n.coverage;
    cfg.virtio_devices = n.virtio_devices;
    cfg.virtio_devices_v2 = n.virtio_devices_v2;
    cfg.fast_cluster_exits = n.fast_cluster_exits;
    Ok(cfg)
}

/// Rebuilds a [`ClusterConfig`] from a persisted [`ClusterManifest`].
pub fn config_from_manifest(home: &Home, manifest: &ClusterManifest) -> Result<ClusterConfig> {
    check_cluster_manifest_version(manifest.version)?;
    let network: NetSwitchConfig = serde_json::from_value(manifest.network_json.clone())
        .context("decoding cluster network configuration from manifest")?;
    let stop_when = parse_stop_when(Some(&manifest.stop_when), false)?;
    let mut nodes = Vec::with_capacity(manifest.nodes.len());
    for n in &manifest.nodes {
        let cfg = node_machine_config(home, n, None)?;
        nodes.push(ClusterNodeConfig {
            name: n.name.clone(),
            config: cfg,
            role: parse_role(Some(&n.role))?,
            clock_skew_ns: n.clock_skew_ns,
            clock_drift_ppm: n.clock_drift_ppm,
            base_seed: n.spec.seed,
        });
    }
    Ok(ClusterConfig {
        nodes,
        network,
        stop_when,
        max_virtual_ns: manifest.max_virtual_ns,
        stop_at_step: manifest.stop_at_step,
        slice_ns: manifest.slice_ns,
        parallel: cluster_parallel_enabled(),
    })
}

/// Recorder that writes per-node `trace.bin` files and binary `network.bin`.
struct ClusterRecorder {
    node_names: Vec<String>,
    traces: Vec<TraceWriter<File>>,
    statuses: Vec<Option<i32>>,
    init_marks: Vec<rewind_trace::InitMarks>,
    net_log: NetLogWriter<File>,
    echo: bool,
    error: Option<anyhow::Error>,
}

impl ClusterRecorder {
    fn create(dir: &Path, node_names: Vec<String>, echo: bool) -> Result<ClusterRecorder> {
        let mut traces = Vec::with_capacity(node_names.len());
        for name in &node_names {
            let ndir = dir.join(CLUSTER_NODES_DIR).join(name);
            fs::create_dir_all(&ndir)?;
            let f = File::create(ndir.join(rewind_trace::manifest::TRACE))?;
            traces.push(TraceWriter::new(f));
        }
        let net_file = File::create(dir.join(CLUSTER_NETWORK_LOG))?;
        let n = node_names.len();
        Ok(ClusterRecorder {
            statuses: vec![None; n],
            init_marks: vec![rewind_trace::InitMarks::default(); n],
            node_names,
            traces,
            net_log: NetLogWriter::new(net_file),
            echo,
            error: None,
        })
    }

    fn flush(self) -> Result<Vec<Option<i32>>> {
        if let Some(err) = self.error {
            return Err(err);
        }
        for t in self.traces {
            t.finish()?;
        }
        self.net_log.finish()?;
        Ok(self.statuses)
    }
}

impl ClusterObserver for ClusterRecorder {
    fn node_record(&mut self, node: usize, step: u64, record: &[u8]) {
        if let Err(e) = self.traces[node].record(step, record) {
            self.error.get_or_insert(e.into());
        }
        let Ok(event) = Event::decode(step, record) else {
            return;
        };
        match &event.kind {
            EventKind::Output { fd, bytes } if self.echo => {
                let text = String::from_utf8_lossy(bytes);
                let name = &self.node_names[node];
                for line in text.lines() {
                    if *fd == 2 {
                        eprintln!("[{name}] {line}");
                    } else {
                        println!("[{name}] {line}");
                    }
                }
            }
            EventKind::Mark { .. } => {
                if let Some(rewind_init::Mark::Exit { status }) =
                    self.init_marks[node].mark(&event)
                {
                    self.statuses[node] = Some(status);
                }
            }
            _ => {}
        }
    }

    fn net_event(&mut self, event: &NetEvent) {
        if let NetEvent::NodeRestart { node, .. } = event
            && let Some(marks) = self.init_marks.get_mut(*node)
        {
            *marks = rewind_trace::InitMarks::default();
        }
        if let Err(e) = self.net_log.record(event) {
            self.error.get_or_insert(e.into());
        }
    }
}

/// A recorded multi-node cluster run on disk.
#[derive(Clone, Debug)]
pub struct ClusterRun {
    pub dir: PathBuf,
    pub manifest: ClusterManifest,
}

impl ClusterRun {
    /// Opens a cluster run directory.
    pub fn open(dir: &Path) -> Result<ClusterRun> {
        let bytes = fs::read(dir.join(CLUSTER_MANIFEST))
            .with_context(|| format!("reading {}", dir.join(CLUSTER_MANIFEST).display()))?;
        let manifest: ClusterManifest = parse_cluster_manifest(&bytes)
            .with_context(|| format!("parsing {}", dir.join(CLUSTER_MANIFEST).display()))?;
        Ok(ClusterRun {
            dir: dir.to_path_buf(),
            manifest,
        })
    }

    /// Lists all cluster runs in `home`, newest first.
    pub fn list(home: &Home) -> Result<Vec<ClusterRun>> {
        let mut runs = Vec::new();
        let entries = match fs::read_dir(home.clusters()) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(runs),
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && let Ok(run) = ClusterRun::open(&entry.path())
            {
                runs.push(run);
            }
        }
        runs.sort_by_key(|r| std::cmp::Reverse(r.manifest.created));
        Ok(runs)
    }

    /// Finds a cluster run by id, prefix, name, `@N`, or directory path.
    pub fn find(home: &Home, query: &str) -> Result<ClusterRun> {
        let as_path = Path::new(query);
        if as_path.join(CLUSTER_MANIFEST).is_file() {
            return ClusterRun::open(as_path);
        }
        let all = ClusterRun::list(home)?;
        if let Some(rest) = query.strip_prefix('@') {
            let n: usize = if rest.is_empty() {
                1
            } else {
                rest.parse()
                    .with_context(|| format!("invalid cluster index {query:?}"))?
            };
            if n == 0 || n > all.len() {
                bail!("no cluster run {query} ({} recorded)", all.len());
            }
            return Ok(all[n - 1].clone());
        }
        let matches: Vec<&ClusterRun> = all
            .iter()
            .filter(|r| r.manifest.id.as_str().starts_with(query))
            .collect();
        if matches.len() == 1 {
            return Ok(matches[0].clone());
        }
        if matches.len() > 1 {
            bail!(
                "cluster prefix {query:?} matches {} runs; give more digits",
                matches.len()
            );
        }
        if let Some(found) = all.iter().find(|r| r.manifest.name == query) {
            return Ok(found.clone());
        }
        bail!("no cluster run matching {query:?}")
    }

    /// Opens one node's standard [`Run`] view inside this cluster directory
    /// (so `rewind log`, `events`, `ps`, `threads` read it directly!).
    pub fn node_run(&self, node_name: &str) -> Result<Run> {
        let ndir = self.dir.join(CLUSTER_NODES_DIR).join(node_name);
        if !ndir.is_dir() {
            let names: Vec<&str> = self.manifest.nodes.iter().map(|n| n.name.as_str()).collect();
            bail!(
                "cluster {} has no node {node_name:?} (nodes: {})",
                self.manifest.id,
                names.join(", ")
            );
        }
        Run::open(&ndir)
    }

    /// Reads all recorded [`NetEvent`]s from binary `network.bin`.
    pub fn net_events(&self) -> Result<Vec<NetEvent>> {
        let file = File::open(self.dir.join(CLUSTER_NETWORK_LOG))?;
        let reader = NetLogReader::new(BufReader::new(file))?;
        let mut events = Vec::new();
        for item in reader {
            events.push(item?);
        }
        Ok(events)
    }

    /// Restores a cluster at the latest recorded keyframe at or before `from_ns`
    /// (or boots from virtual time 0 when `from_ns == 0` or no earlier keyframe
    /// exists).
    fn open_cluster_at(&self, home: &Home, from_ns: u64) -> Result<Cluster> {
        self.open_cluster_at_with_cutoff(home, from_ns, None)
    }

    fn open_cluster_at_with_cutoff(
        &self,
        home: &Home,
        from_ns: u64,
        max_fault_ns: Option<u64>,
    ) -> Result<Cluster> {
        let mut cfg = config_from_manifest(home, &self.manifest)?;
        if let Some(cutoff) = max_fault_ns {
            cfg.network.faults.retain(|f| f.at_ns <= cutoff);
            cfg.network.nemesis = None;
        }
        if from_ns > 0
            && let Ok(keyframes) = load_cluster_keyframes(home, &self.dir, &self.manifest)
            && let Some(idx) = keyframes.iter().rposition(|ckf| ckf.cluster_ns <= from_ns)
            && let Ok(store) = Store::open(&home.store())
        {
            let pages = ReadPages(&store);
            let mut node_traces = Vec::with_capacity(self.manifest.nodes.len());
            let mut traces_ok = true;
            for n in &self.manifest.nodes {
                let tp = self
                    .dir
                    .join(CLUSTER_NODES_DIR)
                    .join(&n.name)
                    .join(rewind_trace::manifest::TRACE);
                match File::open(&tp)
                    .and_then(|f| rewind_trace::Records::new(BufReader::new(f)))
                    .and_then(|r| r.collect::<std::io::Result<Vec<_>>>())
                {
                    Ok(recs) => node_traces.push(recs),
                    Err(_) => {
                        traces_ok = false;
                        break;
                    }
                }
            }
            if traces_ok
                && let Ok(cluster) = Cluster::restore(
                    cfg.clone(),
                    &keyframes[..=idx],
                    &pages,
                    &node_traces,
                    DirtyLog::Off,
                )
            {
                return Ok(cluster);
            }
        }
        Cluster::boot(cfg, DirtyLog::Off)
    }

    /// Replays this cluster run (from the nearest keyframe at or before
    /// `from_ms`, or from boot) and writes every raw transmitted Ethernet
    /// frame in `[from_ms, to_ms]` as a standard nanosecond-resolution `.pcap`
    /// (`LINKTYPE_ETHERNET`) readable by Wireshark, `tshark`, and `tcpdump`.
    pub fn export_pcap(
        &self,
        home: &Home,
        out: &mut dyn Write,
        from_ms: Option<u64>,
        to_ms: Option<u64>,
        node_filter: Option<&str>,
    ) -> Result<PcapStats> {
        let _read_lease = crate::cluster_session::lock_cluster_read(home, self.manifest.id.as_str())?;
        let from_ns = from_ms.map_or(0, |ms| ms.saturating_mul(1_000_000));
        let to_ns = to_ms.map(|ms| ms.saturating_mul(1_000_000));
        let filter = match node_filter {
            Some(name) => {
                let idx = self
                    .manifest
                    .nodes
                    .iter()
                    .position(|n| n.name == name)
                    .with_context(|| {
                        format!("cluster {} has no node {name:?}", self.manifest.id)
                    })?;
                Some((idx, self.manifest.nodes[idx].mac))
            }
            None => None,
        };

        let epoch_secs = self
            .manifest
            .nodes
            .first()
            .map_or(0, |n| n.spec.epoch);

        let mut cluster = self.open_cluster_at(home, from_ns)?;

        write_pcap_header(out)?;
        let mut observer = PcapObserver {
            out,
            epoch_secs,
            from_ns,
            to_ns,
            filter,
            packets: 0,
            bytes: 0,
            error: None,
        };
        let _outcome = cluster.run(&mut observer, to_ns, None)?;
        if let Some(err) = observer.error {
            return Err(err);
        }
        observer.out.flush()?;
        Ok(PcapStats {
            packets: observer.packets,
            bytes: observer.bytes,
            from_ns,
            to_ns: to_ns.unwrap_or_else(|| cluster.cluster_ns()),
        })
    }

    /// Replays this cluster run (fast-forwarding from the nearest keyframe at
    /// or before `from_ms`) and samples `node_name`'s paravirtual framebuffer
    /// (`/dev/fb0`) at `opts.fps` virtual frames per second, writing a
    /// deterministic screencast (`.mp4`, `.webm`, `.gif`, `.png`, or `.raw`)
    /// synced to the exact same virtual-time axis as `rewind cluster pcap`.
    pub fn export_video(
        &self,
        home: &Home,
        node_name: &str,
        out_path: &Path,
        opts: &VideoExportOptions,
    ) -> Result<VideoExportStats> {
        if opts.fps == 0 || opts.fps > 120 {
            bail!("fps must be between 1 and 120 (got {})", opts.fps);
        }
        let node_idx = self
            .manifest
            .nodes
            .iter()
            .position(|n| n.name == node_name)
            .with_context(|| {
                let names: Vec<&str> = self
                    .manifest
                    .nodes
                    .iter()
                    .map(|n| n.name.as_str())
                    .collect();
                format!(
                    "cluster {} has no node {node_name:?} (nodes: {})",
                    self.manifest.id,
                    names.join(", ")
                )
            })?;
        let node = &self.manifest.nodes[node_idx];
        if !node.display {
            bail!(
                "node {node_name:?} in cluster {} was recorded without display=true (no /dev/fb0)",
                self.manifest.id
            );
        }

        let width = node
            .display_width
            .unwrap_or(rewind_vmm::pv::FB_DEFAULT_WIDTH);
        let height = node
            .display_height
            .unwrap_or(rewind_vmm::pv::FB_DEFAULT_HEIGHT);
        let from_ns = opts.from_ms.map_or(0, |ms| ms.saturating_mul(1_000_000));
        let end_ns = opts
            .to_ms
            .map(|ms| ms.saturating_mul(1_000_000))
            .or_else(|| self.manifest.outcome.as_ref().map(|o| o.cluster_ns));

        let mut cluster = self.open_cluster_at(home, from_ns)?;
        let mut noop = NoopObserver;
        let mut hid_overlay = if opts.input_overlay {
            let network: NetSwitchConfig =
                serde_json::from_value(self.manifest.network_json.clone())
                    .context("decoding cluster network configuration for HID overlay")?;
            Some(crate::video_overlay::HidOverlay::from_faults(
                &network.faults,
                node_idx,
            ))
        } else {
            None
        };

        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let ext = out_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mp4")
            .to_ascii_lowercase();
        let single_image = matches!(ext.as_str(), "png" | "bmp" | "ppm" | "jpg" | "jpeg" | "webp");
        let raw_mode = ext == "raw" || ext == "bgr0";

        let mut raw_file: Option<std::io::BufWriter<File>> = None;
        let mut ffmpeg: Option<FfmpegPipe> = None;

        let mut sink_w = width;
        let mut sink_h = height;
        let mut frames = 0u64;
        let mut non_blank_frames = 0u64;
        let mut last_ns = from_ns;
        let mut scratch = Vec::new();

        loop {
            let target_ns = if single_image {
                from_ns
            } else {
                from_ns
                    .saturating_add(frames.saturating_mul(1_000_000_000) / u64::from(opts.fps))
            };
            if !single_image
                && let Some(end) = end_ns
                && target_ns > end
            {
                break;
            }

            let outcome = if target_ns > cluster.cluster_ns() || frames == 0 {
                Some(cluster.run(&mut noop, Some(target_ns), None)?)
            } else {
                None
            };
            last_ns = cluster.cluster_ns();

            let fb = cluster.read_node_framebuffer(node_idx)?;
            let (fw, fh) = match &fb {
                Some((info, pixels)) => {
                    pack_bgr0_frame(info.width, info.height, info.stride, pixels, &mut scratch);
                    if scratch.iter().any(|&b| b != 0) {
                        non_blank_frames += 1;
                    }
                    (info.width, info.height)
                }
                None => {
                    let needed = (sink_w as usize) * (sink_h as usize) * 4;
                    scratch.resize(needed, 0);
                    scratch.fill(0);
                    (sink_w, sink_h)
                }
            };

            if frames == 0 {
                sink_w = fw;
                sink_h = fh;
                if !single_image {
                    if raw_mode {
                        let f = File::create(out_path)
                            .with_context(|| format!("creating {}", out_path.display()))?;
                        raw_file = Some(std::io::BufWriter::new(f));
                    } else {
                        ffmpeg = Some(FfmpegPipe::spawn(
                            out_path, &ext, sink_w, sink_h, opts.fps, false,
                        )?);
                    }
                }
            } else if fw != sink_w || fh != sink_h {
                let needed = (sink_w as usize) * (sink_h as usize) * 4;
                scratch.resize(needed, 0);
            }

            if let Some(overlay) = hid_overlay.as_mut() {
                overlay.draw(&mut scratch, sink_w, sink_h, target_ns);
            }
            if opts.timestamp_overlay {
                crate::video_overlay::draw_timestamp_hud(&mut scratch, sink_w, sink_h, target_ns);
            }

            if single_image {
                write_bgr0_image(out_path, sink_w, sink_h, &scratch)?;
                frames += 1;
                break;
            } else if let Some(f) = raw_file.as_mut() {
                f.write_all(&scratch)?;
            } else if let Some(pipe) = ffmpeg.as_mut() {
                pipe.write_frame(&scratch)?;
            }

            frames += 1;
            if let Some(o) = outcome
                && o.stop != ClusterStop::Paused
            {
                break;
            }
        }

        if let Some(mut f) = raw_file {
            f.flush()?;
        }
        if let Some(pipe) = ffmpeg {
            pipe.finish(out_path)?;
        }

        Ok(VideoExportStats {
            frames,
            width: sink_w,
            height: sink_h,
            fps: opts.fps,
            from_ns,
            to_ns: last_ns,
            non_blank_frames,
        })
    }

    /// Replays this cluster run in one linear pass and builds a low-resolution,
    /// content-deduplicated WebP scrub strip under `clusters/<id>/frames/<node>/`
    /// for instant 60 fps timeline scrubbing.
    pub fn export_frame_strip(
        &self,
        home: &Home,
        node_name: &str,
        fps: u32,
        max_width: u32,
        show_input: bool,
    ) -> Result<crate::frame_strip::FrameStripStats> {
        if fps == 0 || fps > 60 {
            bail!("fps must be between 1 and 60 (got {fps})");
        }
        let node_idx = self
            .manifest
            .nodes
            .iter()
            .position(|n| n.name == node_name)
            .with_context(|| {
                let names: Vec<&str> = self
                    .manifest
                    .nodes
                    .iter()
                    .map(|n| n.name.as_str())
                    .collect();
                format!(
                    "cluster {} has no node {node_name:?} (nodes: {})",
                    self.manifest.id,
                    names.join(", ")
                )
            })?;
        let node = &self.manifest.nodes[node_idx];
        if !node.display {
            bail!(
                "node {node_name:?} in cluster {} was recorded without display=true (no /dev/fb0)",
                self.manifest.id
            );
        }

        let width = node
            .display_width
            .unwrap_or(rewind_vmm::pv::FB_DEFAULT_WIDTH);
        let height = node
            .display_height
            .unwrap_or(rewind_vmm::pv::FB_DEFAULT_HEIGHT);
        let end_ns = self.manifest.outcome.as_ref().map(|o| o.cluster_ns);

        let mut cluster = self.open_cluster_at(home, 0)?;
        let mut noop = NoopObserver;
        let mut hid_overlay = if show_input {
            let network: NetSwitchConfig =
                serde_json::from_value(self.manifest.network_json.clone())
                    .context("decoding cluster network configuration for HID overlay")?;
            Some(crate::video_overlay::HidOverlay::from_faults(
                &network.faults,
                node_idx,
            ))
        } else {
            None
        };

        let mut writer = crate::frame_strip::FrameStripWriter::create(
            &self.dir, node_name, fps, max_width, show_input,
        )?;
        let mut scratch = Vec::new();
        let mut frames = 0u64;

        loop {
            let target_ns = frames.saturating_mul(1_000_000_000) / u64::from(fps);
            if let Some(end) = end_ns
                && target_ns > end
            {
                break;
            }
            let outcome = if target_ns > cluster.cluster_ns() || frames == 0 {
                Some(cluster.run(&mut noop, Some(target_ns), None)?)
            } else {
                None
            };

            let fb = cluster.read_node_framebuffer(node_idx)?;
            let (fw, fh) = match &fb {
                Some((info, pixels)) => {
                    pack_bgr0_frame(info.width, info.height, info.stride, pixels, &mut scratch);
                    (info.width, info.height)
                }
                None => {
                    let needed = (width as usize) * (height as usize) * 4;
                    scratch.resize(needed, 0);
                    scratch.fill(0);
                    (width, height)
                }
            };

            if let Some(overlay) = hid_overlay.as_mut() {
                overlay.draw(&mut scratch, fw, fh, target_ns);
            }
            writer.push_bgr0(target_ns / 1_000_000, fw, fh, &scratch)?;
            frames += 1;

            if let Some(o) = outcome
                && o.stop != ClusterStop::Paused
            {
                break;
            }
        }

        writer.finish()
    }

    /// Restores this recorded cluster into a **read-only in-memory fork** at
    /// `at_ms` (never mutating the recorded run on disk), disarms future
    /// scheduled faults, wires the optional in-process gRPC tunnel channel
    /// receiver and any requested host TCP listeners, and returns
    /// `(Cluster, HostTcpBridge, ForwardReady)`.
    pub fn prepare_forward(
        &self,
        home: &Home,
        at_ms: u64,
        incoming_channels: Option<mpsc::Receiver<crate::forward::IncomingChannel>>,
        bind_ip: std::net::IpAddr,
        specs: &[crate::forward::ForwardSpec],
    ) -> Result<(
        Cluster,
        crate::forward::HostTcpBridge,
        crate::forward::ForwardReady,
    )> {
        let mut all_nodes = Vec::with_capacity(self.manifest.nodes.len());
        for (idx, node) in self.manifest.nodes.iter().enumerate() {
            let guest_ip: Ipv4Addr = node.ip.parse().with_context(|| {
                format!("parsing guest IP {:?} for node {:?}", node.ip, node.name)
            })?;
            all_nodes.push(crate::forward::ClusterNodeTarget {
                name: node.name.clone(),
                node_idx: idx,
                guest_ip: guest_ip.octets(),
                guest_mac: node.mac,
            });
        }

        let mut targets = Vec::with_capacity(specs.len());
        for spec in specs {
            let node = all_nodes
                .iter()
                .find(|n| n.name == spec.node)
                .with_context(|| {
                    let names: Vec<&str> = all_nodes.iter().map(|n| n.name.as_str()).collect();
                    format!(
                        "cluster {} has no node {:?} (nodes: {})",
                        self.manifest.id,
                        spec.node,
                        names.join(", ")
                    )
                })?;
            targets.push(crate::forward::ResolvedForwardTarget {
                node: node.name.clone(),
                node_idx: node.node_idx,
                guest_ip: node.guest_ip,
                guest_mac: node.guest_mac,
                guest_port: spec.guest_port,
                host_port: spec.host_port,
            });
        }

        let at_ns = at_ms.saturating_mul(1_000_000);
        let mut cluster = self.open_cluster_at_with_cutoff(home, at_ns, Some(at_ns))?;
        let mut noop = NoopObserver;
        if at_ns > cluster.cluster_ns() {
            cluster.run(&mut noop, Some(at_ns), None)?;
        }
        cluster.disarm_future_faults();

        // Derive gateway fallback IP (.254 of first guest IP) if control_ip wasn't configured.
        let fallback_ip = all_nodes
            .first()
            .map(|n| [n.guest_ip[0], n.guest_ip[1], n.guest_ip[2], 254])
            .unwrap_or([10, 0, 0, 254]);
        cluster.enable_host_bridge(fallback_ip);
        let ctrl_ip = cluster.control_ip().unwrap_or(fallback_ip);

        let node_names: Vec<String> = all_nodes.iter().map(|n| n.name.clone()).collect();
        let bridge = crate::forward::HostTcpBridge::bind(
            ctrl_ip,
            all_nodes,
            incoming_channels,
            bind_ip,
            targets,
        )?;
        let ready = crate::forward::ForwardReady {
            cluster: self.manifest.id.as_str().to_string(),
            at_ms: cluster.cluster_ns() / 1_000_000,
            read_only_fork: true,
            nodes: node_names,
            forwards: bridge.bound_forwards(),
        };
        Ok((cluster, bridge, ready))
    }

    /// Executes and records a [`PreparedCluster`] into `home`.
    pub fn record(
        home: &Home,
        prepared: &PreparedCluster,
        keyframes: Keyframes,
        echo: bool,
        wall_timeout: Option<Duration>,
    ) -> Result<ClusterRun> {
        let _in_use = home.in_use()?;
        let _cluster_lock =
            crate::cluster_session::lock_cluster_exclusive(home, prepared.id.as_str())?;
        let dir = home.clusters().join(prepared.id.as_str());
        fs::create_dir_all(&dir)?;

        let dirty_log = match keyframes {
            Keyframes::Take | Keyframes::AtExit => DirtyLog::On,
            Keyframes::Skip => DirtyLog::Off,
        };
        let started = Instant::now();
        let deadline = wall_timeout.map(|d| started + d);

        let mut cluster = Cluster::boot(prepared.cluster_config.clone(), dirty_log)?;
        let node_names: Vec<String> = prepared
            .manifest
            .nodes
            .iter()
            .map(|n| n.name.clone())
            .collect();
        let mut recorder = ClusterRecorder::create(&dir, node_names.clone(), echo)?;

        let mut store = if keyframes == Keyframes::Take {
            Some(Store::open(&home.store())?)
        } else {
            None
        };
        let mut last_ckf_step: Option<u64> = None;
        let mut node_kf_parents: Vec<Option<u64>> = vec![None; node_names.len()];
        let mut node_kf_boots: Vec<u32> = vec![1; node_names.len()];
        let mut next_kf_ns = CLUSTER_KEYFRAME_INTERVAL_NS;

        let outcome = loop {
            let slice_target = if keyframes == Keyframes::Take {
                Some(next_kf_ns)
            } else {
                None
            };
            let out = cluster.run(&mut recorder, slice_target, deadline)?;
            if out.stop != ClusterStop::Paused {
                // Capture a final keyframe when keyframes are enabled and the
                // cluster advanced past the previous keyframe's step.
                if let Some(st) = store.as_mut()
                    && last_ckf_step != Some(cluster.cluster_step())
                {
                    let mut pages = StorePages(st);
                    let parents = compute_node_parents(&cluster, &node_kf_parents, &node_kf_boots);
                    let ckf = cluster.keyframe(&mut pages, last_ckf_step, &parents)?;
                    save_cluster_keyframe(&dir, &ckf)?;
                }
                break out;
            }
            if let Some(st) = store.as_mut() {
                if last_ckf_step != Some(cluster.cluster_step()) {
                    let mut pages = StorePages(st);
                    let parents = compute_node_parents(&cluster, &node_kf_parents, &node_kf_boots);
                    let ckf = cluster.keyframe(&mut pages, last_ckf_step, &parents)?;
                    save_cluster_keyframe(&dir, &ckf)?;
                    last_ckf_step = Some(ckf.cluster_step);
                    for (i, nk) in ckf.nodes.iter().enumerate() {
                        if let Some(kf) = &nk.keyframe {
                            node_kf_parents[i] = Some(kf.step);
                            node_kf_boots[i] = nk.boot_count;
                        } else {
                            node_kf_parents[i] = None;
                        }
                    }
                }
                next_kf_ns = cluster.cluster_ns().saturating_add(CLUSTER_KEYFRAME_INTERVAL_NS);
            }
        };
        if let Some(st) = store {
            st.sync()?;
        }

        let statuses = recorder.flush()?;
        let wall_ms = started.elapsed().as_millis() as u64;

        // Write standard per-node manifests and compute verdicts + combined trace hash.
        let mut hasher = blake3::Hasher::new();
        hasher.update(&fs::read(dir.join(CLUSTER_NETWORK_LOG))?);

        let mut node_results = Vec::with_capacity(node_names.len());
        let mut failure_reasons = Vec::new();
        let stop_when = parse_stop_when(Some(&prepared.manifest.stop_when), false)?;

        for (idx, nm) in prepared.manifest.nodes.iter().enumerate() {
            let ndir = dir.join(CLUSTER_NODES_DIR).join(&nm.name);
            let trace_bytes = fs::read(ndir.join(rewind_trace::manifest::TRACE))?;
            hasher.update(&trace_bytes);
            let node_trace_hash = blake3::hash(&trace_bytes).to_hex().to_string();
            let records = rewind_trace::Records::new(std::io::Cursor::new(&trace_bytes))?
                .collect::<std::io::Result<Vec<_>>>()?;
            let trace = Trace::decode(&records)?;

            let no = &outcome.nodes[idx];
            let status = statuses[idx];
            let role = parse_role(Some(&nm.role))?;

            // A service node still running when the driver finished cleanly is not a failure;
            // only check assertions and fatal signals on it.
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

            let node_manifest = Manifest {
                version: MANIFEST_VERSION,
                id: nm.spec.id(),
                name: format!("{}/{}", prepared.manifest.name, nm.name),
                created: prepared.manifest.created,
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
                    status,
                    wall_ms,
                }),
                verdict: node_verdict.clone(),
                trace_hash: Some(node_trace_hash),
                first_difference: None,
                recorded_by: crate::VERSION.to_string(),
            };
            crate::image::write_atomic(
                &ndir.join(MANIFEST),
                &serde_json::to_vec_pretty(&node_manifest)?,
            )?;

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

        append_cluster_stop_failure(outcome.stop, stop_when, &mut failure_reasons);

        let verdict = if failure_reasons.is_empty() {
            ClusterVerdict::Passed
        } else {
            ClusterVerdict::Failed {
                reasons: failure_reasons,
            }
        };

        let mut manifest = prepared.manifest.clone();
        manifest.outcome = Some(ClusterRunOutcome {
            stop: format!("{:?}", outcome.stop),
            cluster_ns: outcome.cluster_ns,
            cluster_step: outcome.cluster_step,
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
        manifest.trace_hash = Some(hasher.finalize().to_hex().to_string());
        manifest.probes = cluster.probes()?;
        manifest.buggify_sites = cluster.buggify_sites()?;

        crate::image::write_atomic(
            &dir.join(CLUSTER_MANIFEST),
            &serde_json::to_vec_pretty(&manifest)?,
        )?;

        Ok(ClusterRun { dir, manifest })
    }

    /// Replays this cluster run from boot and verifies every node's trace
    /// records and every network/fault event match byte-for-byte.
    pub fn replay(&self, home: &Home, compare: CompareMachine) -> Result<ClusterReplayed> {
        let _read_lease = crate::cluster_session::lock_cluster_read(home, self.manifest.id.as_str())?;
        let cfg = config_from_manifest(home, &self.manifest)?;
        let node_count = self.manifest.nodes.len();

        let mut expected_traces: Vec<Vec<(u64, Vec<u8>)>> = Vec::with_capacity(node_count);
        for n in &self.manifest.nodes {
            let trace_path = self
                .dir
                .join(CLUSTER_NODES_DIR)
                .join(&n.name)
                .join(rewind_trace::manifest::TRACE);
            let records = rewind_trace::Records::new(BufReader::new(File::open(&trace_path)?))?
                .collect::<std::io::Result<Vec<_>>>()?;
            expected_traces.push(records);
        }
        let expected_net = self.net_events()?;

        let recorded_keyframes = if compare == CompareMachine::Never {
            Vec::new()
        } else {
            load_cluster_keyframes(home, &self.dir, &self.manifest)?
        };
        let dirty_log = if compare == CompareMachine::Never || recorded_keyframes.is_empty() {
            DirtyLog::Off
        } else {
            DirtyLog::On
        };
        let mut cluster = Cluster::boot(cfg, dirty_log)?;

        let mut observer = ReplayObserver {
            actual_nodes: vec![Vec::new(); node_count],
            actual_net: Vec::new(),
            cluster_step_limit: None,
        };

        let mut keyframes_compared = 0usize;
        let mut machine_diff: Option<String> = None;

        if !recorded_keyframes.is_empty() {
            let node_names: Vec<String> = self
                .manifest
                .nodes
                .iter()
                .map(|n| n.name.clone())
                .collect();
            let ram_pages = manifest_node_ram_pages(&self.manifest)?;
            let mut recorded_mem: Vec<crate::keyframes::Memory> = ram_pages
                .iter()
                .map(|&p| crate::keyframes::Memory::new(p))
                .collect();
            let mut replayed_mem: Vec<crate::keyframes::Memory> = ram_pages
                .iter()
                .map(|&p| crate::keyframes::Memory::new(p))
                .collect();
            let mut recorded_boots: Vec<u32> = vec![0; node_count];
            let mut replayed_boots: Vec<u32> = vec![0; node_count];
            let mut last_ckf_step: Option<u64> = None;
            let mut node_kf_parents: Vec<Option<u64>> = vec![None; node_count];
            let mut node_kf_boots: Vec<u32> = vec![1; node_count];

            let last_idx = recorded_keyframes.len() - 1;
            let mut cluster_ended = false;

            for (kf_idx, ckf) in recorded_keyframes.iter().enumerate() {
                // Always advance recorded RAM hashes through the keyframe chain
                // so `CompareMachine::Last` compares full reconstructed memory.
                apply_cluster_keyframe_memory(
                    &mut recorded_mem,
                    &mut recorded_boots,
                    &ram_pages,
                    ckf,
                )?;
                let should_compare = match compare {
                    CompareMachine::Every => true,
                    CompareMachine::Last => kf_idx == last_idx,
                    CompareMachine::Never => false,
                };
                if !should_compare || machine_diff.is_some() {
                    continue;
                }

                let stop = advance_cluster_to(
                    &mut cluster,
                    &mut observer,
                    ckf.cluster_ns,
                    ckf.cluster_step,
                )?;
                if stop != ClusterStop::Paused {
                    cluster_ended = true;
                }

                if cluster.cluster_step() != ckf.cluster_step
                    || cluster.cluster_ns() != ckf.cluster_ns
                {
                    machine_diff = Some(format!(
                        "keyframe {} at (step={}, ns={}): replay reached (step={}, ns={}, stop={:?})",
                        kf_idx,
                        ckf.cluster_step,
                        ckf.cluster_ns,
                        cluster.cluster_step(),
                        cluster.cluster_ns(),
                        stop,
                    ));
                    continue;
                }

                let (parent_step, parents) = match compare {
                    CompareMachine::Every => (
                        last_ckf_step,
                        compute_node_parents(&cluster, &node_kf_parents, &node_kf_boots),
                    ),
                    CompareMachine::Last => (None, vec![None; node_count]),
                    CompareMachine::Never => unreachable!(),
                };
                let mut hash_pages = crate::state::HashPages;
                let actual = cluster.keyframe(&mut hash_pages, parent_step, &parents)?;
                apply_cluster_keyframe_memory(
                    &mut replayed_mem,
                    &mut replayed_boots,
                    &ram_pages,
                    &actual,
                )?;
                if compare == CompareMachine::Every {
                    last_ckf_step = Some(actual.cluster_step);
                    for (i, nk) in actual.nodes.iter().enumerate() {
                        if let Some(kf) = &nk.keyframe {
                            node_kf_parents[i] = Some(kf.step);
                            node_kf_boots[i] = nk.boot_count;
                        } else {
                            node_kf_parents[i] = None;
                        }
                    }
                }
                keyframes_compared += 1;
                if let Some(diff) = compare_cluster_keyframe(
                    &node_names,
                    ckf,
                    &actual,
                    &recorded_mem,
                    &replayed_mem,
                )? {
                    machine_diff = Some(diff);
                }
            }
            if !cluster_ended {
                let _outcome = cluster.run(&mut observer, None, None)?;
            }
        } else {
            let _outcome = cluster.run(&mut observer, None, None)?;
        }

        let mut node_diffs = Vec::new();
        for (idx, n) in self.manifest.nodes.iter().enumerate() {
            let exp = &expected_traces[idx];
            let act = &observer.actual_nodes[idx];
            if exp != act {
                let first = exp
                    .iter()
                    .zip(act.iter())
                    .position(|(a, b)| a != b)
                    .unwrap_or_else(|| exp.len().min(act.len()));
                let exp_rec = exp.get(first).map(|(s, r)| (*s, r.len(), String::from_utf8_lossy(&r[20.min(r.len())..]).into_owned()));
                let act_rec = act.get(first).map(|(s, r)| (*s, r.len(), String::from_utf8_lossy(&r[20.min(r.len())..]).into_owned()));
                node_diffs.push(format!(
                    "node {} diverged at record {} (expected {} records, got {}): expected {:?}, got {:?}",
                    n.name,
                    first,
                    exp.len(),
                    act.len(),
                    exp_rec,
                    act_rec,
                ));
            }
        }
        let net_diff = if expected_net != observer.actual_net {
            let first = expected_net
                .iter()
                .zip(observer.actual_net.iter())
                .position(|(a, b)| a != b)
                .unwrap_or_else(|| expected_net.len().min(observer.actual_net.len()));
            let exp_ev = expected_net.get(first);
            let act_ev = observer.actual_net.get(first);
            Some(format!(
                "network timeline diverged at event {} (expected {}, got {}): expected {:?}, got {:?}",
                first,
                expected_net.len(),
                observer.actual_net.len(),
                exp_ev,
                act_ev,
            ))
        } else {
            None
        };

        let identical = node_diffs.is_empty() && net_diff.is_none() && machine_diff.is_none();
        Ok(ClusterReplayed {
            identical,
            node_diffs,
            net_diff,
            machine_diff,
            keyframes_compared,
            total_events: observer.actual_nodes.iter().map(Vec::len).sum(),
            net_events: observer.actual_net.len(),
        })
    }

    /// Restores the cluster to the exact causal point where `node_name` reaches
    /// `target_step`, returning that node's live [`Machine`] ready for
    /// inspection (`cat`, `files`, `shell`, `gdb`).
    pub fn seek_node(&self, home: &Home, node_name: &str, target_step: u64) -> Result<(Machine, u64)> {
        let _read_lease = crate::cluster_session::lock_cluster_read(home, self.manifest.id.as_str())?;
        let node_idx = self
            .manifest
            .nodes
            .iter()
            .position(|n| n.name == node_name)
            .with_context(|| format!("cluster {} has no node {node_name:?}", self.manifest.id))?;
        let cfg = config_from_manifest(home, &self.manifest)?;

        // Try restoring from the latest cluster keyframe where node_idx <= target_step.
        let keyframes = load_cluster_keyframes(home, &self.dir, &self.manifest)?;
        let best_idx = keyframes.iter().rposition(|ckf| {
            let nk = &ckf.nodes[node_idx];
            let steps = nk.step_base + nk.keyframe.as_ref().map_or(0, |k| k.step);
            nk.keyframe.is_some() && steps <= target_step
        });

        let mut cluster = if let Some(idx) = best_idx {
            let store = Store::open(&home.store())?;
            let pages = ReadPages(&store);
            let mut node_traces = Vec::with_capacity(self.manifest.nodes.len());
            for n in &self.manifest.nodes {
                let tp = self
                    .dir
                    .join(CLUSTER_NODES_DIR)
                    .join(&n.name)
                    .join(rewind_trace::manifest::TRACE);
                node_traces.push(
                    rewind_trace::Records::new(BufReader::new(File::open(&tp)?))?
                        .collect::<std::io::Result<Vec<_>>>()?,
                );
            }
            Cluster::restore(cfg, &keyframes[..=idx], &pages, &node_traces, DirtyLog::On)?
        } else {
            Cluster::boot(cfg, DirtyLog::On)?
        };

        let mut seeker = SeekNodeObserver {
            target_node: node_idx,
            target_step,
            reached: cluster.node_steps(node_idx) >= target_step,
        };
        if !seeker.reached {
            let _ = cluster.run(&mut seeker, None, None)?;
        }
        let actual_step = cluster.node_steps(node_idx);
        let machine = cluster.take_node_machine(node_idx)?;
        Ok((machine, actual_step))
    }

    /// Forks this cluster run at virtual time `at_ms` under a new `schedule`
    /// (and optional `seed`), returning the recorded fork.
    pub fn fork(
        &self,
        home: &Home,
        at_ms: u64,
        schedule: u64,
        seed: Option<u64>,
        keyframes: Keyframes,
        echo: bool,
    ) -> Result<ClusterRun> {
        let at_ns = at_ms.saturating_mul(1_000_000);
        let mut net_cfg: NetSwitchConfig = serde_json::from_value(self.manifest.network_json.clone())?;
        let new_seed = seed.unwrap_or(self.manifest.seed);
        net_cfg.seed = mix64(new_seed ^ schedule.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        net_cfg.fault_window = at_ns..u64::MAX;
        if schedule != 0 && net_cfg.jitter_ns == 0 {
            net_cfg.jitter_ns = net_cfg.latency_ns / 4;
        }

        let mut nodes_manifest = self.manifest.nodes.clone();
        let mut nodes_cfg = Vec::with_capacity(nodes_manifest.len());
        for (idx, nm) in nodes_manifest.iter_mut().enumerate() {
            if let Some(s) = seed {
                nm.spec.seed = mix64(s ^ (idx as u64).wrapping_add(1));
            }
            nm.spec.schedule = if schedule == 0 {
                0
            } else {
                mix64(schedule ^ ((idx as u64 + 1).wrapping_mul(0x517c_c1b7_2722_0a95))).max(1)
            };
            let cfg = node_machine_config(home, nm, None)?;
            nodes_cfg.push(ClusterNodeConfig {
                name: nm.name.clone(),
                config: cfg,
                role: parse_role(Some(&nm.role))?,
                clock_skew_ns: nm.clock_skew_ns,
                clock_drift_ppm: nm.clock_drift_ppm,
                base_seed: nm.spec.seed,
            });
        }

        let stop_when = parse_stop_when(Some(&self.manifest.stop_when), false)?;
        let network_json = serde_json::to_value(&net_cfg)?;
        let id = compute_cluster_id(
            &nodes_manifest,
            &network_json,
            stop_when,
            self.manifest.max_virtual_ns,
            self.manifest.slice_ns,
        );
        let mut manifest = self.manifest.clone();
        manifest.id = id.clone();
        manifest.seed = new_seed;
        manifest.schedule = schedule;
        manifest.fault_window_from_ns = at_ns;
        manifest.fault_window_until_ns = u64::MAX;
        manifest.network_json = network_json;
        manifest.nodes = nodes_manifest;
        manifest.parent = Some(ClusterParent {
            cluster: self.manifest.id.clone(),
            at_ns,
        });
        manifest.outcome = None;
        manifest.verdict = ClusterVerdict::Unfinished;
        manifest.trace_hash = None;
        manifest.stop_at_step = None;
        manifest.created = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_secs();

        let prepared = PreparedCluster {
            id,
            manifest,
            cluster_config: ClusterConfig {
                nodes: nodes_cfg,
                network: net_cfg,
                stop_when,
                max_virtual_ns: self.manifest.max_virtual_ns,
                stop_at_step: None,
                slice_ns: self.manifest.slice_ns,
                parallel: cluster_parallel_enabled(),
            },
        };
        ClusterRun::record(home, &prepared, keyframes, echo, None)
    }

    /// Finds a cluster directory whose manifest cannot be opened (`cluster.json`
    /// missing, corrupt, or unsupported) by exact directory name or unique prefix.
    pub fn find_unreadable(home: &Home, query: &str) -> Option<String> {
        if query.is_empty()
            || query == ".staging"
            || query.contains('/')
            || query.contains('\\')
            || query == "."
            || query == ".."
        {
            return None;
        }
        let entries = fs::read_dir(home.clusters()).ok()?;
        let mut matches = Vec::new();
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".staging" || !name.starts_with(query) {
                continue;
            }
            if ClusterRun::open(&entry.path()).is_err() {
                matches.push(name);
            }
        }
        if let Some(exact) = matches.iter().position(|n| n == query) {
            return Some(matches.swap_remove(exact));
        }
        match matches.len() {
            1 => matches.pop(),
            _ => None,
        }
    }

    /// Resolves a cluster selector (`id`, prefix, name, `@N`, path, or unreadable
    /// directory id/prefix) to its cluster directory name inside `home.clusters()`.
    pub fn resolve_for_removal(home: &Home, query: &str) -> Result<String> {
        match ClusterRun::find(home, query) {
            Ok(run) => Ok(run.manifest.id.as_str().to_string()),
            Err(err) => ClusterRun::find_unreadable(home, query).ok_or(err),
        }
    }

    /// Removes a cluster run directory from `home`.
    pub fn remove(home: &Home, id: &RunId) -> Result<()> {
        ClusterRun::remove_by_name(home, id.as_str())
    }

    fn validate_dir_name(dir_name: &str) -> Result<()> {
        let mut comps = Path::new(dir_name).components();
        let valid_single = matches!(comps.next(), Some(std::path::Component::Normal(_)))
            && comps.next().is_none()
            && dir_name != ".staging";
        if !valid_single {
            bail!("invalid cluster directory name {dir_name:?}");
        }
        Ok(())
    }

    /// Removes a cluster directory named `dir_name` under `home.clusters()`.
    /// Rejects `.staging`, path-traversal components, and clusters currently
    /// locked by an active recorder, publisher, or reader (`lock_cluster_read`).
    pub fn remove_by_name(home: &Home, dir_name: &str) -> Result<()> {
        ClusterRun::validate_dir_name(dir_name)?;
        let dir = home.clusters().join(dir_name);
        if !dir.is_dir() {
            bail!("cluster run {dir_name} does not exist");
        }
        let Some(_lock) = crate::cluster_session::try_lock_cluster_exclusive(home, dir_name)?
        else {
            bail!(
                "cluster {dir_name} is currently in use (recording or being read); try again once it finishes"
            );
        };
        if !dir.is_dir() {
            bail!("cluster run {dir_name} does not exist");
        }
        fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))
    }

    /// Transactionally resolves and locks every cluster selector in `queries`
    /// before removing any directory. Refuses if any selector cannot be
    /// resolved or is currently in use (recording, publishing, or being read).
    pub fn remove_many(home: &Home, queries: &[String]) -> Result<Vec<String>> {
        let _in_use = home.in_use()?;
        let mut ids = Vec::with_capacity(queries.len());
        for q in queries {
            let id = ClusterRun::resolve_for_removal(home, q)?;
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        let mut locked = Vec::with_capacity(ids.len());
        for id in &ids {
            ClusterRun::validate_dir_name(id)?;
            let dir = home.clusters().join(id);
            if !dir.is_dir() {
                bail!("cluster run {id} does not exist");
            }
            let Some(lock) = crate::cluster_session::try_lock_cluster_exclusive(home, id)? else {
                bail!(
                    "cluster {id} is currently in use (recording or being read); try again once it finishes"
                );
            };
            if !dir.is_dir() {
                bail!("cluster run {id} does not exist");
            }
            locked.push((id.clone(), dir, lock));
        }
        let mut removed = Vec::with_capacity(locked.len());
        for (id, dir, _lock) in locked {
            fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
            removed.push(id);
        }
        Ok(removed)
    }
}

/// Verdict selector for [`ClusterPruneFilter`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClusterVerdictFilter {
    Passed,
    Failed,
    Unfinished,
}

impl ClusterVerdictFilter {
    fn matches(self, verdict: &ClusterVerdict) -> bool {
        matches!(
            (self, verdict),
            (Self::Passed, ClusterVerdict::Passed)
                | (Self::Failed, ClusterVerdict::Failed { .. })
                | (Self::Unfinished, ClusterVerdict::Unfinished)
        )
    }
}

/// Filter criteria for [`prune_clusters`].
#[derive(Clone, Debug, Default)]
pub struct ClusterPruneFilter {
    /// Remove clusters older than this duration.
    pub older_than: Option<Duration>,
    /// Keep the `keep` newest matching valid clusters and remove older ones.
    pub keep: Option<usize>,
    /// Match only clusters with this exact name.
    pub name: Option<String>,
    /// Match only clusters with this verdict.
    pub verdict: Option<ClusterVerdictFilter>,
    /// Match clusters that fail authoritative manifest/keyframe validation
    /// (excluding clusters written by a newer build of `rewind`).
    pub invalid: bool,
}

/// One cluster removed (or planned for removal) by [`prune_clusters`].
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PrunedCluster {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub bytes: u64,
    pub reason: String,
}

/// A cluster skipped by [`prune_clusters`] because it uses a newer format
/// version than this build supports.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SkippedNewerCluster {
    pub id: String,
    pub reason: String,
}

/// Result of [`prune_clusters`].
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct ClusterPruneReport {
    pub dry_run: bool,
    pub removed: Vec<PrunedCluster>,
    pub skipped_newer: Vec<SkippedNewerCluster>,
    pub bytes: u64,
}

/// Parses a human-friendly positive duration such as `30s`, `15m`, `24h`,
/// `7d`, `2w`, or composite `1d12h`.
pub fn parse_prune_duration(input: &str) -> Result<Duration> {
    let s = input.trim();
    if s.is_empty() {
        bail!("duration cannot be empty (examples: 30m, 24h, 7d, 2w)");
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut total_secs: u64 = 0;
    while i < bytes.len() {
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == num_start {
            bail!("invalid duration {input:?}: expected a number followed by s, m, h, d, or w");
        }
        let value: u64 = s[num_start..i]
            .parse()
            .with_context(|| format!("invalid number in duration {input:?}"))?;
        if i >= bytes.len() {
            bail!("invalid duration {input:?}: missing unit suffix (use s, m, h, d, or w)");
        }
        let unit = bytes[i] as char;
        i += 1;
        let mult: u64 = match unit {
            's' | 'S' => 1,
            'm' | 'M' => 60,
            'h' | 'H' => 3600,
            'd' | 'D' => 86_400,
            'w' | 'W' => 7 * 86_400,
            _ => bail!(
                "invalid duration unit {unit:?} in {input:?} (use s, m, h, d, or w)"
            ),
        };
        let add = value
            .checked_mul(mult)
            .with_context(|| format!("duration {input:?} overflows"))?;
        total_secs = total_secs
            .checked_add(add)
            .with_context(|| format!("duration {input:?} overflows"))?;
    }
    if total_secs == 0 {
        bail!("duration {input:?} must be greater than zero");
    }
    Ok(Duration::from_secs(total_secs))
}

fn format_prune_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs.is_multiple_of(7 * 86_400) && secs >= 7 * 86_400 {
        format!("{}w", secs / (7 * 86_400))
    } else if secs.is_multiple_of(86_400) && secs >= 86_400 {
        format!("{}d", secs / 86_400)
    } else if secs.is_multiple_of(3600) && secs >= 3600 {
        format!("{}h", secs / 3600)
    } else if secs.is_multiple_of(60) && secs >= 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

fn cluster_dir_created_secs(dir: &Path, manifest: Option<&ClusterManifest>) -> u64 {
    if let Some(m) = manifest {
        return m.created;
    }
    fs::metadata(dir)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

fn validate_cluster_dir(dir: &Path) -> Result<ClusterRun> {
    let run = ClusterRun::open(dir)?;
    let _ = validate_manifest_and_collect_images(&run.manifest)?;
    let _ = crate::gc::scan_cluster_dir_assets(dir)?;
    Ok(run)
}

/// Plans and optionally removes recorded cluster runs matching `filter`.
///
/// Holds `home.in_use()` for the duration so `rewind gc` cannot race with
/// cluster deletion. Clusters written by a newer build of `rewind` are never
/// deleted by `filter.invalid`; they are reported in `skipped_newer`.
pub fn prune_clusters(
    home: &Home,
    filter: &ClusterPruneFilter,
    dry_run: bool,
) -> Result<ClusterPruneReport> {
    if filter.older_than.is_none()
        && filter.keep.is_none()
        && filter.name.is_none()
        && filter.verdict.is_none()
        && !filter.invalid
    {
        bail!(
            "specify at least one prune filter (--older-than, --keep, --name, --verdict, or --invalid)"
        );
    }
    if filter.invalid && filter.keep.is_some() {
        bail!("--invalid cannot be combined with --keep");
    }

    let _in_use = home.in_use()?;
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs();
    let cutoff_secs = filter
        .older_than
        .map(|d| now_secs.saturating_sub(d.as_secs()));

    let mut dirs = Vec::new();
    match fs::read_dir(home.clusters()) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                if entry.file_name() == ".staging" {
                    continue;
                }
                if entry.file_type()?.is_dir() {
                    dirs.push(entry.path());
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    dirs.sort();

    let mut planned = Vec::new();
    let mut skipped_newer = Vec::new();

    if filter.invalid {
        for dir in dirs {
            let id = dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            // Skip clusters actively held by a recorder, publisher, or reader
            // so in-progress recordings (which write cluster.json at the end)
            // are never mistaken for invalid directories.
            let Some(_lock) = crate::cluster_session::try_lock_cluster_exclusive(home, &id)? else {
                continue;
            };
            match validate_cluster_dir(&dir) {
                Ok(_) => {}
                Err(err) if is_newer_format_error(&err) => {
                    skipped_newer.push(SkippedNewerCluster {
                        id,
                        reason: format!("{err:#}"),
                    });
                }
                Err(err) => {
                    let manifest = ClusterRun::open(&dir).ok().map(|r| r.manifest);
                    if let Some(ref want_name) = filter.name
                        && manifest.as_ref().map(|m| m.name.as_str()) != Some(want_name.as_str())
                    {
                        continue;
                    }
                    if let Some(want_verdict) = filter.verdict
                        && !manifest
                            .as_ref()
                            .is_some_and(|m| want_verdict.matches(&m.verdict))
                    {
                        continue;
                    }
                    if let Some(cutoff) = cutoff_secs {
                        let created = cluster_dir_created_secs(&dir, manifest.as_ref());
                        if created > cutoff {
                            continue;
                        }
                    }
                    let bytes = crate::home::bytes_under(&dir);
                    planned.push(PrunedCluster {
                        id,
                        name: manifest.map(|m| m.name),
                        bytes,
                        reason: format!("invalid: {err:#}"),
                    });
                }
            }
        }
    } else {
        let mut valid_runs = Vec::new();
        for dir in dirs {
            let id = dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            // Skip clusters currently locked by an active recorder, publisher,
            // or reader (`lock_cluster_read`).
            let Some(_lock) = crate::cluster_session::try_lock_cluster_exclusive(home, &id)? else {
                continue;
            };
            match ClusterRun::open(&dir) {
                Ok(run) => {
                    if let Some(ref want_name) = filter.name
                        && run.manifest.name != *want_name
                    {
                        continue;
                    }
                    if let Some(want_verdict) = filter.verdict
                        && !want_verdict.matches(&run.manifest.verdict)
                    {
                        continue;
                    }
                    valid_runs.push(run);
                }
                Err(err) if is_newer_format_error(&err) => {
                    skipped_newer.push(SkippedNewerCluster {
                        id,
                        reason: format!("{err:#}"),
                    });
                }
                Err(_) => {}
            }
        }
        // Newest first, with deterministic tie-breaking by id descending.
        valid_runs.sort_by(|a, b| {
            b.manifest
                .created
                .cmp(&a.manifest.created)
                .then_with(|| b.manifest.id.as_str().cmp(a.manifest.id.as_str()))
        });
        let keep_n = filter.keep.unwrap_or(0);
        for (idx, run) in valid_runs.into_iter().enumerate() {
            if idx < keep_n {
                continue;
            }
            if let Some(cutoff) = cutoff_secs
                && run.manifest.created > cutoff
            {
                continue;
            }
            let reason = match (filter.older_than, filter.keep) {
                (Some(d), Some(k)) => {
                    format!("older than {} and outside newest {k}", format_prune_duration(d))
                }
                (Some(d), None) => format!("older than {}", format_prune_duration(d)),
                (None, Some(k)) => format!("outside newest {k}"),
                (None, None) => "matched filter".to_string(),
            };
            let bytes = crate::home::bytes_under(&run.dir);
            planned.push(PrunedCluster {
                id: run.manifest.id.as_str().to_string(),
                name: Some(run.manifest.name),
                bytes,
                reason,
            });
        }
    }

    let removed = if dry_run {
        planned
    } else {
        let mut actually_removed = Vec::with_capacity(planned.len());
        for item in planned {
            ClusterRun::validate_dir_name(&item.id)?;
            let dir = home.clusters().join(&item.id);
            let Some(_lock) = crate::cluster_session::try_lock_cluster_exclusive(home, &item.id)?
            else {
                // Another process started recording or reading this cluster
                // since planning; leave it untouched.
                continue;
            };
            if !dir.is_dir() {
                continue;
            }
            if filter.invalid {
                // Re-verify invalid status under the exclusive lock so a
                // concurrently published recording is never deleted.
                match validate_cluster_dir(&dir) {
                    Ok(_) => continue,
                    Err(err) if is_newer_format_error(&err) => {
                        skipped_newer.push(SkippedNewerCluster {
                            id: item.id,
                            reason: format!("{err:#}"),
                        });
                        continue;
                    }
                    Err(_) => {}
                }
            }
            fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
            actually_removed.push(item);
        }
        actually_removed
    };
    let bytes: u64 = removed.iter().map(|r| r.bytes).sum();
    Ok(ClusterPruneReport {
        dry_run,
        removed,
        skipped_newer,
        bytes,
    })
}

/// Result of replaying a cluster run.
#[derive(Clone, Debug)]
pub struct ClusterReplayed {
    pub identical: bool,
    pub node_diffs: Vec<String>,
    pub net_diff: Option<String>,
    pub machine_diff: Option<String>,
    pub keyframes_compared: usize,
    pub total_events: usize,
    pub net_events: usize,
}

struct ReplayObserver {
    actual_nodes: Vec<Vec<(u64, Vec<u8>)>>,
    actual_net: Vec<NetEvent>,
    cluster_step_limit: Option<u64>,
}

impl ClusterObserver for ReplayObserver {
    fn node_record(&mut self, node: usize, step: u64, record: &[u8]) {
        self.actual_nodes[node].push((step, record.to_vec()));
    }

    fn net_event(&mut self, event: &NetEvent) {
        self.actual_net.push(event.clone());
    }

    fn cluster_step_limit(&self) -> Option<u64> {
        self.cluster_step_limit
    }
}

/// Advances `cluster` deterministically to `(target_ns, target_step)` without
/// altering slice boundaries, stopping as soon as both coordinates are reached
/// or the cluster finishes.
fn advance_cluster_to(
    cluster: &mut Cluster,
    observer: &mut ReplayObserver,
    target_ns: u64,
    target_step: u64,
) -> Result<ClusterStop> {
    loop {
        if cluster.cluster_ns() >= target_ns && cluster.cluster_step() >= target_step {
            return Ok(ClusterStop::Paused);
        }
        let prev = (cluster.cluster_ns(), cluster.cluster_step());
        let until = if cluster.cluster_ns() < target_ns {
            observer.cluster_step_limit = None;
            Some(target_ns)
        } else {
            observer.cluster_step_limit = Some(target_step);
            None
        };
        let out = cluster.run(observer, until, None)?;
        observer.cluster_step_limit = None;
        if out.stop != ClusterStop::Paused {
            return Ok(out.stop);
        }
        if (cluster.cluster_ns(), cluster.cluster_step()) == prev {
            return Ok(ClusterStop::Paused);
        }
    }
}

/// Updates per-node reconstructed RAM page hash maps from `ckf`, resetting a
/// node's memory map whenever its `boot_count` changes, it is crashed, or its
/// VM keyframe is a full snapshot (`parent.is_none()`).
fn apply_cluster_keyframe_memory(
    memories: &mut [crate::keyframes::Memory],
    boots: &mut [u32],
    ram_pages: &[usize],
    ckf: &ClusterKeyframe,
) -> Result<()> {
    for (i, nk) in ckf.nodes.iter().enumerate() {
        if i >= memories.len() {
            break;
        }
        match &nk.keyframe {
            Some(kf) => {
                if boots[i] != nk.boot_count || kf.parent.is_none() {
                    memories[i] = crate::keyframes::Memory::new(ram_pages[i]);
                    boots[i] = nk.boot_count;
                }
                memories[i].apply(kf.parent, &kf.pages)?;
            }
            None => {
                memories[i] = crate::keyframes::Memory::new(ram_pages[i]);
                boots[i] = nk.boot_count;
            }
        }
    }
    Ok(())
}

/// Compares a recorded [`ClusterKeyframe`] against a replayed one: virtual
/// switch state, per-node metadata, virtual disk snapshots, CPU/device state,
/// and full reconstructed guest RAM page hashes.
fn compare_cluster_keyframe(
    node_names: &[String],
    recorded: &ClusterKeyframe,
    actual: &ClusterKeyframe,
    recorded_mem: &[crate::keyframes::Memory],
    actual_mem: &[crate::keyframes::Memory],
) -> Result<Option<String>> {
    let at = format!("step={} ns={}", recorded.cluster_step, recorded.cluster_ns);
    if recorded.cluster_step != actual.cluster_step || recorded.cluster_ns != actual.cluster_ns {
        return Ok(Some(format!(
            "cluster keyframe coordinate mismatch at {at}: replayed step={} ns={}",
            actual.cluster_step, actual.cluster_ns
        )));
    }
    if recorded.switch != actual.switch {
        return Ok(Some(format!(
            "virtual switch state differs at keyframe ({at})"
        )));
    }
    if recorded.switch_config.is_some() && recorded.switch_config != actual.switch_config {
        return Ok(Some(format!(
            "virtual switch config differs at keyframe ({at})"
        )));
    }
    if !recorded.node_schedules.is_empty() && recorded.node_schedules != actual.node_schedules {
        return Ok(Some(format!(
            "cluster node schedules differ at keyframe ({at})"
        )));
    }
    if !recorded.node_base_seeds.is_empty() && recorded.node_base_seeds != actual.node_base_seeds {
        return Ok(Some(format!(
            "cluster node base seeds differ at keyframe ({at})"
        )));
    }
    if !recorded.dynamic_faults.is_empty() && recorded.dynamic_faults != actual.dynamic_faults {
        return Ok(Some(format!(
            "cluster dynamic faults differ at keyframe ({at})"
        )));
    }
    if recorded.nodes.len() != actual.nodes.len() {
        return Ok(Some(format!(
            "cluster node count differs at keyframe ({at}): recorded {}, replayed {}",
            recorded.nodes.len(),
            actual.nodes.len()
        )));
    }
    for (idx, (rec, act)) in recorded.nodes.iter().zip(actual.nodes.iter()).enumerate() {
        let name = node_names
            .get(idx)
            .map_or("<unknown>", String::as_str);
        if rec.boot_count != act.boot_count
            || rec.step_base != act.step_base
            || rec.idle != act.idle
            || rec.net_rx_pending != act.net_rx_pending
            || rec.cluster_ns != act.cluster_ns
            || rec.boot_cluster_ns != act.boot_cluster_ns
            || rec.local_base_ns != act.local_base_ns
            || rec.exited != act.exited
            || rec.paused != act.paused
            || rec.clock_drift_ppm != act.clock_drift_ppm
            || rec.pending_rx != act.pending_rx
            || rec.pending_vsock_responses != act.pending_vsock_responses
            || rec.coverage_carry != act.coverage_carry
        {
            return Ok(Some(format!(
                "node {name} metadata differs at keyframe ({at}): \
                 recorded (boot={} step_base={} ns={} idle={} exited={} paused={}), \
                 replayed (boot={} step_base={} ns={} idle={} exited={} paused={})",
                rec.boot_count,
                rec.step_base,
                rec.cluster_ns,
                rec.idle,
                rec.exited,
                rec.paused,
                act.boot_count,
                act.step_base,
                act.cluster_ns,
                act.idle,
                act.exited,
                act.paused,
            )));
        }
        if rec.disk != act.disk {
            return Ok(Some(format!(
                "node {name} virtual disk snapshot differs at keyframe ({at})"
            )));
        }
        match (&rec.keyframe, &act.keyframe) {
            (None, None) => {}
            (Some(_), None) => {
                return Ok(Some(format!(
                    "node {name} was live in recorded keyframe ({at}) but crashed in replay"
                )));
            }
            (None, Some(_)) => {
                return Ok(Some(format!(
                    "node {name} was crashed in recorded keyframe ({at}) but live in replay"
                )));
            }
            (Some(rk), Some(ak)) => {
                if rk.step != ak.step {
                    return Ok(Some(format!(
                        "node {name} VM step differs at keyframe ({at}): recorded {}, replayed {}",
                        rk.step, ak.step
                    )));
                }
                let state_diffs = rk.state_differences(ak)?;
                if !state_diffs.is_empty() {
                    let summary: Vec<String> = state_diffs
                        .iter()
                        .take(4)
                        .map(|d| format!("{} (recorded {}, replayed {})", d.name, d.left, d.right))
                        .collect();
                    return Ok(Some(format!(
                        "node {name} machine state differs at keyframe ({at}): {}{}",
                        summary.join(", "),
                        if state_diffs.len() > 4 {
                            format!(" (+{} more)", state_diffs.len() - 4)
                        } else {
                            String::new()
                        }
                    )));
                }
                let page_diffs = recorded_mem[idx].differing(&actual_mem[idx]);
                if !page_diffs.is_empty() {
                    let sample: Vec<String> = page_diffs
                        .iter()
                        .take(4)
                        .map(|(page, _, _)| format!("{page:#x}"))
                        .collect();
                    return Ok(Some(format!(
                        "node {name} guest RAM differs at keyframe ({at}): {} page(s) (first: {})",
                        page_diffs.len(),
                        sample.join(", ")
                    )));
                }
            }
        }
    }
    Ok(None)
}

struct SeekNodeObserver {
    target_node: usize,
    target_step: u64,
    reached: bool,
}

impl ClusterObserver for SeekNodeObserver {
    fn node_record(&mut self, node: usize, step: u64, _record: &[u8]) {
        if node == self.target_node && step >= self.target_step {
            self.reached = true;
        }
    }

    fn stop(&self) -> bool {
        self.reached
    }

    fn stop_mid_slice(&self) -> bool {
        self.reached
    }

    fn node_step_limit(&self, node: usize) -> Option<u64> {
        (node == self.target_node).then_some(self.target_step)
    }
}

pub(crate) fn compute_node_parents(
    cluster: &Cluster,
    prev_parents: &[Option<u64>],
    prev_boots: &[u32],
) -> Vec<Option<u64>> {
    (0..prev_parents.len())
        .map(|i| {
            if cluster.node_boot_count(i) == prev_boots[i] {
                prev_parents[i]
            } else {
                // Node rebooted since last keyframe: capture a full keyframe for it.
                None
            }
        })
        .collect()
}

pub(crate) fn save_cluster_keyframe(dir: &Path, ckf: &ClusterKeyframe) -> Result<()> {
    let kf_dir = dir.join(CLUSTER_KEYFRAMES_DIR);
    fs::create_dir_all(&kf_dir)?;
    let path = kf_dir.join(format!(
        "{:016}.{CLUSTER_KEYFRAME_EXT}",
        ckf.cluster_step
    ));
    crate::image::write_atomic(&path, &encode_keyframe(ckf)?)
}

fn load_cluster_keyframes(
    home: &Home,
    dir: &Path,
    manifest: &ClusterManifest,
) -> Result<Vec<ClusterKeyframe>> {
    let kf_dir = dir.join(CLUSTER_KEYFRAMES_DIR);
    let entries = match fs::read_dir(&kf_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == CLUSTER_KEYFRAME_EXT))
        .collect();
    files.sort();
    let mut out = Vec::with_capacity(files.len());
    let mut lazy_store: Option<Store> = None;
    for path in files {
        let raw = fs::read(&path)?;
        match decode_keyframe(&raw) {
            Ok(ckf) => out.push(ckf),
            Err(_) => {
                // Retry with an open Store in case this is a legacy v3 keyframe
                // carrying inline disk blocks that need content-addressed migration.
                let store = match &mut lazy_store {
                    Some(s) => s,
                    None => lazy_store.insert(Store::open(&home.store())?),
                };
                out.push(decode_keyframe_with_store(&raw, store)?);
            }
        }
    }
    validate_cluster_keyframe_ram(&out, manifest)?;
    Ok(out)
}

pub(crate) fn judge_cluster_node(
    role: NodeRole,
    stop_when: StopWhen,
    cluster_stop: ClusterStop,
    status: Option<i32>,
    crashed_by_fault: bool,
    trace: &Trace,
) -> Verdict {
    judge_cluster_node_with_assertions(
        role,
        stop_when,
        cluster_stop,
        status,
        crashed_by_fault,
        trace.failed_assertions(),
    )
}

pub(crate) fn judge_cluster_node_with_assertions(
    role: NodeRole,
    stop_when: StopWhen,
    cluster_stop: ClusterStop,
    status: Option<i32>,
    crashed_by_fault: bool,
    assertions: Vec<FailedAssertion>,
) -> Verdict {
    let mut reasons = Vec::new();
    if !assertions.is_empty() {
        reasons.push(Reason::FailedAssertions { assertions });
    }
    // Check exit status for drivers, or for all nodes when stop_when == All.
    let must_exit_zero = role == NodeRole::Driver || stop_when == StopWhen::All;
    if let Some(raw) = status {
        match ExitStatus::from_wait(raw) {
            ExitStatus::Code(0) => {}
            ExitStatus::Code(code) => reasons.push(Reason::Exited { code }),
            ExitStatus::Signal { signo, core } => reasons.push(Reason::Killed {
                signal: signo,
                core,
            }),
        }
    } else if must_exit_zero && !crashed_by_fault && cluster_stop == ClusterStop::Completed {
        reasons.push(Reason::Crashed);
    }
    if reasons.is_empty() {
        Verdict::Passed
    } else {
        Verdict::Failed { reasons }
    }
}

pub(crate) const CLUSTER_WALL_TIMEOUT_REASON: &str = "cluster timed out on host wall clock";

pub(crate) fn append_cluster_stop_failure(
    stop: ClusterStop,
    stop_when: StopWhen,
    failure_reasons: &mut Vec<String>,
) {
    if stop == ClusterStop::Stalled {
        failure_reasons.push(
            "cluster stalled (deadlock: all nodes idle with no timers or packets)".into(),
        );
    } else if stop == ClusterStop::TimedOut {
        failure_reasons.push(CLUSTER_WALL_TIMEOUT_REASON.into());
    } else if stop == ClusterStop::MaxVirtualTime && stop_when != StopWhen::All {
        failure_reasons.push("cluster reached max_virtual_ms before driver completed".into());
    }
}

const MAX_TRACED_NET_EVENTS: usize = 2048;
const MAX_TRACED_LOG_LINES: usize = 1024;
const MAX_TRACED_LINE_BYTES: usize = 512;

/// Compact network or fault event captured after a shared fork checkpoint for
/// passing-vs-failing divergence diffing. `fingerprint` hashes the exact
/// structured `NetEvent` fields so lossy display strings never hide a
/// difference (#1567).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TracedNetEvent {
    pub ns: u64,
    pub fingerprint: u64,
    pub summary: String,
    pub frame_hash: Option<u64>,
}

/// One console/serial log line captured after a shared fork checkpoint, stamped
/// with canonical cluster slice time (`at_ns`) and a full-line hash (`line_hash`)
/// so lines truncated past 512 bytes still detect trailing differences (#1555,
/// #1556, #1565).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TracedLogLine {
    pub at_ns: u64,
    pub node: usize,
    pub line_hash: u64,
    pub truncated: bool,
    pub line: String,
}

/// Result drained from [`InMemoryJudgeObserver::take_trace`].
#[derive(Clone, Debug, Default)]
pub(crate) struct CapturedTrace {
    pub(crate) net_events: Vec<TracedNetEvent>,
    pub(crate) console_lines: Vec<TracedLogLine>,
    pub(crate) net_truncated: bool,
    pub(crate) log_truncated: bool,
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

fn fnv_u64(mut h: u64, v: u64) -> u64 {
    for b in v.to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

fn fnv_bytes(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

#[derive(Clone)]
struct PartialLineState {
    buf: Vec<u8>,
    hash: u64,
    total_len: usize,
    truncated: bool,
    /// Virtual cluster timestamp when the most recent byte of this partial
    /// line was emitted, so flushing an unterminated line at end-of-run does
    /// not inherit a later silent slice's timestamp (#1578).
    last_byte_ns: u64,
}

impl Default for PartialLineState {
    fn default() -> Self {
        Self {
            buf: Vec::new(),
            hash: FNV_OFFSET,
            total_len: 0,
            truncated: false,
            last_byte_ns: 0,
        }
    }
}

impl PartialLineState {
    fn push_byte(&mut self, b: u8, at_ns: u64) {
        self.hash ^= u64::from(b);
        self.hash = self.hash.wrapping_mul(FNV_PRIME);
        self.total_len += 1;
        self.last_byte_ns = at_ns;
        if self.buf.len() < MAX_TRACED_LINE_BYTES {
            self.buf.push(b);
        } else {
            self.truncated = true;
        }
    }

    fn finish_line(&mut self, node: usize, at_ns: u64) -> TracedLogLine {
        if self.buf.last() == Some(&b'\r') && !self.truncated {
            self.buf.pop();
        }
        let line = String::from_utf8_lossy(&self.buf).into_owned();
        let line_hash = fnv_u64(self.hash, self.total_len as u64);
        let truncated = self.truncated;
        self.buf.clear();
        self.hash = FNV_OFFSET;
        self.total_len = 0;
        self.truncated = false;
        self.last_byte_ns = 0;
        TracedLogLine {
            at_ns,
            node,
            line_hash,
            truncated,
            line,
        }
    }
}

#[derive(Clone)]
struct DivergenceTraceCapture {
    from_ns: u64,
    net_events: Vec<TracedNetEvent>,
    console_lines: Vec<TracedLogLine>,
    partial_lines: Vec<PartialLineState>,
    net_truncated: bool,
    log_truncated: bool,
}

impl DivergenceTraceCapture {
    fn new(nodes: usize, from_ns: u64) -> Self {
        Self {
            from_ns,
            net_events: Vec::new(),
            console_lines: Vec::new(),
            partial_lines: vec![PartialLineState::default(); nodes],
            net_truncated: false,
            log_truncated: false,
        }
    }

    fn push_bytes(&mut self, node: usize, at_ns: u64, bytes: &[u8]) {
        for &byte in bytes {
            if self.console_lines.len() >= MAX_TRACED_LOG_LINES {
                self.log_truncated = true;
                return;
            }
            let Some(st) = self.partial_lines.get_mut(node) else {
                return;
            };
            if byte == b'\n' {
                let line = st.finish_line(node, at_ns);
                self.console_lines.push(line);
            } else {
                st.push_byte(byte, at_ns);
            }
        }
    }

    fn flush_partial(&mut self) {
        for (node, st) in self.partial_lines.iter_mut().enumerate() {
            if st.total_len == 0 {
                continue;
            }
            if self.console_lines.len() >= MAX_TRACED_LOG_LINES {
                self.log_truncated = true;
                continue;
            }
            let at_ns = st.last_byte_ns;
            let line = st.finish_line(node, at_ns);
            if !line.line.is_empty() || line.truncated {
                self.console_lines.push(line);
            }
        }
    }
}

/// Computes a canonical 64-bit fingerprint over ALL exact fields of `event` so
/// divergence diffing never misses differences hidden by rounded or abbreviated
/// display strings (#1567).
fn fingerprint_net_event(event: &NetEvent) -> u64 {
    let mut h = FNV_OFFSET;
    match event {
        NetEvent::Tx {
            ns,
            src,
            dst_mac,
            len,
            frame_hash,
            summary,
        } => {
            h = fnv_u64(h, 1);
            h = fnv_u64(h, *ns);
            h = fnv_u64(h, *src as u64);
            h = fnv_bytes(h, dst_mac.as_bytes());
            h = fnv_u64(h, *len as u64);
            h = fnv_u64(h, *frame_hash);
            h = fnv_bytes(h, summary.as_bytes());
        }
        NetEvent::Deliver {
            ns,
            src,
            dst,
            len,
            latency_ns,
        } => {
            h = fnv_u64(h, 2);
            h = fnv_u64(h, *ns);
            h = fnv_u64(h, *src as u64);
            h = fnv_u64(h, *dst as u64);
            h = fnv_u64(h, *len as u64);
            h = fnv_u64(h, *latency_ns);
        }
        NetEvent::Drop {
            ns,
            src,
            dst,
            len,
            reason,
        } => {
            h = fnv_u64(h, 3);
            h = fnv_u64(h, *ns);
            h = fnv_u64(h, *src as u64);
            h = fnv_u64(h, *dst as u64);
            h = fnv_u64(h, *len as u64);
            h = fnv_u64(h, *reason as u64);
        }
        NetEvent::Duplicate {
            ns,
            src,
            dst,
            len,
            extra_delay_ns,
        } => {
            h = fnv_u64(h, 4);
            h = fnv_u64(h, *ns);
            h = fnv_u64(h, *src as u64);
            h = fnv_u64(h, *dst as u64);
            h = fnv_u64(h, *len as u64);
            h = fnv_u64(h, *extra_delay_ns);
        }
        NetEvent::Partition {
            ns,
            blocked_pairs,
            asymmetric,
        } => {
            h = fnv_u64(h, 5);
            h = fnv_u64(h, *ns);
            h = fnv_u64(h, *blocked_pairs as u64);
            h = fnv_u64(h, u64::from(*asymmetric));
        }
        NetEvent::Heal { ns } => {
            h = fnv_u64(h, 6);
            h = fnv_u64(h, *ns);
        }
        NetEvent::NodeCrash { ns, node } => {
            h = fnv_u64(h, 7);
            h = fnv_u64(h, *ns);
            h = fnv_u64(h, *node as u64);
        }
        NetEvent::NodeRestart {
            ns,
            node,
            boot_count,
        } => {
            h = fnv_u64(h, 8);
            h = fnv_u64(h, *ns);
            h = fnv_u64(h, *node as u64);
            h = fnv_u64(h, u64::from(*boot_count));
        }
        NetEvent::LinkUpdated {
            ns,
            from,
            to,
            latency_ns,
            jitter_ns,
            drop_ppm,
            duplicate_ppm,
        } => {
            h = fnv_u64(h, 9);
            h = fnv_u64(h, *ns);
            h = fnv_u64(h, *from as u64);
            h = fnv_u64(h, *to as u64);
            h = fnv_u64(h, *latency_ns);
            h = fnv_u64(h, *jitter_ns);
            h = fnv_u64(h, u64::from(*drop_ppm));
            h = fnv_u64(h, u64::from(*duplicate_ppm));
        }
        NetEvent::Clog {
            ns,
            from,
            to,
            until_ns,
            mode,
        } => {
            h = fnv_u64(h, 10);
            h = fnv_u64(h, *ns);
            h = fnv_u64(h, from.map_or(u64::MAX, |v| v as u64));
            h = fnv_u64(h, to.map_or(u64::MAX, |v| v as u64));
            h = fnv_u64(h, *until_ns);
            h = fnv_u64(h, *mode as u64);
        }
        NetEvent::Unclog { ns, from, to } => {
            h = fnv_u64(h, 11);
            h = fnv_u64(h, *ns);
            h = fnv_u64(h, from.map_or(u64::MAX, |v| v as u64));
            h = fnv_u64(h, to.map_or(u64::MAX, |v| v as u64));
        }
        NetEvent::NodePause { ns, node } => {
            h = fnv_u64(h, 12);
            h = fnv_u64(h, *ns);
            h = fnv_u64(h, *node as u64);
        }
        NetEvent::NodeResume { ns, node } => {
            h = fnv_u64(h, 13);
            h = fnv_u64(h, *ns);
            h = fnv_u64(h, *node as u64);
        }
        NetEvent::ClockStep { ns, node, delta_ns } => {
            h = fnv_u64(h, 14);
            h = fnv_u64(h, *ns);
            h = fnv_u64(h, *node as u64);
            h = fnv_u64(h, *delta_ns);
        }
        NetEvent::ClockDrift {
            ns,
            node,
            drift_ppm,
        } => {
            h = fnv_u64(h, 15);
            h = fnv_u64(h, *ns);
            h = fnv_u64(h, *node as u64);
            h = fnv_u64(h, *drift_ppm as u64);
        }
        NetEvent::NemesisToggled { ns, enabled } => {
            h = fnv_u64(h, 16);
            h = fnv_u64(h, *ns);
            h = fnv_u64(h, u64::from(*enabled));
        }
        NetEvent::BuggifyToggled { ns, enabled } => {
            h = fnv_u64(h, 17);
            h = fnv_u64(h, *ns);
            h = fnv_u64(h, u64::from(*enabled));
        }
        NetEvent::DiskPowerLoss {
            ns,
            node,
            dirty_dropped,
            partial_flushed,
            torn_sectors,
        } => {
            h = fnv_u64(h, 18);
            h = fnv_u64(h, *ns);
            h = fnv_u64(h, *node as u64);
            h = fnv_u64(h, *dirty_dropped);
            h = fnv_u64(h, *partial_flushed);
            h = fnv_u64(h, *torn_sectors);
        }
    }
    h
}

fn format_net_event_compact(event: &NetEvent) -> (String, Option<u64>) {
    match event {
        NetEvent::Tx {
            src,
            len,
            frame_hash,
            summary,
            ..
        } => (
            format!("tx node{src} ({len}B): {summary}"),
            Some(*frame_hash),
        ),
        NetEvent::Deliver {
            src,
            dst,
            len,
            latency_ns,
            ..
        } => (
            format!("deliver node{src}->node{dst} ({len}B, +{latency_ns}ns)"),
            None,
        ),
        NetEvent::Drop {
            src,
            dst,
            len,
            reason,
            ..
        } => (
            format!("drop node{src}->node{dst} ({len}B, {reason:?})"),
            None,
        ),
        NetEvent::Duplicate {
            src,
            dst,
            len,
            extra_delay_ns,
            ..
        } => (
            format!("duplicate node{src}->node{dst} ({len}B, +{extra_delay_ns}ns)"),
            None,
        ),
        NetEvent::Partition {
            blocked_pairs,
            asymmetric,
            ..
        } => (
            format!("partition (blocked={blocked_pairs}, asymmetric={asymmetric})"),
            None,
        ),
        NetEvent::Heal { .. } => ("heal".into(), None),
        NetEvent::NodeCrash { node, .. } => (format!("crash node{node}"), None),
        NetEvent::NodeRestart {
            node, boot_count, ..
        } => (format!("restart node{node} (boot {boot_count})"), None),
        NetEvent::LinkUpdated {
            from,
            to,
            latency_ns,
            jitter_ns,
            drop_ppm,
            duplicate_ppm,
            ..
        } => (
            format!(
                "link node{from}->node{to} (lat={latency_ns}ns, jit={jitter_ns}ns, drop={drop_ppm}ppm, dup={duplicate_ppm}ppm)"
            ),
            None,
        ),
        NetEvent::Clog {
            from,
            to,
            until_ns,
            mode,
            ..
        } => (
            format!("clog {from:?}->{to:?} ({mode:?}, until={until_ns}ns)"),
            None,
        ),
        NetEvent::Unclog { from, to, .. } => (format!("unclog {from:?}->{to:?}"), None),
        NetEvent::NodePause { node, .. } => (format!("pause node{node}"), None),
        NetEvent::NodeResume { node, .. } => (format!("resume node{node}"), None),
        NetEvent::ClockStep { node, delta_ns, .. } => {
            (format!("clock_step node{node} (+{delta_ns}ns)"), None)
        }
        NetEvent::ClockDrift {
            node, drift_ppm, ..
        } => (format!("clock_drift node{node} ({drift_ppm}ppm)"), None),
        NetEvent::NemesisToggled { enabled, .. } => (format!("nemesis={enabled}"), None),
        NetEvent::BuggifyToggled { enabled, .. } => (format!("buggify={enabled}"), None),
        NetEvent::DiskPowerLoss {
            node,
            dirty_dropped,
            partial_flushed,
            torn_sectors,
            ..
        } => (
            format!(
                "disk_power_loss node{node} (dropped={dirty_dropped}, partial_flushed={partial_flushed}, torn={torn_sectors})"
            ),
            None,
        ),
    }
}

/// Lifecycle transition recorded on a node for boot-scoped cross-node pair
/// extraction (#1560, #1574).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum LifecycleResetKind {
    Crash,
    Restart,
}

/// Zero-I/O observer that tracks exit statuses, failed SDK assertions, and
/// node crash/restart lifecycle boundaries on the fly for fast in-memory
/// exploration trials, plus optional post-fork network and console trace
/// capture for divergence diffing.
#[derive(Clone)]
pub(crate) struct InMemoryJudgeObserver {
    pub(crate) statuses: Vec<Option<i32>>,
    pub(crate) failed_assertions: Vec<Vec<FailedAssertion>>,
    /// Crash/restart lifecycle boundaries `(ns, node, kind)` so cross-node pair
    /// extraction orders crashes after equal-time pre-crash probes and restarts
    /// before equal-time post-restart probes (#1560, #1574).
    pub(crate) lifecycle_resets: Vec<(u64, usize, LifecycleResetKind)>,
    init_marks: Vec<rewind_trace::InitMarks>,
    node_slice_ns: Vec<u64>,
    trace: Option<DivergenceTraceCapture>,
    /// Optional non-barrier guest signal name (`http://rewind/signal/<name>`)
    /// that stops the warm-root boot immediately at the matching round.
    stop_on_signal: Option<String>,
    signal_matched: bool,
}

impl InMemoryJudgeObserver {
    pub(crate) fn new(nodes: usize) -> Self {
        Self {
            statuses: vec![None; nodes],
            failed_assertions: vec![Vec::new(); nodes],
            lifecycle_resets: Vec::new(),
            init_marks: vec![rewind_trace::InitMarks::default(); nodes],
            node_slice_ns: vec![0; nodes],
            trace: None,
            stop_on_signal: None,
            signal_matched: false,
        }
    }

    pub(crate) fn from_warm_root(
        statuses: Vec<Option<i32>>,
        failed_assertions: Vec<Vec<FailedAssertion>>,
        lifecycle_resets: Vec<(u64, usize, LifecycleResetKind)>,
        node_slice_ns: Vec<u64>,
    ) -> Self {
        let nodes = statuses.len();
        Self {
            statuses,
            failed_assertions,
            lifecycle_resets,
            init_marks: vec![rewind_trace::InitMarks::default(); nodes],
            node_slice_ns,
            trace: None,
            stop_on_signal: None,
            signal_matched: false,
        }
    }

    pub(crate) fn set_stop_on_signal(&mut self, name: Option<String>) {
        self.stop_on_signal = name;
        self.signal_matched = false;
    }

    pub(crate) fn signal_matched(&self) -> bool {
        self.signal_matched
    }

    pub(crate) fn node_slice_ns(&self) -> &[u64] {
        &self.node_slice_ns
    }

    pub(crate) fn enable_trace(&mut self, from_ns: u64) {
        for t in &mut self.node_slice_ns {
            *t = (*t).max(from_ns);
        }
        self.trace = Some(DivergenceTraceCapture::new(self.statuses.len(), from_ns));
    }

    pub(crate) fn take_trace(&mut self) -> Option<CapturedTrace> {
        let mut tr = self.trace.take()?;
        tr.flush_partial();
        Some(CapturedTrace {
            net_events: tr.net_events,
            console_lines: tr.console_lines,
            net_truncated: tr.net_truncated,
            log_truncated: tr.log_truncated,
        })
    }
}

impl ClusterObserver for InMemoryJudgeObserver {
    fn wants_trace_records(&self) -> bool {
        false
    }

    fn control_signal(&mut self, signal: &rewind_vmm::control::ControlSignal) {
        if !signal.barrier
            && self.stop_on_signal.as_deref() == Some(signal.name.as_str())
        {
            self.signal_matched = true;
        }
    }

    fn stop(&self) -> bool {
        self.signal_matched
    }

    fn node_slice_time(&mut self, node: usize, cluster_ns: u64) {
        if let Some(slot) = self.node_slice_ns.get_mut(node) {
            *slot = (*slot).max(cluster_ns);
        }
    }

    fn node_record(&mut self, node: usize, step: u64, record: &[u8]) {
        if record.len() < 6 {
            return;
        }
        let kind = u16::from_le_bytes([record[4], record[5]]);
        // Only Mark (10) and Console (1, when capturing a divergence trace)
        // affect in-memory judging; skip Event::decode for everything else.
        if kind != 10 && !(kind == 1 && self.trace.is_some()) {
            return;
        }
        let Ok(event) = Event::decode(step, record) else {
            return;
        };
        match &event.kind {
            EventKind::Console { text } => {
                if let Some(tr) = &mut self.trace {
                    let at_ns = self
                        .node_slice_ns
                        .get(node)
                        .copied()
                        .unwrap_or(tr.from_ns);
                    tr.push_bytes(node, at_ns, text.as_bytes());
                }
            }
            EventKind::Mark { .. } => {
                if let Some(rewind_init::Mark::Exit { status }) =
                    self.init_marks[node].mark(&event)
                {
                    self.statuses[node] = Some(status);
                }
                if let Some(mark) = event.sdk_mark()
                    && mark.is_failed_assertion()
                {
                    self.failed_assertions[node].push(FailedAssertion {
                        step: event.step,
                        pid: event.pid,
                        tid: event.tid,
                        text: mark.words(),
                    });
                }
            }
            _ => {}
        }
    }

    fn node_serial(&mut self, node: usize, _step: u64, byte: u8) {
        let Some(tr) = &mut self.trace else {
            return;
        };
        let at_ns = self
            .node_slice_ns
            .get(node)
            .copied()
            .unwrap_or(tr.from_ns);
        tr.push_bytes(node, at_ns, &[byte]);
    }

    fn net_event(&mut self, event: &NetEvent) {
        match event {
            NetEvent::NodeCrash { ns, node } => {
                self.lifecycle_resets
                    .push((*ns, *node, LifecycleResetKind::Crash));
            }
            NetEvent::NodeRestart { ns, node, .. } => {
                if let Some(marks) = self.init_marks.get_mut(*node) {
                    *marks = rewind_trace::InitMarks::default();
                }
                self.lifecycle_resets
                    .push((*ns, *node, LifecycleResetKind::Restart));
            }
            _ => {}
        }
        let Some(tr) = &mut self.trace else {
            return;
        };
        if event.ns() < tr.from_ns {
            return;
        }
        if tr.net_events.len() >= MAX_TRACED_NET_EVENTS {
            tr.net_truncated = true;
            return;
        }
        let (summary, frame_hash) = format_net_event_compact(event);
        tr.net_events.push(TracedNetEvent {
            ns: event.ns(),
            fingerprint: fingerprint_net_event(event),
            summary,
            frame_hash,
        });
    }
}

/// Outcome of an in-memory cluster trial with zero trace/manifest disk I/O.
#[derive(Clone, Debug)]
pub struct ClusterEvalResult {
    pub passed: bool,
    pub stop: ClusterStop,
    pub cluster_ns: u64,
    pub cluster_step: u64,
    pub wall_ms: u64,
    pub failure_reasons: Vec<String>,
}

impl ClusterRun {
    /// Executes a [`ClusterConfig`] purely in memory (`DirtyLog::Off`, zero
    /// trace/network/manifest disk writes) and computes the exact same pass/fail
    /// verdict as [`ClusterRun::record`].
    pub fn evaluate_in_memory(
        cfg: ClusterConfig,
        wall_timeout: Option<Duration>,
    ) -> Result<ClusterEvalResult> {
        let started = Instant::now();
        let deadline = wall_timeout.map(|d| started + d);
        let stop_when = cfg.stop_when;
        let node_meta: Vec<(String, NodeRole)> = cfg
            .nodes
            .iter()
            .map(|n| (n.name.clone(), n.role))
            .collect();

        let mut cluster = Cluster::boot(cfg, DirtyLog::Off)?;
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

        Ok(ClusterEvalResult {
            passed: failure_reasons.is_empty(),
            stop: outcome.stop,
            cluster_ns: outcome.cluster_ns,
            cluster_step: outcome.cluster_step,
            wall_ms,
            failure_reasons,
        })
    }
}

pub(crate) fn format_reason(r: &Reason) -> String {
    match r {
        Reason::TimedOut => "timed out".into(),
        Reason::Exited { code } => format!("exited with code {code}"),
        Reason::Killed { signal, core } => {
            if *core {
                format!("killed by signal {signal} (core dumped)")
            } else {
                format!("killed by signal {signal}")
            }
        }
        Reason::Crashed => "crashed before exiting".into(),
        Reason::MissingOutputs { paths } => format!("missing outputs: {}", paths.join(", ")),
        Reason::FailedAssertions { assertions } => assertions
            .iter()
            .map(|a| format!("step {}: {}", a.step, a.text))
            .collect::<Vec<_>>()
            .join("; "),
    }
}

/// Summary of one explored schedule in `rewind cluster check`.
#[derive(Clone, Debug)]
pub struct ClusterCheckEntry {
    pub seed: u64,
    pub schedule: u64,
    pub passed: bool,
    pub cluster_ns: u64,
    pub wall_ms: u64,
    /// Recorded on-disk run (present for differing runs; `None` for matching
    /// trials evaluated purely in memory with zero disk I/O).
    pub run: Option<ClusterRun>,
    pub differs: bool,
}

/// Narrowed fault window from `rewind cluster check`.
#[derive(Clone, Debug)]
pub struct ClusterNarrowed {
    pub schedule: u64,
    pub seed: u64,
    pub from_ms: u64,
    pub until_ms: u64,
    pub failing: ClusterRun,
    pub passing: Option<ClusterRun>,
}

/// Full result of `rewind cluster check`.
#[derive(Clone, Debug)]
pub struct ClusterCheckResult {
    pub baseline: ClusterRun,
    pub entries: Vec<ClusterCheckEntry>,
    pub narrowed: Option<ClusterNarrowed>,
}

/// Explores schedules/seeds/nemesis faults on a cluster spec in parallel across
/// host cores, and narrows the first differing schedule's fault window via
/// bisection.
///
/// Key fast-path properties:
/// - Resolves the spec, `initrd`, root images, and Nix packages **once** into a
///   [`PreparedClusterTemplate`].
/// - Runs each worker with `parallel = false` when `jobs > 1` to avoid
///   `jobs × nodes` thread oversubscription, and pins workers to allowed host
///   CPUs on Linux.
/// - Dispatches work via an `AtomicUsize` work queue (no straggler batch
///   barriers) with immediate early-stop on the first differing trial when
///   `!all`.
/// - Evaluates trials purely in memory (`DirtyLog::Off`, zero trace/manifest
///   disk I/O), recording on disk only the baseline, differing trials, and the
///   final narrowed failing run.
#[allow(clippy::too_many_arguments, reason = "cluster check parameters")]
pub fn check_cluster(
    home: &Home,
    guest: &Guest,
    spec_file: &ClusterSpecFile,
    spec_dir: &Path,
    spec_source: &str,
    base_opts: &ClusterRunOptions,
    schedules: u64,
    seeds: u64,
    jobs: usize,
    all: bool,
    narrow: bool,
    mut on_entry: impl FnMut(&ClusterCheckEntry),
) -> Result<ClusterCheckResult> {
    // 0. Prepare reusable cluster template once (reads initrd / hashes images once).
    let template =
        PreparedClusterTemplate::prepare(home, guest, spec_file, spec_dir, spec_source, base_opts)?;

    // 1. Run unperturbed baseline (schedule 0, base seed, nemesis off, full keyframes).
    let base_prepared = template.materialize(
        base_opts.seed,
        0,
        base_opts.fault_window_from_ns..base_opts.fault_window_until_ns,
        false,
        base_opts.buggify_enabled,
        cluster_parallel_enabled(),
    )?;
    let baseline = ClusterRun::record(
        home,
        &base_prepared,
        Keyframes::Take,
        false,
        base_opts.wall_timeout,
    )?;
    let base_passed = baseline.manifest.verdict.passed();

    let mut work_items: Vec<(u64, u64)> = Vec::new();
    for s_off in 0..seeds {
        let seed = base_opts.seed + s_off;
        if s_off > 0 {
            work_items.push((seed, 0));
        }
        for sched in 1..=schedules {
            work_items.push((seed, sched));
        }
    }

    let workers = jobs.max(1).min(work_items.len().max(1));
    let worker_parallel = workers == 1 && cluster_parallel_enabled();
    let pin_cpus = if workers > 1 && rewind_vmm::affinity::pin_enabled() {
        rewind_vmm::affinity::allowed_cpus()
    } else {
        Vec::new()
    };

    let mut entries = Vec::with_capacity(work_items.len());
    let mut first_diff: Option<ClusterCheckEntry> = None;

    if !work_items.is_empty() {
        let next_idx = AtomicUsize::new(0);
        let stop_flag = AtomicBool::new(false);
        let (tx, rx) = mpsc::channel::<Result<ClusterCheckEntry>>();

        let template_ref = &template;
        let work_ref = &work_items;
        let next_ref = &next_idx;
        let stop_ref = &stop_flag;
        let cpus_ref = &pin_cpus;
        let fault_window = base_opts.fault_window_from_ns..base_opts.fault_window_until_ns;
        let nemesis_enabled = base_opts.nemesis_enabled;
        let buggify_enabled = base_opts.buggify_enabled;
        let wall_timeout = base_opts.wall_timeout;

        let mut first_err: Option<anyhow::Error> = None;

        std::thread::scope(|s| {
            for worker_id in 0..workers {
                let tx = tx.clone();
                let fw = fault_window.clone();
                s.spawn(move || {
                    if !cpus_ref.is_empty() {
                        rewind_vmm::affinity::pin_current_thread(
                            cpus_ref[worker_id % cpus_ref.len()],
                        );
                    }
                    loop {
                        if !all && stop_ref.load(Ordering::Acquire) {
                            break;
                        }
                        let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                        if idx >= work_ref.len() {
                            break;
                        }
                        let (seed, schedule) = work_ref[idx];
                        let cfg = template_ref.materialize_config(
                            seed,
                            schedule,
                            fw.clone(),
                            nemesis_enabled,
                            buggify_enabled,
                            worker_parallel,
                        );
                        let res = ClusterRun::evaluate_in_memory(cfg, wall_timeout).map(|eval| {
                            let differs = eval.passed != base_passed;
                            if differs && !all {
                                stop_ref.store(true, Ordering::Release);
                            }
                            ClusterCheckEntry {
                                seed,
                                schedule,
                                passed: eval.passed,
                                cluster_ns: eval.cluster_ns,
                                wall_ms: eval.wall_ms,
                                run: None,
                                differs,
                            }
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
                    Ok(mut entry) => {
                        if entry.differs {
                            if !all {
                                stop_ref.store(true, Ordering::Release);
                            }
                            // Persist differing runs on disk so callers can inspect them.
                            let prep = template_ref.materialize(
                                entry.seed,
                                entry.schedule,
                                fault_window.clone(),
                                nemesis_enabled,
                                buggify_enabled,
                                worker_parallel,
                            );
                            match prep.and_then(|p| {
                                ClusterRun::record(home, &p, Keyframes::Skip, false, wall_timeout)
                            }) {
                                Ok(recorded) => entry.run = Some(recorded),
                                Err(e) => {
                                    first_err.get_or_insert(e);
                                    stop_ref.store(true, Ordering::Release);
                                    continue;
                                }
                            }
                            if first_diff.is_none() {
                                first_diff = Some(entry.clone());
                            }
                        }
                        on_entry(&entry);
                        entries.push(entry);
                    }
                    Err(e) => {
                        first_err.get_or_insert(e);
                        stop_ref.store(true, Ordering::Release);
                    }
                }
            }
        });

        if let Some(err) = first_err {
            return Err(err);
        }
    }

    // 2. Bisect the virtual-time fault window (in milliseconds) of the first
    //    differing perturbed schedule!
    let narrowed = if narrow
        && let Some(diff) = first_diff
        && diff.schedule != 0
    {
        let end_ms = (diff.cluster_ns / 1_000_000).max(1);
        let seed = diff.seed;
        let schedule = diff.schedule;
        let initial_eval = ClusterEvalResult {
            passed: diff.passed,
            stop: ClusterStop::Completed,
            cluster_ns: diff.cluster_ns,
            cluster_step: 0,
            wall_ms: diff.wall_ms,
            failure_reasons: Vec::new(),
        };

        let narrowed = crate::check::narrow(
            (0, end_ms + 1),
            jobs.max(1),
            initial_eval,
            |windows| {
                let probe_parallel = windows.len() == 1 && cluster_parallel_enabled();
                let cpus_ref = &pin_cpus;
                let template_ref = &template;
                let nemesis_enabled = base_opts.nemesis_enabled;
                let buggify_enabled = base_opts.buggify_enabled;
                let wall_timeout = base_opts.wall_timeout;
                let results: Vec<Result<ClusterEvalResult>> = std::thread::scope(|s| {
                    let handles: Vec<_> = windows
                        .iter()
                        .enumerate()
                        .map(|(i, &(from_ms, until_ms))| {
                            s.spawn(move || -> Result<ClusterEvalResult> {
                                if !cpus_ref.is_empty() {
                                    rewind_vmm::affinity::pin_current_thread(
                                        cpus_ref[i % cpus_ref.len()],
                                    );
                                }
                                let cfg = template_ref.materialize_config(
                                    seed,
                                    schedule,
                                    from_ms.saturating_mul(1_000_000)
                                        ..until_ms.saturating_mul(1_000_000),
                                    nemesis_enabled,
                                    buggify_enabled,
                                    probe_parallel,
                                );
                                ClusterRun::evaluate_in_memory(cfg, wall_timeout)
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("cluster narrow worker panicked"))
                        .collect()
                });
                results.into_iter().collect()
            },
            |eval| Ok(eval.passed != base_passed),
        )?;

        // Re-record the narrowed failing run with keyframes so it can be inspected!
        let final_prep = template.materialize(
            seed,
            schedule,
            narrowed.from.saturating_mul(1_000_000)..narrowed.until.saturating_mul(1_000_000),
            base_opts.nemesis_enabled,
            base_opts.buggify_enabled,
            cluster_parallel_enabled(),
        )?;
        let failing = ClusterRun::record(
            home,
            &final_prep,
            Keyframes::Take,
            false,
            base_opts.wall_timeout,
        )?;
        let passing = if narrowed.without_last.is_some() && narrowed.until > narrowed.from + 1 {
            let pass_prep = template.materialize(
                seed,
                schedule,
                narrowed.from.saturating_mul(1_000_000)
                    ..(narrowed.until - 1).saturating_mul(1_000_000),
                base_opts.nemesis_enabled,
                base_opts.buggify_enabled,
                cluster_parallel_enabled(),
            )?;
            Some(ClusterRun::record(
                home,
                &pass_prep,
                Keyframes::Skip,
                false,
                base_opts.wall_timeout,
            )?)
        } else {
            None
        };

        Some(ClusterNarrowed {
            schedule,
            seed,
            from_ms: narrowed.from,
            until_ms: narrowed.until,
            failing,
            passing,
        })
    } else {
        None
    };

    Ok(ClusterCheckResult {
        baseline,
        entries,
        narrowed,
    })
}

/// Summary returned by [`ClusterRun::export_pcap`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcapStats {
    pub packets: u64,
    pub bytes: u64,
    pub from_ns: u64,
    pub to_ns: u64,
}

/// Options controlling [`ClusterRun::export_video`].
#[derive(Clone, Debug)]
pub struct VideoExportOptions {
    pub fps: u32,
    pub from_ms: Option<u64>,
    pub to_ms: Option<u64>,
    /// Burn the virtual timestamp (`VT mm:ss.mmm`) into the top-right corner.
    pub timestamp_overlay: bool,
    /// Render recorded paravirtual mouse cursor, click ripples, and keypresses.
    pub input_overlay: bool,
}

impl Default for VideoExportOptions {
    fn default() -> VideoExportOptions {
        VideoExportOptions {
            fps: 30,
            from_ms: None,
            to_ms: None,
            timestamp_overlay: false,
            input_overlay: false,
        }
    }
}

/// Summary returned by [`ClusterRun::export_video`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoExportStats {
    pub frames: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub from_ns: u64,
    pub to_ns: u64,
    pub non_blank_frames: u64,
}

struct NoopObserver;
impl ClusterObserver for NoopObserver {}

pub(crate) fn pack_bgr0_frame(
    width: u32,
    height: u32,
    stride: u32,
    src: &[u8],
    dst: &mut Vec<u8>,
) {
    let row_bytes = (width as usize) * 4;
    let total = row_bytes * (height as usize);
    dst.resize(total, 0);
    if stride as usize == row_bytes && src.len() >= total {
        dst.copy_from_slice(&src[..total]);
    } else {
        for y in 0..(height as usize) {
            let s_off = y * (stride as usize);
            let d_off = y * row_bytes;
            if s_off + row_bytes <= src.len() {
                dst[d_off..d_off + row_bytes].copy_from_slice(&src[s_off..s_off + row_bytes]);
            }
        }
    }
}

/// Writes one packed `bgr0` frame directly to `out_path`.
///
/// Zero-dependency formats (`.raw`, `.bgr0`, `.bmp`, `.ppm`) are written
/// directly in pure Rust without spawning a subprocess; compressed image
/// formats (`.png`, `.jpg`, `.jpeg`, `.webp`) are encoded via `ffmpeg`.
pub(crate) fn write_bgr0_image(
    out_path: &Path,
    width: u32,
    height: u32,
    bgr0: &[u8],
) -> Result<()> {
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let ext = out_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("png")
        .to_ascii_lowercase();
    match ext.as_str() {
        "raw" | "bgr0" => {
            fs::write(out_path, bgr0)
                .with_context(|| format!("writing {}", out_path.display()))?;
        }
        "bmp" => {
            // Standard 32-bit BI_RGB top-down BMP (negative height = top-to-bottom BGRX rows).
            let pixel_bytes = width
                .checked_mul(height)
                .and_then(|n| n.checked_mul(4))
                .context("BMP dimensions overflow u32")?;
            let file_size = 54u32.checked_add(pixel_bytes).context("BMP size overflow")?;
            let mut hdr = [0u8; 54];
            hdr[0..2].copy_from_slice(b"BM");
            hdr[2..6].copy_from_slice(&file_size.to_le_bytes());
            hdr[10..14].copy_from_slice(&54u32.to_le_bytes());
            hdr[14..18].copy_from_slice(&40u32.to_le_bytes()); // BITMAPINFOHEADER
            hdr[18..22].copy_from_slice(&(width as i32).to_le_bytes());
            hdr[22..26].copy_from_slice(&(-(height as i32)).to_le_bytes());
            hdr[26..28].copy_from_slice(&1u16.to_le_bytes()); // planes
            hdr[28..30].copy_from_slice(&32u16.to_le_bytes()); // bpp
            hdr[34..38].copy_from_slice(&pixel_bytes.to_le_bytes());
            let mut f = std::io::BufWriter::new(
                File::create(out_path)
                    .with_context(|| format!("creating {}", out_path.display()))?,
            );
            let mut opaque = bgr0[..pixel_bytes as usize].to_vec();
            for px in opaque.as_chunks_mut::<4>().0 {
                px[3] = 0xFF;
            }
            f.write_all(&hdr)?;
            f.write_all(&opaque)?;
            f.flush()?;
        }
        "ppm" => {
            let mut f = std::io::BufWriter::new(
                File::create(out_path)
                    .with_context(|| format!("creating {}", out_path.display()))?,
            );
            write!(f, "P6\n{width} {height}\n255\n")?;
            let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
            for px in bgr0.as_chunks::<4>().0 {
                rgb.push(px[2]); // R
                rgb.push(px[1]); // G
                rgb.push(px[0]); // B
            }
            f.write_all(&rgb)?;
            f.flush()?;
        }
        _ => {
            let mut pipe = FfmpegPipe::spawn(out_path, &ext, width, height, 30, true)?;
            pipe.write_frame(bgr0)?;
            pipe.finish(out_path)?;
        }
    }
    Ok(())
}

struct FfmpegPipe {
    child: std::process::Child,
    stdin: Option<std::io::BufWriter<std::process::ChildStdin>>,
}

impl FfmpegPipe {
    fn spawn(
        out_path: &Path,
        ext: &str,
        width: u32,
        height: u32,
        fps: u32,
        single_png: bool,
    ) -> Result<FfmpegPipe> {
        let mut cmd = std::process::Command::new("ffmpeg");
        cmd.args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgr0",
            "-s",
            &format!("{width}x{height}"),
        ]);
        if !single_png {
            cmd.args(["-r", &fps.to_string()]);
        }
        cmd.args(["-i", "-"]);
        if single_png {
            cmd.args(["-frames:v", "1"]);
        } else {
            match ext {
                "mp4" | "mov" | "mkv" => {
                    cmd.args([
                        "-c:v",
                        "libx264",
                        "-pix_fmt",
                        "yuv420p",
                        "-crf",
                        "20",
                        "-preset",
                        "fast",
                        "-movflags",
                        "+faststart",
                    ]);
                }
                "webm" => {
                    cmd.args([
                        "-c:v",
                        "libvpx-vp9",
                        "-pix_fmt",
                        "yuv420p",
                        "-crf",
                        "30",
                        "-b:v",
                        "0",
                    ]);
                }
                "gif" => {
                    cmd.args([
                        "-vf",
                        "split[s0][s1];[s0]palettegen[p];[s1][p]paletteuse",
                    ]);
                }
                _ => {
                    cmd.args(["-pix_fmt", "yuv420p"]);
                }
            }
        }
        cmd.arg(out_path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());

        let mut child = cmd.spawn().with_context(|| {
            "spawning `ffmpeg` to encode deterministic screencast (install ffmpeg or export `.raw`)"
        })?;
        let stdin = child
            .stdin
            .take()
            .context("capturing ffmpeg stdin")?;
        Ok(FfmpegPipe {
            child,
            stdin: Some(std::io::BufWriter::new(stdin)),
        })
    }

    fn write_frame(&mut self, bgr0: &[u8]) -> Result<()> {
        if let Some(stdin) = self.stdin.as_mut() {
            stdin.write_all(bgr0).context("writing frame to ffmpeg")?;
        }
        Ok(())
    }

    fn finish(mut self, out_path: &Path) -> Result<()> {
        if let Some(mut stdin) = self.stdin.take() {
            stdin.flush()?;
        }
        let output = self
            .child
            .wait_with_output()
            .context("waiting for ffmpeg to finish encoding")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "ffmpeg failed encoding {} ({}): {}",
                out_path.display(),
                output.status,
                stderr.trim()
            );
        }
        Ok(())
    }
}

/// Nanosecond-resolution libpcap magic (`0xa1b23c4d`, little-endian).
const PCAP_MAGIC_NSEC: u32 = 0xa1b2_3c4d;
const PCAP_VERSION_MAJOR: u16 = 2;
const PCAP_VERSION_MINOR: u16 = 4;
const PCAP_SNAPLEN: u32 = 65_535;
const PCAP_LINKTYPE_ETHERNET: u32 = 1;

fn write_pcap_header(out: &mut dyn Write) -> std::io::Result<()> {
    let mut hdr = [0u8; 24];
    hdr[0..4].copy_from_slice(&PCAP_MAGIC_NSEC.to_le_bytes());
    hdr[4..6].copy_from_slice(&PCAP_VERSION_MAJOR.to_le_bytes());
    hdr[6..8].copy_from_slice(&PCAP_VERSION_MINOR.to_le_bytes());
    // thiszone = 0, sigfigs = 0
    hdr[16..20].copy_from_slice(&PCAP_SNAPLEN.to_le_bytes());
    hdr[20..24].copy_from_slice(&PCAP_LINKTYPE_ETHERNET.to_le_bytes());
    out.write_all(&hdr)
}

fn write_pcap_packet(
    out: &mut dyn Write,
    epoch_secs: u64,
    cluster_ns: u64,
    frame: &[u8],
) -> std::io::Result<()> {
    let ts_sec = epoch_secs.saturating_add(cluster_ns / 1_000_000_000) as u32;
    let ts_nsec = (cluster_ns % 1_000_000_000) as u32;
    let orig_len = frame.len() as u32;
    let incl_len = frame.len().min(PCAP_SNAPLEN as usize) as u32;
    let mut rec = [0u8; 16];
    rec[0..4].copy_from_slice(&ts_sec.to_le_bytes());
    rec[4..8].copy_from_slice(&ts_nsec.to_le_bytes());
    rec[8..12].copy_from_slice(&incl_len.to_le_bytes());
    rec[12..16].copy_from_slice(&orig_len.to_le_bytes());
    out.write_all(&rec)?;
    out.write_all(&frame[..incl_len as usize])
}

struct PcapObserver<'a> {
    out: &'a mut dyn Write,
    epoch_secs: u64,
    from_ns: u64,
    to_ns: Option<u64>,
    filter: Option<(usize, [u8; 6])>,
    packets: u64,
    bytes: u64,
    error: Option<anyhow::Error>,
}

impl ClusterObserver for PcapObserver<'_> {
    fn net_tx_frame(&mut self, ns: u64, src: usize, frame: &[u8]) {
        if self.error.is_some() || frame.len() < 14 {
            return;
        }
        if ns < self.from_ns || self.to_ns.is_some_and(|t| ns > t) {
            return;
        }
        if let Some((f_idx, f_mac)) = self.filter {
            let dst_mac = &frame[0..6];
            let is_bcast = dst_mac == [0xff; 6] || (dst_mac[0] & 1) != 0;
            if src != f_idx && dst_mac != f_mac && !is_bcast {
                return;
            }
        }
        if let Err(e) = write_pcap_packet(self.out, self.epoch_secs, ns, frame) {
            self.error = Some(e.into());
        } else {
            self.packets += 1;
            self.bytes += frame.len() as u64;
        }
    }

    fn stop(&self) -> bool {
        self.error.is_some()
    }
}

/// Formats a `NetEvent` as one readable line using node names from `names`.
pub fn format_net_event(event: &NetEvent, names: &[String]) -> String {
    let name = |idx: usize| {
        names
            .get(idx)
            .map(String::as_str)
            .unwrap_or("?")
    };
    match event {
        NetEvent::Tx {
            ns,
            src,
            dst_mac,
            len,
            frame_hash,
            summary,
        } => format!(
            "{:>10.3}ms  TX       {} -> {}  ({} B, #{:016x})  {}",
            *ns as f64 / 1_000_000.0,
            name(*src),
            dst_mac,
            len,
            frame_hash,
            summary
        ),
        NetEvent::Deliver {
            ns,
            src,
            dst,
            len,
            latency_ns,
        } => format!(
            "{:>10.3}ms  DELIVER  {} -> {}  ({} B, lat {:.3}ms)",
            *ns as f64 / 1_000_000.0,
            name(*src),
            name(*dst),
            len,
            *latency_ns as f64 / 1_000_000.0
        ),
        NetEvent::Drop {
            ns,
            src,
            dst,
            len,
            reason,
        } => format!(
            "{:>10.3}ms  DROP     {} -> {}  ({} B, {:?})",
            *ns as f64 / 1_000_000.0,
            name(*src),
            name(*dst),
            len,
            reason
        ),
        NetEvent::Duplicate {
            ns,
            src,
            dst,
            len,
            extra_delay_ns,
        } => format!(
            "{:>10.3}ms  DUP      {} -> {}  ({} B, +{:.3}ms)",
            *ns as f64 / 1_000_000.0,
            name(*src),
            name(*dst),
            len,
            *extra_delay_ns as f64 / 1_000_000.0
        ),
        NetEvent::Partition {
            ns,
            blocked_pairs,
            asymmetric,
        } => format!(
            "{:>10.3}ms  PART     {} ({} directed links blocked)",
            *ns as f64 / 1_000_000.0,
            if *asymmetric { "asymmetric" } else { "symmetric" },
            blocked_pairs
        ),
        NetEvent::Heal { ns } => format!("{:>10.3}ms  HEAL     all partitions cleared", *ns as f64 / 1_000_000.0),
        NetEvent::NodeCrash { ns, node } => format!(
            "{:>10.3}ms  CRASH    {}",
            *ns as f64 / 1_000_000.0,
            name(*node)
        ),
        NetEvent::NodeRestart {
            ns,
            node,
            boot_count,
        } => format!(
            "{:>10.3}ms  RESTART  {} (boot #{})",
            *ns as f64 / 1_000_000.0,
            name(*node),
            boot_count
        ),
        NetEvent::LinkUpdated {
            ns,
            from,
            to,
            latency_ns,
            jitter_ns,
            drop_ppm,
            duplicate_ppm,
        } => format!(
            "{:>10.3}ms  LINK     {} -> {}  lat={:.3}ms jit={:.3}ms drop={}ppm dup={}ppm",
            *ns as f64 / 1_000_000.0,
            name(*from),
            name(*to),
            *latency_ns as f64 / 1_000_000.0,
            *jitter_ns as f64 / 1_000_000.0,
            drop_ppm,
            duplicate_ppm,
        ),
        NetEvent::Clog {
            ns,
            from,
            to,
            until_ns,
            mode,
        } => {
            let target = match (from, to) {
                (Some(f), Some(t)) => format!("{} -> {}", name(*f), name(*t)),
                (Some(n), None) => format!("{} ({:?})", name(*n), mode),
                _ => "all".into(),
            };
            format!(
                "{:>10.3}ms  CLOG     {target} until {:.3}ms",
                *ns as f64 / 1_000_000.0,
                *until_ns as f64 / 1_000_000.0,
            )
        }
        NetEvent::Unclog { ns, from, to } => {
            let target = match (from, to) {
                (Some(f), Some(t)) => format!("{} -> {}", name(*f), name(*t)),
                (Some(n), None) => name(*n).to_string(),
                _ => "all".into(),
            };
            format!(
                "{:>10.3}ms  UNCLOG   {target}",
                *ns as f64 / 1_000_000.0,
            )
        }
        NetEvent::NodePause { ns, node } => format!(
            "{:>10.3}ms  PAUSE    {}",
            *ns as f64 / 1_000_000.0,
            name(*node),
        ),
        NetEvent::NodeResume { ns, node } => format!(
            "{:>10.3}ms  RESUME   {}",
            *ns as f64 / 1_000_000.0,
            name(*node),
        ),
        NetEvent::ClockStep { ns, node, delta_ns } => format!(
            "{:>10.3}ms  CLKSTEP  {} +{:.3}ms",
            *ns as f64 / 1_000_000.0,
            name(*node),
            *delta_ns as f64 / 1_000_000.0,
        ),
        NetEvent::ClockDrift {
            ns,
            node,
            drift_ppm,
        } => format!(
            "{:>10.3}ms  DRIFT    {} {:+}ppm",
            *ns as f64 / 1_000_000.0,
            name(*node),
            drift_ppm,
        ),
        NetEvent::NemesisToggled { ns, enabled } => format!(
            "{:>10.3}ms  NEMESIS  {}",
            *ns as f64 / 1_000_000.0,
            if *enabled { "enabled" } else { "disabled" },
        ),
        NetEvent::BuggifyToggled { ns, enabled } => format!(
            "{:>10.3}ms  BUGGIFY  {}",
            *ns as f64 / 1_000_000.0,
            if *enabled { "enabled" } else { "disabled" },
        ),
        NetEvent::DiskPowerLoss {
            ns,
            node,
            dirty_dropped,
            partial_flushed,
            torn_sectors,
        } => format!(
            "{:>10.3}ms  DISKLOSS {}  dropped={} partial_flushed={} torn_sectors={}",
            *ns as f64 / 1_000_000.0,
            name(*node),
            dirty_dropped,
            partial_flushed,
            torn_sectors,
        ),
    }
}

/// Summary map of node names -> node indices for filtering.
pub fn node_index_map(manifest: &ClusterManifest) -> BTreeMap<String, usize> {
    manifest
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.name.clone(), i))
        .collect()
}

#[cfg(test)]
mod pcap_tests {
    use super::*;

    #[test]
    fn pcap_header_and_packet_format_match_libpcap_nsec() {
        let mut buf = Vec::new();
        write_pcap_header(&mut buf).unwrap();
        let frame = [0xffu8; 60];
        write_pcap_packet(&mut buf, 1_700_000_000, 1_234_567_890, &frame).unwrap();
        assert_eq!(buf.len(), 24 + 16 + 60);
        assert_eq!(u32::from_le_bytes(buf[0..4].try_into().unwrap()), 0xa1b2_3c4d);
        assert_eq!(u16::from_le_bytes(buf[4..6].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(buf[6..8].try_into().unwrap()), 4);
        assert_eq!(u32::from_le_bytes(buf[20..24].try_into().unwrap()), 1);
        assert_eq!(
            u32::from_le_bytes(buf[24..28].try_into().unwrap()),
            1_700_000_001
        );
        assert_eq!(
            u32::from_le_bytes(buf[28..32].try_into().unwrap()),
            234_567_890
        );
        assert_eq!(u32::from_le_bytes(buf[32..36].try_into().unwrap()), 60);
        assert_eq!(u32::from_le_bytes(buf[36..40].try_into().unwrap()), 60);
        assert_eq!(&buf[40..], &frame);
    }

    #[test]
    fn pack_bgr0_and_timestamp_hud_render_deterministically() {
        let mut src = vec![0u8; 320 * 4 * 64];
        for px in src.as_chunks_mut::<4>().0 {
            *px = [0x10, 0x20, 0x30, 0x00];
        }
        let mut dst = Vec::new();
        pack_bgr0_frame(300, 64, 320 * 4, &src, &mut dst);
        assert_eq!(dst.len(), 300 * 64 * 4);
        assert_eq!(&dst[0..4], &[0x10, 0x20, 0x30, 0x00]);

        let mut hud_a = dst.clone();
        let mut hud_b = dst.clone();
        crate::video_overlay::draw_timestamp_hud(&mut hud_a, 300, 64, 4_233_000_000);
        crate::video_overlay::draw_timestamp_hud(&mut hud_b, 300, 64, 4_233_000_000);
        assert_eq!(hud_a, hud_b);
        assert_ne!(hud_a, dst);
        // Top-left pixel (far from top-right HUD badge) stays untouched.
        assert_eq!(&hud_a[0..4], &[0x10, 0x20, 0x30, 0x00]);

        // Verify zero-dependency BMP, PPM, and raw BGR0 writers.
        let dir = std::env::temp_dir().join(format!("rewind-img-test-{}", std::process::id()));
        let bmp_path = dir.join("out.bmp");
        let ppm_path = dir.join("out.ppm");
        let raw_path = dir.join("out.raw");
        write_bgr0_image(&bmp_path, 300, 64, &hud_a).unwrap();
        write_bgr0_image(&ppm_path, 300, 64, &hud_a).unwrap();
        write_bgr0_image(&raw_path, 300, 64, &hud_a).unwrap();
        let bmp = fs::read(&bmp_path).unwrap();
        assert_eq!(&bmp[0..2], b"BM");
        assert_eq!(bmp.len(), 54 + 300 * 64 * 4);
        assert_eq!(&bmp[54..58], &[0x10, 0x20, 0x30, 0xff]);
        let ppm = fs::read(&ppm_path).unwrap();
        assert!(ppm.starts_with(b"P6\n300 64\n255\n"));
        assert_eq!(&ppm[14..17], &[0x30, 0x20, 0x10]); // RGB order
        assert_eq!(fs::read(&raw_path).unwrap(), hud_a);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepared_template_matches_prepare_cluster_exactly() {
        let dir = std::env::temp_dir().join(format!(
            "rewind-tpl-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let kernel = dir.join("kernel");
        let initrd = dir.join("initrd");
        fs::write(&kernel, b"dummy-kernel").unwrap();
        fs::write(&initrd, b"dummy-initrd-bytes").unwrap();

        let home = Home::at(dir.join("home")).unwrap();
        let guest = Guest {
            kernel,
            initrd,
            kernel_debug: None,
        };
        let spec_file: ClusterSpecFile = serde_json::from_str(
            r#"{
                "name": "tpl-check",
                "mem_mib": 128,
                "network": { "latency_ms": 2 },
                "nodes": [
                    { "name": "srv", "command": ["/bin/true"], "role": "service" },
                    { "name": "cli", "command": ["/bin/true"], "role": "driver" }
                ]
            }"#,
        )
        .unwrap();
        let base_opts = ClusterRunOptions {
            epoch: Some(1_700_000_000),
            ..ClusterRunOptions::default()
        };
        let tpl = PreparedClusterTemplate::prepare(
            &home,
            &guest,
            &spec_file,
            &dir,
            "{}",
            &base_opts,
        )
        .unwrap();

        for (seed, schedule, from_ns, until_ns, nemesis, buggify) in [
            (0u64, 0u64, 0u64, u64::MAX, false, false),
            (42, 7, 100_000_000, 900_000_000, true, true),
            (99, 0, 0, u64::MAX, true, false),
        ] {
            let mut opts = base_opts.clone();
            opts.seed = seed;
            opts.schedule = schedule;
            opts.fault_window_from_ns = from_ns;
            opts.fault_window_until_ns = until_ns;
            opts.nemesis_enabled = nemesis;
            opts.buggify_enabled = buggify;

            let expected =
                prepare_cluster(&home, &guest, &spec_file, &dir, "{}", &opts).unwrap();
            let actual = tpl
                .materialize(
                    seed,
                    schedule,
                    from_ns..until_ns,
                    nemesis,
                    buggify,
                    expected.cluster_config.parallel,
                )
                .unwrap();

            assert_eq!(actual.id, expected.id);
            assert_eq!(actual.manifest.network_json, expected.manifest.network_json);
            assert_eq!(actual.cluster_config.network, expected.cluster_config.network);
            assert_eq!(actual.cluster_config.nodes.len(), expected.cluster_config.nodes.len());
            for (a, e) in actual
                .cluster_config
                .nodes
                .iter()
                .zip(expected.cluster_config.nodes.iter())
            {
                assert_eq!(a.base_seed, e.base_seed);
                assert_eq!(a.config.seed, e.config.seed);
                assert_eq!(a.config.schedule, e.config.schedule);
                assert_eq!(a.config.initrd, e.config.initrd);
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_disk_image_pair_validation_is_symmetric_across_gc_and_restore() {
        let dir = std::env::temp_dir().join(format!(
            "rewind-manifest-pair-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let home = Home::at(dir.join("home")).unwrap();
        let kernel = dir.join("Image");
        let initrd = dir.join("initrd");
        let disk_img = dir.join("base.img");
        fs::write(&kernel, b"fake-kernel").unwrap();
        fs::write(&initrd, b"fake-initrd").unwrap();
        fs::write(&disk_img, vec![0x5Au8; 4096]).unwrap();
        let good_hash =
            blake3::Hash::from(rewind_vmm::disk::hash_file(&disk_img).unwrap())
                .to_hex()
                .to_string();

        let guest = Guest {
            kernel,
            initrd,
            kernel_debug: None,
        };
        let spec_file: ClusterSpecFile = serde_json::from_str(
            r#"{
                "name": "pair-check",
                "nodes": [
                    { "name": "n1", "command": ["/bin/true"] }
                ]
            }"#,
        )
        .unwrap();
        let opts = ClusterRunOptions {
            epoch: Some(1_700_000_000),
            ..ClusterRunOptions::default()
        };
        let mut prepared = prepare_cluster(&home, &guest, &spec_file, &dir, "{}", &opts).unwrap();

        // 1. Older manifests with neither `disk_image` nor `disk_image_hash` are valid.
        prepared.manifest.nodes[0].disk_image = None;
        prepared.manifest.nodes[0].disk_image_hash = None;
        let json_none = serde_json::to_vec(&prepared.manifest).unwrap();
        assert!(extract_cluster_manifest_images(&json_none).is_ok());
        assert!(config_from_manifest(&home, &prepared.manifest).is_ok());

        // 2. Complete matching pair succeeds in both GC and restore.
        prepared.manifest.nodes[0].disk_image = Some(disk_img.clone());
        prepared.manifest.nodes[0].disk_image_hash = Some(good_hash.clone());
        let json_both = serde_json::to_vec(&prepared.manifest).unwrap();
        assert_eq!(
            extract_cluster_manifest_images(&json_both).unwrap(),
            vec![disk_img.clone()]
        );
        assert!(config_from_manifest(&home, &prepared.manifest).is_ok());

        // 3. `disk_image` without `disk_image_hash` fails in BOTH GC and restore (#1161).
        prepared.manifest.nodes[0].disk_image = Some(disk_img.clone());
        prepared.manifest.nodes[0].disk_image_hash = None;
        let json_img_only = serde_json::to_vec(&prepared.manifest).unwrap();
        assert!(extract_cluster_manifest_images(&json_img_only).is_err());
        assert!(config_from_manifest(&home, &prepared.manifest).is_err());

        // 4. `disk_image_hash` without `disk_image` fails in BOTH GC and restore (#1161).
        prepared.manifest.nodes[0].disk_image = None;
        prepared.manifest.nodes[0].disk_image_hash = Some(good_hash.clone());
        let json_hash_only = serde_json::to_vec(&prepared.manifest).unwrap();
        assert!(extract_cluster_manifest_images(&json_hash_only).is_err());
        assert!(config_from_manifest(&home, &prepared.manifest).is_err());

        // 5. Mutating the base image on disk causes restore to reject the manifest.
        prepared.manifest.nodes[0].disk_image = Some(disk_img.clone());
        prepared.manifest.nodes[0].disk_image_hash = Some(good_hash);
        fs::write(&disk_img, vec![0xA5u8; 4096]).unwrap();
        assert!(config_from_manifest(&home, &prepared.manifest).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod keyframe_file_tests {
    use super::*;
    use rewind_vmm::cluster::ClusterNodeKeyframe;
    use rewind_vmm::net::{NetSwitch, NetSwitchConfig};

    fn keyframe(carry: Option<Box<Coverage>>) -> ClusterKeyframe {
        ClusterKeyframe {
            cluster_step: 7,
            cluster_ns: 9,
            parent: None,
            switch: NetSwitch::new(NetSwitchConfig::default()).snapshot(),
            nodes: vec![ClusterNodeKeyframe {
                keyframe: None,
                idle: false,
                net_rx_pending: false,
                cluster_ns: 9,
                boot_cluster_ns: 0,
                local_base_ns: 0,
                boot_count: 2,
                step_base: 3,
                exited: false,
                paused: false,
                clock_drift_ppm: None,
                reset_switches_next: false,
                reset_io_next: false,
                disk: None,
                pending_rx: Vec::new(),
                pending_vsock_responses: Vec::new(),
                coverage_carry: carry,
            }],
            switch_config: None,
            node_schedules: Vec::new(),
            node_base_seeds: Vec::new(),
            dynamic_faults: Vec::new(),
        }
    }

    /// A node's coverage carried from earlier boots (including syscall
    /// coverage) survives v12 round-trip, and pre-v12 keyframes with non-empty
    /// legacy carries decode cleanly in both restore and GC.
    #[test]
    fn a_keyframe_file_keeps_the_coverage_carry() {
        let mut carry = Coverage::default();
        carry.edges.insert(0xa, vec![0, 0, 0, 5]);
        carry.syscalls.arch = rewind_vmm::coverage::SYSCALL_ARCH_X86_64;
        carry.syscalls.entries.insert(rewind_vmm::coverage::SyscallEntry {
            nr: 257,
            outcome: 2,
            kind: rewind_vmm::coverage::SC_KIND_BASE,
            val: 0,
        });
        let bytes = encode_keyframe(&keyframe(Some(Box::new(carry.clone())))).expect("encoding");
        let back = decode_keyframe(&bytes).expect("decoding");
        assert_eq!(back.nodes[0].coverage_carry.as_deref(), Some(&carry));
        assert_eq!(back.nodes[0].boot_count, 2);
        decode_keyframe_live_assets(&bytes).expect("gc accepts valid v12");

        // Legacy v7..v11 keyframes with a non-empty pre-syscall crash carry
        // decode without misreading trailing metadata as syscall coverage.
        let mut legacy = LegacyCoverageV11::default();
        legacy.edges.insert(0xa, vec![1, 2, 3]);
        let expected_legacy = Coverage::from(legacy.clone());
        let legacy_carries = vec![Some(Box::new(legacy))];
        let kf = keyframe(None);

        let mut v7 = CKF_MAGIC.to_vec();
        v7.extend_from_slice(&CKF_VERSION_V7.to_le_bytes());
        v7.extend_from_slice(&bincode::serialize(&kf).expect("v7 body"));
        v7.extend_from_slice(&bincode::serialize(&legacy_carries).expect("v7 carry"));
        let back_v7 = decode_keyframe(&v7).expect("decode legacy v7 carry");
        assert_eq!(back_v7.nodes[0].coverage_carry.as_deref(), Some(&expected_legacy));
        decode_keyframe_live_assets(&v7).expect("gc accepts legacy v7 carry");

        let mut v11 = CKF_MAGIC.to_vec();
        v11.extend_from_slice(&CKF_VERSION_V11.to_le_bytes());
        v11.extend_from_slice(&bincode::serialize(&kf).expect("v11 body"));
        v11.extend_from_slice(&bincode::serialize(&legacy_carries).expect("v11 carry"));
        v11.extend_from_slice(&bincode::serialize(&None::<String>).expect("v11 sc"));
        v11.extend_from_slice(&bincode::serialize(&extract_virtio_ext(&kf)).expect("v11 virtio"));
        v11.extend_from_slice(
            &bincode::serialize(&extract_branch_ext(&kf).expect("v11 branch")).expect("bincode"),
        );
        let back_v11 = decode_keyframe(&v11).expect("decode legacy v11 carry");
        assert_eq!(
            back_v11.nodes[0].coverage_carry.as_deref(),
            Some(&expected_legacy)
        );
        decode_keyframe_live_assets(&v11).expect("gc accepts legacy v11 carry");
    }

    /// A file written before coverage regions, version 4, is the keyframe's
    /// bincode alone, and still decodes, carrying nothing.
    #[test]
    fn a_keyframe_file_from_before_coverage_still_decodes() {
        let mut v4 = CKF_MAGIC.to_vec();
        v4.extend_from_slice(&4u32.to_le_bytes());
        v4.extend_from_slice(&bincode::serialize(&keyframe(None)).expect("encoding"));
        let back = decode_keyframe(&v4).expect("decoding a version 4 file");
        assert_eq!((back.cluster_step, back.nodes[0].step_base), (7, 3));
        assert_eq!(back.nodes[0].coverage_carry, None);
        decode_keyframe_live_assets(&v4).expect("gc accepts valid v4");
    }

    /// Finding #1421: v8 `.ckf` preserves the active branch's `NetSwitchConfig`
    /// (including nemesis, seed, jitter, and tagged-serde faults), v7 `.ckf`
    /// still decodes with `switch_config: None`, and invalid `switch_config`
    /// fails closed in both restore and GC.
    #[test]
    fn keyframe_file_roundtrips_and_validates_switch_config() {
        let mut kf = keyframe(None);
        let switch_cfg = NetSwitchConfig {
            node_count: 1,
            latency_ns: 2_000_000,
            jitter_ns: 250_000,
            seed: 0xfeed_face,
            fault_window: 100..900_000_000,
            faults: vec![ScheduledFault {
                at_ns: 500_000,
                at_step: None,
                kind: FaultKind::Heal,
            }],
            nemesis: Some(NemesisConfig {
                tick_ns: 10_000_000,
                partition_prob_ppm: 100_000,
                heal_prob_ppm: 200_000,
                crash_prob_ppm: 50_000,
                restart_prob_ppm: 300_000,
                max_crashed: 1,
                eligible_nodes: vec![0],
                ..NemesisConfig::default()
            }),
            buggify_enabled: true,
            ..NetSwitchConfig::default()
        };
        kf.switch_config = Some(switch_cfg.clone());
        let bytes = encode_keyframe(&kf).expect("encode v8");
        let back = decode_keyframe(&bytes).expect("decode v8");
        assert_eq!(back.switch_config.as_ref(), Some(&switch_cfg));
        decode_keyframe_live_assets(&bytes).expect("gc accepts valid v8");

        // Legacy v7 file without trailing switch_config still decodes cleanly.
        let mut v7 = CKF_MAGIC.to_vec();
        v7.extend_from_slice(&CKF_VERSION_V7.to_le_bytes());
        v7.extend_from_slice(&bincode::serialize(&keyframe(None)).expect("v7 body"));
        v7.extend_from_slice(&bincode::serialize(&vec![None::<Box<Coverage>>]).expect("v7 carries"));
        let back_v7 = decode_keyframe(&v7).expect("decode v7");
        assert!(back_v7.switch_config.is_none());
        decode_keyframe_live_assets(&v7).expect("gc accepts valid v7");

        // Legacy v8 file without trailing VirtIO extension still decodes cleanly.
        let mut v8 = CKF_MAGIC.to_vec();
        v8.extend_from_slice(&CKF_VERSION_V8.to_le_bytes());
        v8.extend_from_slice(&bincode::serialize(&keyframe(None)).expect("v8 body"));
        v8.extend_from_slice(&bincode::serialize(&vec![None::<Box<Coverage>>]).expect("v8 carries"));
        v8.extend_from_slice(&bincode::serialize(&None::<String>).expect("v8 switch_cfg"));
        let back_v8 = decode_keyframe(&v8).expect("decode v8");
        assert!(back_v8.switch.control.vsock_barriers().is_empty());
        decode_keyframe_live_assets(&v8).expect("gc accepts valid v8");

        // v10 preserves all 9 VirtIO devices (including blk/console/rng) and
        // legacy v9 files still decode cleanly alongside restore/GC rejection parity.
        let mut v10_kf = keyframe(None);
        let mut node_kf = rewind_vmm::snapshot::Keyframe::default();
        let virtio = rewind_vmm::virtio_mmio::VirtioDevicesSnapshot {
            fs: Some(rewind_vmm::virtio_fs::VirtioFs::new(0x4fc0_0000, 4 << 20)),
            blk: Some(rewind_vmm::virtio_blk::VirtioBlk::new(16 << 20).snapshot()),
            console: Some(rewind_vmm::virtio_console::VirtioConsole::new().snapshot()),
            rng: Some(rewind_vmm::virtio_rng::VirtioRng::new([3u8; 32]).snapshot()),
            ..Default::default()
        };
        node_kf.set_virtio_state(virtio);
        v10_kf.nodes[0].keyframe = Some(node_kf);
        let mut barriers = BTreeMap::new();
        barriers.insert((0usize, 7u64), "ready".to_string());
        v10_kf.switch.control.set_vsock_barriers(barriers.clone());
        let v10_bytes = encode_keyframe(&v10_kf).expect("encode v10");
        let back_v10 = decode_keyframe(&v10_bytes).expect("decode v10");
        let back_virtio = back_v10.nodes[0]
            .keyframe
            .as_ref()
            .expect("node kf")
            .virtio_state();
        assert!(back_virtio.blk.is_some());
        assert!(back_virtio.console.is_some());
        assert!(back_virtio.rng.is_some());
        decode_keyframe_live_assets(&v10_bytes).expect("gc accepts valid v10");

        // Legacy v9 file with 6-device ClusterVirtioExtensionV9 decodes cleanly.
        let mut v9_legacy = CKF_MAGIC.to_vec();
        v9_legacy.extend_from_slice(&CKF_VERSION_V9.to_le_bytes());
        v9_legacy.extend_from_slice(&bincode::serialize(&v10_kf).expect("v9 body"));
        v9_legacy.extend_from_slice(
            &bincode::serialize(&vec![None::<Box<Coverage>>]).expect("v9 carries"),
        );
        v9_legacy.extend_from_slice(&bincode::serialize(&None::<String>).expect("v9 switch_cfg"));
        let v9_ext = ClusterVirtioExtensionV9 {
            node_virtio: vec![Some(back_virtio.to_v1())],
            vsock_barriers: barriers.clone(),
            pending_vsock_responses: vec![Vec::new()],
        };
        v9_legacy.extend_from_slice(&bincode::serialize(&v9_ext).expect("v9 ext"));
        let back_v9 = decode_keyframe(&v9_legacy).expect("decode legacy v9");
        assert!(
            back_v9.nodes[0]
                .keyframe
                .as_ref()
                .expect("v9 kf")
                .virtio_state()
                .fs
                .is_some()
        );
        assert!(
            !back_v9.nodes[0]
                .keyframe
                .as_ref()
                .expect("v9 kf")
                .virtio_state()
                .has_v2_devices()
        );
        decode_keyframe_live_assets(&v9_legacy).expect("gc accepts valid legacy v9");

        // Corrupt v10 VirtIO console rx_queue (> MAX_RX_QUEUE_BYTES) is rejected by both restore and GC.
        let mut bad_v10 = CKF_MAGIC.to_vec();
        bad_v10.extend_from_slice(&CKF_VERSION_V10.to_le_bytes());
        bad_v10.extend_from_slice(&bincode::serialize(&v10_kf).expect("bad v10 body"));
        bad_v10.extend_from_slice(
            &bincode::serialize(&vec![None::<Box<Coverage>>]).expect("bad v10 carries"),
        );
        bad_v10.extend_from_slice(&bincode::serialize(&None::<String>).expect("bad v10 switch"));
        let mut bad_ext = extract_virtio_ext(&v10_kf);
        bad_ext.node_virtio[0]
            .as_mut()
            .unwrap()
            .console
            .as_mut()
            .unwrap()
            .rx_queue = vec![0u8; rewind_vmm::virtio_console::MAX_RX_QUEUE_BYTES + 1];
        bad_v10.extend_from_slice(&bincode::serialize(&bad_ext).expect("bad ext"));
        assert!(decode_keyframe(&bad_v10).is_err());
        assert!(decode_keyframe_live_assets(&bad_v10).is_err());

        // Legacy v10 file (without ClusterBranchExtension) decodes cleanly in restore and GC.
        let mut v10_legacy = CKF_MAGIC.to_vec();
        v10_legacy.extend_from_slice(&CKF_VERSION_V10.to_le_bytes());
        v10_legacy.extend_from_slice(&bincode::serialize(&v10_kf).expect("v10 body"));
        v10_legacy.extend_from_slice(
            &bincode::serialize(&vec![None::<Box<Coverage>>]).expect("v10 carries"),
        );
        v10_legacy.extend_from_slice(&bincode::serialize(&None::<String>).expect("v10 switch"));
        v10_legacy.extend_from_slice(
            &bincode::serialize(&extract_virtio_ext(&v10_kf)).expect("v10 virtio"),
        );
        let back_v10_legacy = decode_keyframe(&v10_legacy).expect("decode legacy v10");
        assert!(back_v10_legacy.node_schedules.is_empty());
        assert!(back_v10_legacy.node_base_seeds.is_empty());
        assert!(back_v10_legacy.dynamic_faults.is_empty());
        decode_keyframe_live_assets(&v10_legacy).expect("gc accepts valid legacy v10");

        // v11 preserves node_schedules, node_base_seeds, dynamic_faults, and ApplyBranch faults.
        let mut v11_kf = v10_kf.clone();
        let sched = rewind_trace::schedule::Schedule {
            seed: 99,
            window: 10..u64::MAX,
            ..Default::default()
        };
        v11_kf.node_schedules = vec![sched.clone()];
        v11_kf.node_base_seeds = vec![0xdead_beef];
        v11_kf.dynamic_faults = vec![(500_000, FaultKind::Heal)];
        let mut sc = NetSwitchConfig {
            node_count: 1,
            ..NetSwitchConfig::default()
        };
        sc.faults.push(ScheduledFault {
            at_ns: 100_000,
            at_step: Some(3),
            kind: FaultKind::ApplyBranch {
                branch: Box::new(rewind_vmm::net::BranchConfig {
                    seed: 42,
                    schedule: 7,
                    ..Default::default()
                }),
            },
        });
        v11_kf.switch_config = Some(sc);
        let v11_bytes = encode_keyframe(&v11_kf).expect("encode v11");
        let back_v11 = decode_keyframe(&v11_bytes).expect("decode v11");
        assert_eq!(back_v11.node_schedules, vec![sched]);
        assert_eq!(back_v11.node_base_seeds, vec![0xdead_beef]);
        assert_eq!(back_v11.dynamic_faults, vec![(500_000, FaultKind::Heal)]);
        decode_keyframe_live_assets(&v11_bytes).expect("gc accepts valid v11");

        // Restore-vs-GC rejection parity on malformed v11 branch extension and nested ApplyBranch.
        let mut trailing = v11_bytes.clone();
        trailing.push(0);
        assert!(decode_keyframe(&trailing).is_err());
        assert!(decode_keyframe_live_assets(&trailing).is_err());

        let truncated = &v11_bytes[..v11_bytes.len() - 1];
        assert!(decode_keyframe(truncated).is_err());
        assert!(decode_keyframe_live_assets(truncated).is_err());

        let mut bad_branch_v11 = CKF_MAGIC.to_vec();
        bad_branch_v11.extend_from_slice(&CKF_VERSION_V11.to_le_bytes());
        bad_branch_v11.extend_from_slice(&bincode::serialize(&v11_kf).expect("body"));
        bad_branch_v11.extend_from_slice(
            &bincode::serialize(&vec![None::<Box<Coverage>>]).expect("carries"),
        );
        bad_branch_v11.extend_from_slice(&bincode::serialize(&None::<String>).expect("sc"));
        bad_branch_v11.extend_from_slice(
            &bincode::serialize(&extract_virtio_ext(&v11_kf)).expect("virtio"),
        );
        let mismatched = ClusterBranchExtension {
            node_schedules: vec![rewind_trace::schedule::Schedule::default(); 2],
            node_base_seeds: vec![1],
            dynamic_faults_json: "[]".into(),
        };
        bad_branch_v11.extend_from_slice(&bincode::serialize(&mismatched).expect("mismatched"));
        assert!(decode_keyframe(&bad_branch_v11).is_err());
        assert!(decode_keyframe_live_assets(&bad_branch_v11).is_err());

        // Legacy v11 file (without ClusterNestedStateExtension) decodes cleanly in restore and GC.
        let mut v11_legacy = CKF_MAGIC.to_vec();
        v11_legacy.extend_from_slice(&CKF_VERSION_V11.to_le_bytes());
        v11_legacy.extend_from_slice(&bincode::serialize(&v11_kf).expect("v11 body"));
        v11_legacy.extend_from_slice(
            &bincode::serialize(&vec![None::<Box<Coverage>>]).expect("v11 carries"),
        );
        v11_legacy.extend_from_slice(&bincode::serialize(&None::<String>).expect("v11 sc"));
        v11_legacy.extend_from_slice(
            &bincode::serialize(&extract_virtio_ext(&v11_kf)).expect("v11 virtio"),
        );
        v11_legacy.extend_from_slice(
            &bincode::serialize(&extract_branch_ext(&v11_kf).expect("v11 branch"))
                .expect("v11 branch enc"),
        );
        let back_v11_legacy = decode_keyframe(&v11_legacy).expect("decode legacy v11");
        assert!(
            back_v11_legacy.nodes[0]
                .keyframe
                .as_ref()
                .unwrap()
                .nested_state()
                .is_none()
        );
        decode_keyframe_live_assets(&v11_legacy).expect("gc accepts valid legacy v11");

        // Legacy v12 file (with syscall Coverage carry, without
        // ClusterNestedStateExtension) decodes cleanly in restore and GC.
        let mut v12_carry = Coverage::default();
        v12_carry.syscalls.arch = rewind_vmm::coverage::SYSCALL_ARCH_X86_64;
        v12_carry
            .syscalls
            .entries
            .insert(rewind_vmm::coverage::SyscallEntry {
                nr: 257,
                outcome: 2,
                kind: rewind_vmm::coverage::SC_KIND_BASE,
                val: 0,
            });
        let mut v12_legacy = CKF_MAGIC.to_vec();
        v12_legacy.extend_from_slice(&CKF_VERSION_V12.to_le_bytes());
        v12_legacy.extend_from_slice(&bincode::serialize(&v11_kf).expect("v12 body"));
        v12_legacy.extend_from_slice(
            &bincode::serialize(&vec![Some(Box::new(v12_carry.clone()))]).expect("v12 carries"),
        );
        v12_legacy.extend_from_slice(&bincode::serialize(&None::<String>).expect("v12 sc"));
        v12_legacy.extend_from_slice(
            &bincode::serialize(&extract_virtio_ext(&v11_kf)).expect("v12 virtio"),
        );
        v12_legacy.extend_from_slice(
            &bincode::serialize(&extract_branch_ext(&v11_kf).expect("v12 branch"))
                .expect("v12 branch enc"),
        );
        let back_v12_legacy = decode_keyframe(&v12_legacy).expect("decode legacy v12");
        assert_eq!(
            back_v12_legacy.nodes[0].coverage_carry.as_deref(),
            Some(&v12_carry)
        );
        assert!(
            back_v12_legacy.nodes[0]
                .keyframe
                .as_ref()
                .unwrap()
                .nested_state()
                .is_none()
        );
        decode_keyframe_live_assets(&v12_legacy).expect("gc accepts valid legacy v12");

        // v13 round-trips valid x86 nested KVM state and rejects malformed payloads in restore and GC.
        let mut svm_blob = vec![0u8; rewind_vmm::X86_NESTED_STATE_HDR_LEN];
        let svm_len = svm_blob.len() as u32;
        svm_blob[2..4].copy_from_slice(&1u16.to_le_bytes()); // KVM_STATE_NESTED_FORMAT_SVM
        svm_blob[4..8].copy_from_slice(&svm_len.to_le_bytes());
        let mut v13_kf = v11_kf.clone();
        v13_kf.nodes[0]
            .keyframe
            .as_mut()
            .unwrap()
            .set_nested_state(Some(svm_blob.clone()));
        let v13_bytes = encode_keyframe(&v13_kf).expect("encode v13");
        let back_v13 = decode_keyframe(&v13_bytes).expect("decode v13");
        assert_eq!(
            back_v13.nodes[0]
                .keyframe
                .as_ref()
                .unwrap()
                .nested_state(),
            Some(svm_blob.as_slice())
        );
        decode_keyframe_live_assets(&v13_bytes).expect("gc accepts valid v13");

        // Corrupt nested_state payloads fail both restore and GC: header size
        // mismatch, SVM > 4224, intermediate length, unknown flags, GUEST_MODE
        // without vmcb12/vmcs12, and cross-vendor flag bits.
        let bad_blobs: Vec<(&str, Vec<u8>)> = vec![
            (
                "header size mismatch",
                {
                    let mut b = svm_blob.clone();
                    b[4..8].copy_from_slice(&999u32.to_le_bytes());
                    b
                },
            ),
            (
                "svm oversize 8320",
                {
                    let mut b = vec![0u8; rewind_vmm::X86_NESTED_STATE_MAX_LEN];
                    let len = b.len() as u32;
                    b[0..2].copy_from_slice(&0x0001u16.to_le_bytes());
                    b[2..4].copy_from_slice(&1u16.to_le_bytes());
                    b[4..8].copy_from_slice(&len.to_le_bytes());
                    b
                },
            ),
            (
                "intermediate vmx length",
                {
                    let mut b = vec![0u8; 256];
                    b[2..4].copy_from_slice(&0u16.to_le_bytes());
                    b[4..8].copy_from_slice(&256u32.to_le_bytes());
                    b
                },
            ),
            (
                "unknown flag bit",
                {
                    let mut b = svm_blob.clone();
                    b[0..2].copy_from_slice(&0x8000u16.to_le_bytes());
                    b
                },
            ),
            (
                "svm guest mode without vmcb12",
                {
                    let mut b = svm_blob.clone();
                    b[0..2].copy_from_slice(&0x0001u16.to_le_bytes());
                    b
                },
            ),
            (
                "vmx with svm gif flag",
                {
                    let mut b = vec![0u8; rewind_vmm::X86_NESTED_STATE_HDR_LEN];
                    let len = b.len() as u32;
                    b[0..2].copy_from_slice(&0x0100u16.to_le_bytes());
                    b[2..4].copy_from_slice(&0u16.to_le_bytes());
                    b[4..8].copy_from_slice(&len.to_le_bytes());
                    b
                },
            ),
        ];
        for (label, bad_ns) in bad_blobs {
            let mut bad_v12_kf = v11_kf.clone();
            bad_v12_kf.nodes[0]
                .keyframe
                .as_mut()
                .unwrap()
                .set_nested_state(Some(bad_ns));
            let bad_v12_bytes = encode_keyframe(&bad_v12_kf).expect("encode bad v12");
            assert!(
                decode_keyframe(&bad_v12_bytes).is_err(),
                "restore must reject {label}"
            );
            assert!(
                decode_keyframe_live_assets(&bad_v12_bytes).is_err(),
                "gc must reject {label}"
            );
        }

        let mut nested_v11 = v11_kf.clone();
        nested_v11.dynamic_faults = vec![(
            100,
            FaultKind::ApplyBranch {
                branch: Box::new(rewind_vmm::net::BranchConfig::default()),
            },
        )];
        let nested_bytes = encode_keyframe(&nested_v11).expect("encode nested");
        assert!(decode_keyframe(&nested_bytes).is_err());
        assert!(decode_keyframe_live_assets(&nested_bytes).is_err());

        // v9_kf/v9_bytes alias kept for existing assertions below.
        let v9_kf = v10_kf;
        let v9_bytes = v10_bytes;
        let back_v9 = decode_keyframe(&v9_bytes).expect("decode v9");
        assert_eq!(back_v9.switch.control.vsock_barriers(), &barriers);
        assert_eq!(
            back_v9.nodes[0]
                .keyframe
                .as_ref()
                .unwrap()
                .virtio_state()
                .fs
                .as_ref()
                .map(|f| f.cov_addr()),
            Some(0x4fc0_0000)
        );
        decode_keyframe_live_assets(&v9_bytes).expect("gc accepts valid v9");

        let mut bad_barrier = v9_kf;
        let mut oob = BTreeMap::new();
        oob.insert((99usize, 1u64), "oob".to_string());
        bad_barrier.switch.control.set_vsock_barriers(oob);
        let bad_barrier_bytes = encode_keyframe(&bad_barrier).expect("encode bad barrier");
        assert!(decode_keyframe(&bad_barrier_bytes).is_err());
        assert!(decode_keyframe_live_assets(&bad_barrier_bytes).is_err());

        // Mismatched node_count in switch_config fails both restore and GC.
        let mut bad = kf.clone();
        bad.switch_config.as_mut().unwrap().node_count = 3;
        let bad_bytes = encode_keyframe(&bad).expect("encode bad");
        assert!(decode_keyframe(&bad_bytes).is_err());
        assert!(decode_keyframe_live_assets(&bad_bytes).is_err());

        // Out-of-range nemesis eligible_nodes fails both restore and GC.
        let mut bad_nem = kf;
        bad_nem
            .switch_config
            .as_mut()
            .unwrap()
            .nemesis
            .as_mut()
            .unwrap()
            .eligible_nodes = vec![5];
        let bad_nem_bytes = encode_keyframe(&bad_nem).expect("encode bad nem");
        assert!(decode_keyframe(&bad_nem_bytes).is_err());
        assert!(decode_keyframe_live_assets(&bad_nem_bytes).is_err());
    }

    /// Unshipped dev versions (5, 6), truncated, trailing-garbage, 1-byte
    /// corrupted, and node-count-mismatched keyframes are all rejected
    /// identically by restore and `rewind gc`.
    #[test]
    fn corrupt_and_unshipped_keyframes_fail_closed_in_restore_and_gc() {
        let mut carry = Coverage::default();
        carry.edges.insert(0xa, vec![1, 2, 3]);
        let good = encode_keyframe(&keyframe(Some(Box::new(carry)))).expect("encoding");

        // Unshipped v5 and v6 must be rejected fail-closed.
        for bad_ver in [5u32, 6u32] {
            let mut raw = CKF_MAGIC.to_vec();
            raw.extend_from_slice(&bad_ver.to_le_bytes());
            raw.extend_from_slice(&bincode::serialize(&keyframe(None)).expect("encoding"));
            raw.extend_from_slice(&bincode::serialize(&vec![None::<Box<Coverage>>]).expect("carries"));
            assert!(decode_keyframe(&raw).is_err(), "v{bad_ver} restore must fail");
            assert!(
                decode_keyframe_live_assets(&raw).is_err(),
                "v{bad_ver} gc must fail"
            );
        }

        // Trailing garbage byte on v7 must fail both restore and gc.
        let mut trailing = good.clone();
        trailing.push(0xaa);
        assert!(decode_keyframe(&trailing).is_err());
        assert!(decode_keyframe_live_assets(&trailing).is_err());

        // Truncated v7 must fail both restore and gc.
        let truncated = &good[..good.len() - 1];
        assert!(decode_keyframe(truncated).is_err());
        assert!(decode_keyframe_live_assets(truncated).is_err());

        // Corrupted v7 carries length (2 carries for 1 node) must fail both.
        let mut wrong_nodes = CKF_MAGIC.to_vec();
        wrong_nodes.extend_from_slice(&CKF_VERSION.to_le_bytes());
        wrong_nodes.extend_from_slice(&bincode::serialize(&keyframe(None)).expect("encoding"));
        wrong_nodes.extend_from_slice(
            &bincode::serialize(&vec![None::<Box<Coverage>>, None::<Box<Coverage>>])
                .expect("carries"),
        );
        assert!(decode_keyframe(&wrong_nodes).is_err());
        assert!(decode_keyframe_live_assets(&wrong_nodes).is_err());

        // 1-byte corruption in the header version fails both.
        let mut flipped = good.clone();
        flipped[CKF_MAGIC.len()] ^= 0x01;
        assert!(decode_keyframe(&flipped).is_err());
        assert!(decode_keyframe_live_assets(&flipped).is_err());
    }

    fn encode_v3_keyframe(ckf: &LegacyClusterKeyframeV3) -> Vec<u8> {
        let mut out = CKF_MAGIC.to_vec();
        out.extend_from_slice(&CKF_VERSION_V3.to_le_bytes());
        out.extend_from_slice(&bincode::serialize(ckf).expect("serialize v3 keyframe"));
        out
    }

    fn v3_keyframe_with_disk(disk: LegacyDiskSnapshotV3) -> LegacyClusterKeyframeV3 {
        LegacyClusterKeyframeV3 {
            cluster_step: 10,
            cluster_ns: 1000,
            parent: None,
            switch: NetSwitch::new(NetSwitchConfig::default()).snapshot(),
            nodes: vec![LegacyClusterNodeKeyframeV3 {
                keyframe: None,
                idle: false,
                net_rx_pending: false,
                cluster_ns: 1000,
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
        }
    }

    /// Legacy v3 inline disk invariants and v7 disk snapshot structural checks
    /// must be rejected identically by restore and `rewind gc` (#1356).
    #[test]
    fn v3_and_v7_disk_invariants_fail_closed_in_restore_and_gc() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-kf-disk-parity-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let mut store = Store::open(&tmp.join("pages")).unwrap();

        let cap = (2 * rewind_vmm::disk::BLOCK_SIZE) as u64; // 2 blocks = 16 sectors
        let base_disk = LegacyDiskSnapshotV3 {
            capacity_bytes: cap,
            committed: vec![(0, vec![0x11u8; rewind_vmm::disk::BLOCK_SIZE])],
            dirty: vec![(1, vec![0x22u8; rewind_vmm::disk::SECTOR_SIZE])],
            stats: LegacyDiskStatsV3 {
                capacity_bytes: cap,
                ..LegacyDiskStatsV3::default()
            },
            faults: rewind_vmm::disk::DiskFaultConfig::default(),
            rng_state: 0,
        };

        // Valid v3 keyframe decodes in both restore (with store) and GC.
        let valid_v3 = encode_v3_keyframe(&v3_keyframe_with_disk(base_disk.clone()));
        assert!(decode_keyframe_with_store(&valid_v3, &mut store).is_ok());
        assert!(decode_keyframe_live_assets(&valid_v3).is_ok());

        // Malformed v3 committed block length.
        let mut bad_committed_len = base_disk.clone();
        bad_committed_len.committed = vec![(0, vec![0u8; rewind_vmm::disk::BLOCK_SIZE - 1])];
        let raw = encode_v3_keyframe(&v3_keyframe_with_disk(bad_committed_len));
        assert!(decode_keyframe(&raw).is_err());
        assert!(decode_keyframe_with_store(&raw, &mut store).is_err());
        assert!(decode_keyframe_live_assets(&raw).is_err());

        // Out-of-bounds v3 committed block index (>= cap_blocks).
        let mut bad_committed_idx = base_disk.clone();
        bad_committed_idx.committed = vec![(2, vec![0u8; rewind_vmm::disk::BLOCK_SIZE])];
        let raw = encode_v3_keyframe(&v3_keyframe_with_disk(bad_committed_idx));
        assert!(decode_keyframe(&raw).is_err());
        assert!(decode_keyframe_with_store(&raw, &mut store).is_err());
        assert!(decode_keyframe_live_assets(&raw).is_err());

        // Duplicate v3 committed block index.
        let mut dup_committed = base_disk.clone();
        dup_committed.committed = vec![
            (0, vec![0u8; rewind_vmm::disk::BLOCK_SIZE]),
            (0, vec![0u8; rewind_vmm::disk::BLOCK_SIZE]),
        ];
        let raw = encode_v3_keyframe(&v3_keyframe_with_disk(dup_committed));
        assert!(decode_keyframe(&raw).is_err());
        assert!(decode_keyframe_with_store(&raw, &mut store).is_err());
        assert!(decode_keyframe_live_assets(&raw).is_err());

        // Malformed v3 dirty sector length.
        let mut bad_dirty_len = base_disk.clone();
        bad_dirty_len.dirty = vec![(0, vec![0u8; rewind_vmm::disk::SECTOR_SIZE - 1])];
        let raw = encode_v3_keyframe(&v3_keyframe_with_disk(bad_dirty_len));
        assert!(decode_keyframe(&raw).is_err());
        assert!(decode_keyframe_with_store(&raw, &mut store).is_err());
        assert!(decode_keyframe_live_assets(&raw).is_err());

        // Out-of-bounds v3 dirty sector index (>= cap_sectors).
        let mut bad_dirty_idx = base_disk.clone();
        bad_dirty_idx.dirty = vec![(16, vec![0u8; rewind_vmm::disk::SECTOR_SIZE])];
        let raw = encode_v3_keyframe(&v3_keyframe_with_disk(bad_dirty_idx));
        assert!(decode_keyframe(&raw).is_err());
        assert!(decode_keyframe_with_store(&raw, &mut store).is_err());
        assert!(decode_keyframe_live_assets(&raw).is_err());

        // Duplicate v3 dirty sector index (#1423).
        let mut dup_dirty = base_disk.clone();
        dup_dirty.dirty = vec![
            (1, vec![0x22u8; rewind_vmm::disk::SECTOR_SIZE]),
            (1, vec![0x99u8; rewind_vmm::disk::SECTOR_SIZE]),
        ];
        let raw = encode_v3_keyframe(&v3_keyframe_with_disk(dup_dirty));
        assert!(decode_keyframe(&raw).is_err());
        assert!(decode_keyframe_with_store(&raw, &mut store).is_err());
        assert!(decode_keyframe_live_assets(&raw).is_err());

        // V7 disk snapshot structural mismatches fail identically in restore and GC.
        let bad_v7_disks = [
            rewind_vmm::disk::DiskSnapshot {
                capacity_bytes: 1024 * 1024,
                base_image: Some(PathBuf::from("/tmp/base.img")),
                base_image_hash: None,
                committed_hashes: Vec::new(),
                dirty_hashes: Vec::new(),
                stats: rewind_vmm::disk::DiskStats::default(),
                faults: rewind_vmm::disk::DiskFaultConfig::default(),
                rng_state: 0,
            },
            rewind_vmm::disk::DiskSnapshot {
                capacity_bytes: 1024 * 1024,
                base_image: None,
                base_image_hash: None,
                committed_hashes: vec![(256, rewind_vmm::snapshot::ZERO_PAGE)],
                dirty_hashes: Vec::new(),
                stats: rewind_vmm::disk::DiskStats::default(),
                faults: rewind_vmm::disk::DiskFaultConfig::default(),
                rng_state: 0,
            },
            rewind_vmm::disk::DiskSnapshot {
                capacity_bytes: 1024 * 1024,
                base_image: None,
                base_image_hash: None,
                committed_hashes: vec![
                    (0, rewind_vmm::snapshot::ZERO_PAGE),
                    (0, rewind_vmm::snapshot::ZERO_PAGE),
                ],
                dirty_hashes: Vec::new(),
                stats: rewind_vmm::disk::DiskStats::default(),
                faults: rewind_vmm::disk::DiskFaultConfig::default(),
                rng_state: 0,
            },
            rewind_vmm::disk::DiskSnapshot {
                capacity_bytes: 1024 * 1024,
                base_image: None,
                base_image_hash: None,
                committed_hashes: Vec::new(),
                dirty_hashes: vec![(0, 0, rewind_vmm::snapshot::ZERO_PAGE)],
                stats: rewind_vmm::disk::DiskStats::default(),
                faults: rewind_vmm::disk::DiskFaultConfig::default(),
                rng_state: 0,
            },
        ];
        for bad_disk in bad_v7_disks {
            let mut kf = keyframe(None);
            kf.nodes[0].disk = Some(bad_disk);
            let raw = encode_keyframe(&kf).expect("encode bad v7");
            assert!(decode_keyframe(&raw).is_err());
            assert!(decode_keyframe_live_assets(&raw).is_err());
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn compute_cluster_id_distinguishes_coverage_and_preserves_legacy() {
        let dir = std::env::temp_dir().join(format!(
            "rewind-cov-id-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let home = Home::at(dir.join("home")).unwrap();
        let kernel = dir.join("Image");
        let initrd = dir.join("initrd");
        fs::write(&kernel, b"fake-kernel").unwrap();
        fs::write(&initrd, b"fake-initrd").unwrap();
        let guest = Guest {
            kernel,
            initrd,
            kernel_debug: None,
        };
        let spec_file: ClusterSpecFile = serde_json::from_str(
            r#"{
                "name": "cov-id-check",
                "nodes": [
                    { "name": "n1", "command": ["/bin/true"] }
                ]
            }"#,
        )
        .unwrap();
        let opts = ClusterRunOptions {
            epoch: Some(1_700_000_000),
            ..ClusterRunOptions::default()
        };
        let prepared = prepare_cluster(&home, &guest, &spec_file, &dir, "{}", &opts).unwrap();
        let mut legacy_nodes = prepared.manifest.nodes.clone();
        legacy_nodes[0].coverage = false;
        legacy_nodes[0].virtio_devices = false;
        legacy_nodes[0].virtio_devices_v2 = false;
        legacy_nodes[0].fast_cluster_exits = false;
        let mut cov_nodes = prepared.manifest.nodes.clone();
        cov_nodes[0].coverage = true;
        cov_nodes[0].virtio_devices = false;
        cov_nodes[0].virtio_devices_v2 = false;
        cov_nodes[0].fast_cluster_exits = false;
        let mut virtio_v1_nodes = prepared.manifest.nodes.clone();
        virtio_v1_nodes[0].coverage = true;
        virtio_v1_nodes[0].virtio_devices = true;
        virtio_v1_nodes[0].virtio_devices_v2 = false;
        virtio_v1_nodes[0].fast_cluster_exits = false;
        let mut virtio_nodes = prepared.manifest.nodes.clone();
        virtio_nodes[0].coverage = true;
        virtio_nodes[0].virtio_devices = true;
        virtio_nodes[0].virtio_devices_v2 = true;
        virtio_nodes[0].fast_cluster_exits = false;
        let mut fast_exits_nodes = virtio_nodes.clone();
        fast_exits_nodes[0].fast_cluster_exits = true;

        let id_legacy = compute_cluster_id(
            &legacy_nodes,
            &prepared.manifest.network_json,
            prepared.cluster_config.stop_when,
            prepared.manifest.max_virtual_ns,
            prepared.manifest.slice_ns,
        );
        let id_cov = compute_cluster_id(
            &cov_nodes,
            &prepared.manifest.network_json,
            prepared.cluster_config.stop_when,
            prepared.manifest.max_virtual_ns,
            prepared.manifest.slice_ns,
        );
        let id_virtio_v1 = compute_cluster_id(
            &virtio_v1_nodes,
            &prepared.manifest.network_json,
            prepared.cluster_config.stop_when,
            prepared.manifest.max_virtual_ns,
            prepared.manifest.slice_ns,
        );
        let id_virtio = compute_cluster_id(
            &virtio_nodes,
            &prepared.manifest.network_json,
            prepared.cluster_config.stop_when,
            prepared.manifest.max_virtual_ns,
            prepared.manifest.slice_ns,
        );
        let id_fast_exits = compute_cluster_id(
            &fast_exits_nodes,
            &prepared.manifest.network_json,
            prepared.cluster_config.stop_when,
            prepared.manifest.max_virtual_ns,
            prepared.manifest.slice_ns,
        );
        let mut nested_nodes = fast_exits_nodes.clone();
        nested_nodes[0].nested_kvm = true;
        let id_legacy_nested = compute_cluster_id(
            &nested_nodes,
            &prepared.manifest.network_json,
            prepared.cluster_config.stop_when,
            prepared.manifest.max_virtual_ns,
            prepared.manifest.slice_ns,
        );
        let mut x86_nested_nodes = nested_nodes.clone();
        x86_nested_nodes[0].x86_nested_kvm = true;
        let id_x86_nested = compute_cluster_id(
            &x86_nested_nodes,
            &prepared.manifest.network_json,
            prepared.cluster_config.stop_when,
            prepared.manifest.max_virtual_ns,
            prepared.manifest.slice_ns,
        );
        assert_ne!(id_legacy, id_cov, "coverage-enabled cluster must have distinct ID");
        assert_ne!(id_cov, id_virtio_v1, "virtio_devices cluster must have distinct ID");
        assert_ne!(
            id_virtio_v1, id_virtio,
            "virtio_devices_v2 cluster must have distinct ID"
        );
        assert_ne!(
            id_virtio, id_fast_exits,
            "fast_cluster_exits cluster must have distinct ID"
        );
        assert_ne!(
            id_fast_exits, id_legacy_nested,
            "nested_kvm cluster must have distinct ID"
        );
        assert_ne!(
            id_legacy_nested, id_x86_nested,
            "x86_nested_kvm discriminator must distinguish new x86 nested runs from legacy nested_kvm manifests"
        );
        // Legacy x86 manifest with nested_kvm=true and x86_nested_kvm=false must
        // keep cfg.nested_kvm=false on x86_64 so legacy recordings stay replayable.
        let legacy_cfg =
            node_machine_config(&home, &nested_nodes[0], None).expect("legacy nested config");
        #[cfg(target_arch = "x86_64")]
        assert!(!legacy_cfg.nested_kvm);
        #[cfg(not(target_arch = "x86_64"))]
        assert!(legacy_cfg.nested_kvm);
        let x86_cfg =
            node_machine_config(&home, &x86_nested_nodes[0], None).expect("x86 nested config");
        assert!(x86_cfg.nested_kvm);
        assert_eq!(id_fast_exits, prepared.id);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_prune_duration_parses_units_and_rejects_invalid() {
        assert_eq!(parse_prune_duration("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(
            parse_prune_duration("15m").unwrap(),
            Duration::from_secs(15 * 60)
        );
        assert_eq!(
            parse_prune_duration("24h").unwrap(),
            Duration::from_secs(24 * 3600)
        );
        assert_eq!(
            parse_prune_duration("7d").unwrap(),
            Duration::from_secs(7 * 86_400)
        );
        assert_eq!(
            parse_prune_duration("2w").unwrap(),
            Duration::from_secs(14 * 86_400)
        );
        assert_eq!(
            parse_prune_duration("1D12h").unwrap(),
            Duration::from_secs(36 * 3600)
        );
        for bad in ["", "0s", "0d", "7", "7x", "-5d", "abc"] {
            assert!(
                parse_prune_duration(bad).is_err(),
                "expected invalid duration for {bad:?}"
            );
        }
    }

    #[test]
    fn cluster_find_unreadable_and_remove_by_name_rejects_traversal() {
        let dir = std::env::temp_dir().join(format!(
            "rewind-unreadable-cluster-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let home = Home::at(dir.clone()).unwrap();

        let no_manifest = home.clusters().join("deadbeef00000001");
        let corrupt_manifest = home.clusters().join("deadcafe00000002");
        let staging = home.clusters().join(".staging");
        fs::create_dir_all(&no_manifest).unwrap();
        fs::create_dir_all(&corrupt_manifest).unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::write(corrupt_manifest.join(CLUSTER_MANIFEST), b"{corrupt").unwrap();

        assert_eq!(
            ClusterRun::find_unreadable(&home, "deadbeef").as_deref(),
            Some("deadbeef00000001")
        );
        assert_eq!(
            ClusterRun::find_unreadable(&home, "deadcafe00000002").as_deref(),
            Some("deadcafe00000002")
        );
        // Ambiguous prefix returns None.
        assert!(ClusterRun::find_unreadable(&home, "dead").is_none());
        // Never matches .staging or traversal paths.
        assert!(ClusterRun::find_unreadable(&home, ".staging").is_none());
        assert!(ClusterRun::find_unreadable(&home, "..").is_none());
        assert!(ClusterRun::find_unreadable(&home, "a/b").is_none());

        assert!(ClusterRun::remove_by_name(&home, ".staging").is_err());
        assert!(ClusterRun::remove_by_name(&home, "..").is_err());
        assert!(ClusterRun::remove_by_name(&home, "a/b").is_err());

        let resolved = ClusterRun::resolve_for_removal(&home, "deadbeef").unwrap();
        assert_eq!(resolved, "deadbeef00000001");
        ClusterRun::remove_by_name(&home, &resolved).unwrap();
        assert!(!no_manifest.exists());
        assert!(staging.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_clusters_filters_and_protects_newer_versions() {
        let dir = std::env::temp_dir().join(format!(
            "rewind-cluster-prune-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let home = Home::at(dir.clone()).unwrap();

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let write_valid = |id: &str, name: &str, created: u64, verdict: ClusterVerdict| {
            let cdir = home.clusters().join(id);
            fs::create_dir_all(&cdir).unwrap();
            let mut m = crate::cluster_session::test_cluster_manifest(&["n0"]);
            m.id = RunId::parse(id).unwrap();
            m.name = name.to_string();
            m.created = created;
            m.verdict = verdict;
            fs::write(cdir.join(CLUSTER_MANIFEST), serde_json::to_string(&m).unwrap()).unwrap();
            cdir
        };

        let recent_pass = write_valid("1000000000000001", "app", now - 60, ClusterVerdict::Passed);
        let mid_fail = write_valid(
            "1000000000000002",
            "app",
            now - 3 * 86_400,
            ClusterVerdict::Failed {
                reasons: vec!["boom".into()],
            },
        );
        let old_pass = write_valid(
            "1000000000000003",
            "app",
            now - 10 * 86_400,
            ClusterVerdict::Passed,
        );
        let other_old = write_valid(
            "1000000000000004",
            "other",
            now - 10 * 86_400,
            ClusterVerdict::Passed,
        );

        // Missing manifest (invalid).
        let no_manifest = home.clusters().join("2000000000000001");
        fs::create_dir_all(&no_manifest).unwrap();
        fs::write(no_manifest.join("network.bin"), b"partial").unwrap();

        // Legacy v2 .ckf (invalid).
        let legacy_v2 = write_valid(
            "2000000000000002",
            "legacy",
            now - 20 * 86_400,
            ClusterVerdict::Passed,
        );
        fs::create_dir_all(legacy_v2.join(CLUSTER_KEYFRAMES_DIR)).unwrap();
        let mut v2 = b"rwckeyf\0".to_vec();
        v2.extend_from_slice(&2u32.to_le_bytes());
        v2.extend_from_slice(&[0u8; 8]);
        fs::write(
            legacy_v2
                .join(CLUSTER_KEYFRAMES_DIR)
                .join("0000000000000001.ckf"),
            &v2,
        )
        .unwrap();

        // Newer v99 .ckf (must NEVER be deleted by --invalid!).
        let newer_ckf = write_valid(
            "3000000000000001",
            "future",
            now - 30,
            ClusterVerdict::Passed,
        );
        fs::create_dir_all(newer_ckf.join(CLUSTER_KEYFRAMES_DIR)).unwrap();
        let mut v99 = b"rwckeyf\0".to_vec();
        v99.extend_from_slice(&99u32.to_le_bytes());
        v99.extend_from_slice(&[0u8; 8]);
        fs::write(
            newer_ckf
                .join(CLUSTER_KEYFRAMES_DIR)
                .join("0000000000000001.ckf"),
            &v99,
        )
        .unwrap();

        // Newer v99 cluster.json manifest (must NEVER be deleted by --invalid!).
        let newer_manifest = home.clusters().join("3000000000000002");
        fs::create_dir_all(&newer_manifest).unwrap();
        let mut future_m = crate::cluster_session::test_cluster_manifest(&["n0"]);
        future_m.id = RunId::parse("3000000000000002").unwrap();
        future_m.version = 99;
        fs::write(
            newer_manifest.join(CLUSTER_MANIFEST),
            serde_json::to_string(&future_m).unwrap(),
        )
        .unwrap();

        // Empty filter is rejected.
        assert!(prune_clusters(&home, &ClusterPruneFilter::default(), true).is_err());
        // Combining --invalid and --keep is rejected.
        assert!(
            prune_clusters(
                &home,
                &ClusterPruneFilter {
                    invalid: true,
                    keep: Some(1),
                    ..Default::default()
                },
                true,
            )
            .is_err()
        );

        // Dry-run --invalid finds no_manifest and legacy_v2, protects both v99 clusters.
        let dry_inv = prune_clusters(
            &home,
            &ClusterPruneFilter {
                invalid: true,
                ..Default::default()
            },
            true,
        )
        .unwrap();
        let removed_ids: Vec<&str> = dry_inv.removed.iter().map(|r| r.id.as_str()).collect();
        let skipped_ids: Vec<&str> = dry_inv.skipped_newer.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(removed_ids, vec!["2000000000000001", "2000000000000002"]);
        assert_eq!(skipped_ids, vec!["3000000000000001", "3000000000000002"]);
        assert!(no_manifest.exists());
        assert!(legacy_v2.exists());

        // Actual --invalid removes only invalid clusters, keeps valid & newer clusters intact.
        let inv = prune_clusters(
            &home,
            &ClusterPruneFilter {
                invalid: true,
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(inv.removed.len(), 2);
        assert!(!no_manifest.exists());
        assert!(!legacy_v2.exists());
        assert!(newer_ckf.exists());
        assert!(newer_manifest.exists());
        assert!(recent_pass.exists());

        // Remove the newer fixtures manually so GC can run cleanly after retention pruning.
        fs::remove_dir_all(&newer_ckf).unwrap();
        fs::remove_dir_all(&newer_manifest).unwrap();

        // Combined --name app --keep 2 --older-than 5d:
        // app runs newest-first are [recent_pass (-60s), mid_fail (-3d), old_pass (-10d)].
        // keep=2 protects recent_pass and mid_fail; old_pass is >5d old -> removed.
        let pruned_app = prune_clusters(
            &home,
            &ClusterPruneFilter {
                name: Some("app".into()),
                keep: Some(2),
                older_than: Some(Duration::from_secs(5 * 86_400)),
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(
            pruned_app
                .removed
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec!["1000000000000003"]
        );
        assert!(recent_pass.exists());
        assert!(mid_fail.exists());
        assert!(!old_pass.exists());
        assert!(other_old.exists());

        // --verdict failed removes mid_fail only.
        let pruned_failed = prune_clusters(
            &home,
            &ClusterPruneFilter {
                verdict: Some(ClusterVerdictFilter::Failed),
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(
            pruned_failed
                .removed
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec!["1000000000000002"]
        );
        assert!(!mid_fail.exists());
        assert!(recent_pass.exists());
        assert!(other_old.exists());

        // After pruning invalid clusters, GC succeeds cleanly.
        crate::gc::collect(&home, crate::gc::Act::Remove).unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn newer_schema_manifest_surfaces_newer_version_and_survives_prune_invalid() {
        let dir = std::env::temp_dir().join(format!(
            "rewind-newer-schema-manifest-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let home = Home::at(dir.clone()).unwrap();

        // Future v4 manifest whose schema is completely incompatible with v1
        // (unknown verdict variant, renamed `nodes` -> `vms`, missing fields).
        let future_dir = home.clusters().join("4000000000000001");
        fs::create_dir_all(&future_dir).unwrap();
        let future_json = br#"{"version":4,"verdict":{"state":"timed_out"},"vms":[]}"#;
        fs::write(future_dir.join(CLUSTER_MANIFEST), future_json).unwrap();

        let open_err = ClusterRun::open(&future_dir).unwrap_err();
        assert!(
            is_newer_format_error(&open_err),
            "expected NewerFormatVersionError from ClusterRun::open, got: {open_err:#}"
        );
        let extract_err = extract_cluster_manifest_images(future_json).unwrap_err();
        assert!(
            is_newer_format_error(&extract_err),
            "expected NewerFormatVersionError from extract_cluster_manifest_images, got: {extract_err:#}"
        );

        let gc_err = crate::gc::collect(&home, crate::gc::Act::DryRun).unwrap_err();
        let gc_msg = format!("{gc_err:#}");
        assert!(
            gc_msg.contains("upgrade rewind"),
            "gc must recommend upgrading rewind on newer-schema manifest, got: {gc_msg}"
        );
        assert!(
            !gc_msg.contains("prune --invalid"),
            "gc must not suggest pruning newer-schema manifest, got: {gc_msg}"
        );

        let report = prune_clusters(
            &home,
            &ClusterPruneFilter {
                invalid: true,
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert!(report.removed.is_empty());
        assert_eq!(report.skipped_newer.len(), 1);
        assert_eq!(report.skipped_newer[0].id, "4000000000000001");
        assert!(future_dir.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_and_remove_protect_in_progress_recordings_and_active_readers() {
        let dir = std::env::temp_dir().join(format!(
            "rewind-cluster-lock-protect-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let home = Home::at(dir.clone()).unwrap();

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // 1. Simulate an in-progress `ClusterRun::record`: directory exists
        //    without `cluster.json`, protected by `lock_cluster_exclusive`.
        let recording_id = "5000000000000001";
        let recording_dir = home.clusters().join(recording_id);
        fs::create_dir_all(&recording_dir).unwrap();
        let rec_lock = crate::cluster_session::lock_cluster_exclusive(&home, recording_id).unwrap();

        let inv_report = prune_clusters(
            &home,
            &ClusterPruneFilter {
                invalid: true,
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert!(
            inv_report.removed.is_empty(),
            "prune --invalid must skip locked in-progress recording"
        );
        assert!(recording_dir.exists());
        assert!(
            ClusterRun::remove_by_name(&home, recording_id).is_err(),
            "remove_by_name must refuse while recording lock is held"
        );
        assert!(recording_dir.exists());
        drop(rec_lock);

        // 2. Two valid old clusters; hold `lock_cluster_read` on one of them.
        let write_old = |id: &str| {
            let cdir = home.clusters().join(id);
            fs::create_dir_all(&cdir).unwrap();
            let mut m = crate::cluster_session::test_cluster_manifest(&["n0"]);
            m.id = RunId::parse(id).unwrap();
            m.created = now - 10 * 86_400;
            fs::write(cdir.join(CLUSTER_MANIFEST), serde_json::to_string(&m).unwrap()).unwrap();
            cdir
        };
        let idle_id = "5000000000000002";
        let read_id = "5000000000000003";
        let idle_dir = write_old(idle_id);
        let read_dir = write_old(read_id);

        let read_lease = crate::cluster_session::lock_cluster_read(&home, read_id)
            .unwrap()
            .expect("read lease");

        // Transactional `remove_many`: refuses and removes NEITHER when any
        // target is actively being read.
        assert!(
            ClusterRun::remove_many(&home, &[idle_id.to_string(), read_id.to_string()]).is_err()
        );
        assert!(idle_dir.exists(), "remove_many must not partially delete");
        assert!(read_dir.exists());

        // `prune_clusters --older-than 1d` prunes the idle cluster and skips
        // the actively-read cluster.
        let age_report = prune_clusters(
            &home,
            &ClusterPruneFilter {
                older_than: Some(Duration::from_secs(86_400)),
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(
            age_report
                .removed
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec![idle_id]
        );
        assert!(!idle_dir.exists());
        assert!(read_dir.exists());

        // Once the read lease drops, removal succeeds cleanly.
        drop(read_lease);
        let removed = ClusterRun::remove_many(&home, &[read_id.to_string()]).unwrap();
        assert_eq!(removed, vec![read_id]);
        assert!(!read_dir.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compare_cluster_keyframe_catches_ram_disk_metadata_switch_and_reboot_diffs() {
        use rewind_vmm::cluster::ClusterNodeKeyframe;
        use rewind_vmm::disk::{DiskFaultConfig, DiskSnapshot, DiskStats};
        use rewind_vmm::net::{NetSwitch, NetSwitchConfig};
        use rewind_vmm::snapshot::Keyframe;

        let ram_pages = vec![64usize, 64usize];
        let names = vec!["n0".to_string(), "n1".to_string()];

        let make_node = |step: u64,
                         parent: Option<u64>,
                         boot_count: u32,
                         pages: Vec<(u32, [u8; 32])>,
                         disk_hash: Option<[u8; 32]>| {
            let mut kf = Keyframe::blank_for_test();
            kf.step = step;
            kf.parent = parent;
            kf.pages = pages;
            ClusterNodeKeyframe {
                keyframe: Some(kf),
                idle: false,
                net_rx_pending: false,
                cluster_ns: 1000,
                boot_cluster_ns: 0,
                local_base_ns: 0,
                boot_count,
                step_base: 0,
                exited: false,
                paused: false,
                clock_drift_ppm: None,
                reset_switches_next: false,
                reset_io_next: false,
                disk: disk_hash.map(|h| DiskSnapshot {
                    capacity_bytes: 4096,
                    base_image: None,
                    base_image_hash: None,
                    committed_hashes: vec![(0, h)],
                    dirty_hashes: Vec::new(),
                    stats: DiskStats::default(),
                    faults: DiskFaultConfig::default(),
                    rng_state: 42,
                }),
                pending_rx: Vec::new(),
                pending_vsock_responses: Vec::new(),
                coverage_carry: None,
            }
        };

        let switch_state = NetSwitch::new(NetSwitchConfig::default()).snapshot();
        let h_a = [0xaa; 32];
        let h_b = [0xbb; 32];
        let h_c = [0xcc; 32];

        // 1. Identical base + delta chain across both nodes passes cleanly.
        let rec_kf0 = ClusterKeyframe {
            cluster_step: 10,
            cluster_ns: 500_000,
            parent: None,
            switch: switch_state.clone(),
            nodes: vec![
                make_node(5, None, 1, vec![(1, h_a), (2, h_b)], Some(h_a)),
                make_node(3, None, 1, vec![(4, h_b)], None),
            ],
            switch_config: None,
            node_schedules: Vec::new(),
            node_base_seeds: Vec::new(),
            dynamic_faults: Vec::new(),
        };
        let rec_kf1 = ClusterKeyframe {
            cluster_step: 20,
            cluster_ns: 1_000_000,
            parent: Some(10),
            switch: switch_state.clone(),
            nodes: vec![
                make_node(12, Some(5), 1, vec![(2, h_c)], Some(h_b)),
                // Node 1 rebooted (boot_count=2) with a fresh full keyframe.
                make_node(1, None, 2, vec![(7, h_a)], None),
            ],
            switch_config: None,
            node_schedules: Vec::new(),
            node_base_seeds: Vec::new(),
            dynamic_faults: Vec::new(),
        };

        let mut rec_mem = vec![crate::keyframes::Memory::new(64), crate::keyframes::Memory::new(64)];
        let mut act_mem = vec![crate::keyframes::Memory::new(64), crate::keyframes::Memory::new(64)];
        let mut rec_boots = vec![0u32; 2];
        let mut act_boots = vec![0u32; 2];

        apply_cluster_keyframe_memory(&mut rec_mem, &mut rec_boots, &ram_pages, &rec_kf0).unwrap();
        apply_cluster_keyframe_memory(&mut act_mem, &mut act_boots, &ram_pages, &rec_kf0).unwrap();
        assert_eq!(
            compare_cluster_keyframe(&names, &rec_kf0, &rec_kf0, &rec_mem, &act_mem).unwrap(),
            None
        );

        apply_cluster_keyframe_memory(&mut rec_mem, &mut rec_boots, &ram_pages, &rec_kf1).unwrap();
        apply_cluster_keyframe_memory(&mut act_mem, &mut act_boots, &ram_pages, &rec_kf1).unwrap();
        assert_eq!(
            compare_cluster_keyframe(&names, &rec_kf1, &rec_kf1, &rec_mem, &act_mem).unwrap(),
            None
        );

        // 2. Negative control: 1-page RAM hash difference on node 0 must fail.
        let mut bad_ram_mem = vec![crate::keyframes::Memory::new(64), crate::keyframes::Memory::new(64)];
        let mut bad_ram_boots = vec![0u32; 2];
        let mut bad_ram_kf = rec_kf1.clone();
        bad_ram_kf.nodes[0].keyframe.as_mut().unwrap().pages = vec![(2, h_a)];
        apply_cluster_keyframe_memory(&mut bad_ram_mem, &mut bad_ram_boots, &ram_pages, &rec_kf0)
            .unwrap();
        apply_cluster_keyframe_memory(
            &mut bad_ram_mem,
            &mut bad_ram_boots,
            &ram_pages,
            &bad_ram_kf,
        )
        .unwrap();
        let ram_diff =
            compare_cluster_keyframe(&names, &rec_kf1, &bad_ram_kf, &rec_mem, &bad_ram_mem)
                .unwrap()
                .expect("RAM diff must be detected");
        assert!(ram_diff.contains("node n0 guest RAM differs"), "{ram_diff}");

        // 3. Negative control: virtual disk block hash difference on node 0 must fail.
        let mut bad_disk_kf = rec_kf1.clone();
        bad_disk_kf.nodes[0].disk.as_mut().unwrap().committed_hashes = vec![(0, h_c)];
        let disk_diff =
            compare_cluster_keyframe(&names, &rec_kf1, &bad_disk_kf, &rec_mem, &act_mem)
                .unwrap()
                .expect("disk diff must be detected");
        assert!(
            disk_diff.contains("node n0 virtual disk snapshot differs"),
            "{disk_diff}"
        );

        // 4. Negative control: live vs crashed node mismatch must fail.
        let mut bad_crashed_kf = rec_kf1.clone();
        bad_crashed_kf.nodes[1].keyframe = None;
        let crash_diff =
            compare_cluster_keyframe(&names, &rec_kf1, &bad_crashed_kf, &rec_mem, &act_mem)
                .unwrap()
                .expect("crashed mismatch must be detected");
        assert!(crash_diff.contains("crashed in replay"), "{crash_diff}");

        // 5. Negative control: node VM step difference must fail.
        let mut bad_step_kf = rec_kf1.clone();
        bad_step_kf.nodes[0].keyframe.as_mut().unwrap().step = 13;
        let step_diff =
            compare_cluster_keyframe(&names, &rec_kf1, &bad_step_kf, &rec_mem, &act_mem)
                .unwrap()
                .expect("VM step diff must be detected");
        assert!(step_diff.contains("node n0 VM step differs"), "{step_diff}");

        // 6. Negative control: node metadata (paused) difference must fail.
        let mut bad_meta_kf = rec_kf1.clone();
        bad_meta_kf.nodes[1].paused = true;
        let meta_diff =
            compare_cluster_keyframe(&names, &rec_kf1, &bad_meta_kf, &rec_mem, &act_mem)
                .unwrap()
                .expect("metadata diff must be detected");
        assert!(meta_diff.contains("node n1 metadata differs"), "{meta_diff}");

        // 7. Negative control: switch state difference must fail.
        let mut bad_switch_kf = rec_kf1.clone();
        bad_switch_kf.switch.crashed.insert(0);
        let sw_diff =
            compare_cluster_keyframe(&names, &rec_kf1, &bad_switch_kf, &rec_mem, &act_mem)
                .unwrap()
                .expect("switch diff must be detected");
        assert!(sw_diff.contains("virtual switch state differs"), "{sw_diff}");

        // 8. Negative control: coordinate mismatch must fail.
        let mut bad_coord_kf = rec_kf1.clone();
        bad_coord_kf.cluster_step += 1;
        let coord_diff =
            compare_cluster_keyframe(&names, &rec_kf1, &bad_coord_kf, &rec_mem, &act_mem)
                .unwrap()
                .expect("coordinate diff must be detected");
        assert!(coord_diff.contains("coordinate mismatch"), "{coord_diff}");
    }
}
