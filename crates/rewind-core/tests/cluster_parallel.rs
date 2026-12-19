//! Integration tests for conservative parallel discrete-event execution in
//! Rewind VM's multi-node cluster coordinator.
//!
//! Tests require `/dev/kvm` and `REWIND_KERNEL`/`REWIND_INITRD` (skipped
//! cleanly when absent so `cargo test --workspace` still succeeds on hosts
//! without KVM or guest artifacts).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rewind_core::cluster::{
    ClusterRun, ClusterRunOptions, prepare_cluster,
};
use rewind_core::cluster_session::ClusterSession;
use rewind_core::run::{CompareMachine, Keyframes};
use rewind_core::{Guest, Home, pmu};
use rewind_trace::cluster::{
    CLUSTER_NODES_DIR, ClusterSpecFile, FaultSpecFile, NetworkSpecFile, NodeSpecFile,
};
use rewind_vmm::cluster::{Cluster, ClusterObserver, ClusterStop};
use rewind_vmm::net::NetEvent;
use rewind_vmm::{ClockSource, CpuModel, DirtyLog};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempHome {
    dir: PathBuf,
    home: Home,
}

impl TempHome {
    fn new(tag: &str) -> Self {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rewind-cluster-parallel-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let home = Home::at(dir.clone()).expect("creating temp home");
        TempHome { dir, home }
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn require_kvm_and_guest() -> Option<(Guest, CpuModel)> {
    let Ok(kvm) = rewind_vmm::kvm::open() else {
        eprintln!("skipped: /dev/kvm unavailable");
        return None;
    };
    let Ok(guest) = Guest::from_env() else {
        eprintln!("skipped: REWIND_KERNEL / REWIND_INITRD not set");
        return None;
    };
    let cpu = rewind_vmm::cpu::default_model(&kvm).expect("default cpu model");
    Some((guest, cpu))
}

fn node_spec(name: &str, ip: &str, role: &str, cmd: &str, skew_ms: i64, drift_ppm: i32) -> NodeSpecFile {
    NodeSpecFile {
        name: name.into(),
        ip: Some(ip.into()),
        root: None,
        packages: Vec::new(),
        cwd: None,
        command: vec!["/bin/sh".into(), "-c".into(), cmd.into()],
        env: Vec::new(),
        uid: None,
        gid: None,
        mem_mib: Some(128),
        cores: Some(1),
        clock_skew_ms: skew_ms,
        clock_drift_ppm: drift_ppm,
        role: Some(role.into()),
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
    }
}

fn three_node_tcp_spec(faults: Vec<FaultSpecFile>, latency_us: u64) -> ClusterSpecFile {
    ClusterSpecFile {
        name: "parallel-tcp-test".into(),
        mem_mib: Some(128),
        cores: Some(1),
        stop_when: Some("driver".into()),
        max_virtual_ms: Some(10_000),
        slice_us: None,
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: None,
            latency_us: Some(latency_us),
            jitter_ms: None,
            jitter_us: Some(200),
            drop_ppm: Some(50_000),
            duplicate_ppm: Some(50_000),
            links: Vec::new(),
        },
        faults,
        nemesis: None,
        nodes: vec![
            node_spec(
                "s1",
                "10.0.0.1",
                "service",
                "echo READY_S1; while true; do /rewind/tools/bin/nc -l -p 7000 -e /bin/sh -c 'echo ok-s1'; done",
                0,
                0,
            ),
            node_spec(
                "s2",
                "10.0.0.2",
                "service",
                "echo READY_S2; while true; do /rewind/tools/bin/nc -l -p 7000 -e /bin/sh -c 'echo ok-s2'; done",
                15,
                2_000,
            ),
            node_spec(
                "cli",
                "10.0.0.10",
                "driver",
                "set -e; sleep 0.15; \
                 echo R1=$(/rewind/tools/bin/nc -w 1 s1 7000 2>/dev/null || echo blocked); \
                 echo R2=$(/rewind/tools/bin/nc -w 1 s2 7000 2>/dev/null || echo blocked); \
                 sleep 0.25; \
                 echo R3=$(/rewind/tools/bin/nc -w 1 s1 7000 2>/dev/null || echo blocked); \
                 echo R4=$(/rewind/tools/bin/nc -w 1 s2 7000 2>/dev/null || echo blocked); \
                 echo DONE",
                -10,
                -2_000,
            ),
        ],
    }
}

fn assert_runs_bit_for_bit_equal(a: &ClusterRun, b: &ClusterRun) {
    assert_eq!(a.manifest.verdict, b.manifest.verdict, "verdict mismatch");
    assert_eq!(
        a.manifest.trace_hash, b.manifest.trace_hash,
        "combined trace_hash mismatch"
    );
    let oa = a.manifest.outcome.as_ref().expect("outcome a");
    let ob = b.manifest.outcome.as_ref().expect("outcome b");
    assert_eq!(oa.stop, ob.stop);
    assert_eq!(oa.cluster_ns, ob.cluster_ns);
    assert_eq!(oa.cluster_step, ob.cluster_step);
    assert_eq!(oa.tx_frames, ob.tx_frames);
    assert_eq!(oa.delivered_frames, ob.delivered_frames);
    assert_eq!(oa.dropped_frames, ob.dropped_frames);
    assert_eq!(oa.duplicated_frames, ob.duplicated_frames);
    assert_eq!(oa.nodes, ob.nodes);
    assert_eq!(
        a.net_events().expect("net events a"),
        b.net_events().expect("net events b"),
        "network.jsonl diverged"
    );
    for n in &a.manifest.nodes {
        let ta = fs::read(
            a.dir
                .join(CLUSTER_NODES_DIR)
                .join(&n.name)
                .join(rewind_trace::manifest::TRACE),
        )
        .expect("trace a");
        let tb = fs::read(
            b.dir
                .join(CLUSTER_NODES_DIR)
                .join(&n.name)
                .join(rewind_trace::manifest::TRACE),
        )
        .expect("trace b");
        assert_eq!(ta, tb, "trace.bin diverged for node {}", n.name);
    }
}

#[test]
fn parallel_vs_sequential_bit_for_bit_equivalence() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };

    let tmp_check = TempHome::new("pmu-check");
    let mut clocks = vec![ClockSource::Exits];
    if let Ok(vendor) = pmu::Vendor::detect()
        && let Some(ev) = vendor.event()
        && pmu::counter_usable_this_boot(&tmp_check.home, &guest, &vendor).unwrap_or(false)
    {
        clocks.push(ClockSource::Branches(ev));
    }

    let spec = three_node_tcp_spec(Vec::new(), 2_000);
    let spec_src = serde_json::to_string(&spec).unwrap();

    for clock in clocks {
        let tmp_seq = TempHome::new("eq-seq");
        let tmp_par = TempHome::new("eq-par");
        let opts = ClusterRunOptions {
            seed: 42,
            schedule: 7,
            epoch: Some(1_700_000_000),
            cpu,
            clock,
            keyframes: Keyframes::Take,
            ..ClusterRunOptions::default()
        };

        let mut prep_seq =
            prepare_cluster(&tmp_seq.home, &guest, &spec, PathBuf::from(".").as_path(), &spec_src, &opts)
                .expect("prepare seq");
        prep_seq.cluster_config.parallel = false;
        let run_seq = ClusterRun::record(&tmp_seq.home, &prep_seq, Keyframes::Take, false, None)
            .expect("record seq");

        let mut prep_par =
            prepare_cluster(&tmp_par.home, &guest, &spec, PathBuf::from(".").as_path(), &spec_src, &opts)
                .expect("prepare par");
        prep_par.cluster_config.parallel = true;
        let run_par = ClusterRun::record(&tmp_par.home, &prep_par, Keyframes::Take, false, None)
            .expect("record par");

        assert!(
            run_par.manifest.verdict.passed(),
            "expected passing run under {clock:?}, got {:?}",
            run_par.manifest.verdict
        );
        assert_runs_bit_for_bit_equal(&run_seq, &run_par);

        // Standalone replay must match bit-for-bit across both Every and Last.
        let replayed = run_par
            .replay(&tmp_par.home, CompareMachine::Every)
            .expect("replay par every");
        assert!(
            replayed.identical,
            "replay diverged under {clock:?}: nodes={:?} net={:?} machine={:?}",
            replayed.node_diffs, replayed.net_diff, replayed.machine_diff
        );
        assert!(replayed.net_events > 0);
        assert!(replayed.keyframes_compared >= 1);

        let replayed_last = run_par
            .replay(&tmp_par.home, CompareMachine::Last)
            .expect("replay par last");
        assert!(
            replayed_last.identical,
            "replay(Last) diverged under {clock:?}: nodes={:?} net={:?} machine={:?}",
            replayed_last.node_diffs, replayed_last.net_diff, replayed_last.machine_diff
        );
        assert_eq!(replayed_last.keyframes_compared, 1);

        // Negative control: corrupt 1 guest RAM page hash in the final recorded
        // `.ckf` file and verify both CompareMachine::Every and CompareMachine::Last
        // catch the divergence rather than silently passing.
        let kf_dir = run_par.dir.join("keyframes");
        let mut ckf_files: Vec<PathBuf> = fs::read_dir(&kf_dir)
            .expect("read keyframes dir")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "ckf"))
            .collect();
        ckf_files.sort();
        let last_ckf_path = ckf_files.pop().expect("at least one .ckf");
        let orig_bytes = fs::read(&last_ckf_path).expect("read .ckf");
        let mut mutated = rewind_core::cluster::decode_keyframe(&orig_bytes).expect("decode .ckf");
        let target_kf = mutated
            .nodes
            .iter_mut()
            .find_map(|n| n.keyframe.as_mut())
            .expect("at least one live node keyframe");
        if let Some((_, hash)) = target_kf.pages.first_mut() {
            hash[0] ^= 0xff;
        } else {
            target_kf.pages.push((0, [0xfe; 32]));
        }
        fs::write(
            &last_ckf_path,
            rewind_core::cluster::encode_keyframe(&mutated).expect("encode mutated .ckf"),
        )
        .expect("write mutated .ckf");

        let neg_every = run_par
            .replay(&tmp_par.home, CompareMachine::Every)
            .expect("negative-control replay every");
        assert!(
            !neg_every.identical,
            "CompareMachine::Every must fail when a node RAM page hash is mutated"
        );
        assert!(
            neg_every
                .machine_diff
                .as_deref()
                .is_some_and(|d| d.contains("guest RAM differs")),
            "expected guest RAM diff under Every, got {:?}",
            neg_every.machine_diff
        );

        let neg_last = run_par
            .replay(&tmp_par.home, CompareMachine::Last)
            .expect("negative-control replay last");
        assert!(
            !neg_last.identical,
            "CompareMachine::Last must fail when a node RAM page hash is mutated"
        );
        assert!(
            neg_last
                .machine_diff
                .as_deref()
                .is_some_and(|d| d.contains("guest RAM differs")),
            "expected guest RAM diff under Last, got {:?}",
            neg_last.machine_diff
        );
        fs::write(&last_ckf_path, &orig_bytes).expect("restore .ckf");
    }
}

#[test]
fn partitioned_node_decoupling_and_heal_equivalence() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };

    // Short link latency (100 µs) + scripted partition from 50ms to 300ms so
    // partitioned nodes decouple by up to the unconstrained window (5 ms) and
    // cleanly re-synchronize at the 300ms heal barrier.
    let faults = vec![
        FaultSpecFile {
            at_ms: 50,
            kind: "partition".into(),
            groups: vec![vec!["s1".into(), "cli".into()], vec!["s2".into()]],
            blocked: Vec::new(),
            node: None,
        },
        FaultSpecFile {
            at_ms: 300,
            kind: "heal".into(),
            groups: Vec::new(),
            blocked: Vec::new(),
            node: None,
        },
    ];
    let spec = three_node_tcp_spec(faults, 100);
    let spec_src = serde_json::to_string(&spec).unwrap();

    let tmp_seq = TempHome::new("part-seq");
    let tmp_par = TempHome::new("part-par");
    let opts = ClusterRunOptions {
        seed: 11,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Take,
        ..ClusterRunOptions::default()
    };

    let mut prep_seq =
        prepare_cluster(&tmp_seq.home, &guest, &spec, PathBuf::from(".").as_path(), &spec_src, &opts)
            .expect("prepare seq");
    prep_seq.cluster_config.parallel = false;
    let run_seq = ClusterRun::record(&tmp_seq.home, &prep_seq, Keyframes::Take, false, None)
        .expect("record seq");

    let mut prep_par =
        prepare_cluster(&tmp_par.home, &guest, &spec, PathBuf::from(".").as_path(), &spec_src, &opts)
            .expect("prepare par");
    prep_par.cluster_config.parallel = true;
    let run_par = ClusterRun::record(&tmp_par.home, &prep_par, Keyframes::Take, false, None)
        .expect("record par");

    assert!(run_par.manifest.verdict.passed());
    assert_runs_bit_for_bit_equal(&run_seq, &run_par);

    let net = run_par.net_events().expect("net events");
    assert!(
        net.iter().any(|e| matches!(e, NetEvent::Partition { .. })),
        "expected Partition event"
    );
    assert!(
        net.iter().any(|e| matches!(e, NetEvent::Heal { .. })),
        "expected Heal event"
    );

    let replayed = run_par
        .replay(&tmp_par.home, CompareMachine::Every)
        .expect("replay");
    assert!(replayed.identical, "partition replay diverged: {replayed:?}");
}

#[derive(Default)]
struct CaptureObserver {
    records: Vec<Vec<(u64, Vec<u8>)>>,
    net: Vec<NetEvent>,
}

impl ClusterObserver for CaptureObserver {
    fn node_record(&mut self, node: usize, step: u64, record: &[u8]) {
        self.records[node].push((step, record.to_vec()));
    }

    fn net_event(&mut self, event: &NetEvent) {
        self.net.push(event.clone());
    }
}

#[test]
fn clock_skew_drift_and_until_ns_chunking_invariance() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };

    let spec = three_node_tcp_spec(Vec::new(), 1_500);
    let spec_src = serde_json::to_string(&spec).unwrap();
    let tmp = TempHome::new("drift-chunk");
    let opts = ClusterRunOptions {
        seed: 77,
        schedule: 3,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Skip,
        ..ClusterRunOptions::default()
    };
    let mut prep =
        prepare_cluster(&tmp.home, &guest, &spec, PathBuf::from(".").as_path(), &spec_src, &opts)
            .expect("prepare");
    prep.cluster_config.parallel = true;

    // 1. Run straight through with until_ns = None.
    let mut c_whole = Cluster::boot(prep.cluster_config.clone(), DirtyLog::Off).expect("boot whole");
    let mut obs_whole = CaptureObserver {
        records: vec![Vec::new(); 3],
        net: Vec::new(),
    };
    let out_whole = c_whole.run(&mut obs_whole, None, None).expect("run whole");
    assert_eq!(out_whole.stop, ClusterStop::Completed);

    // 2. Run in irregular until_ns chunks (37ms, 73ms, 111ms, ...).
    let mut c_chunked =
        Cluster::boot(prep.cluster_config.clone(), DirtyLog::Off).expect("boot chunked");
    let mut obs_chunked = CaptureObserver {
        records: vec![Vec::new(); 3],
        net: Vec::new(),
    };
    let chunk_sizes_ns = [37_000_000u64, 73_000_000, 111_000_000, 19_000_000];
    let mut ci = 0usize;
    let out_chunked = loop {
        let target = c_chunked
            .cluster_ns()
            .saturating_add(chunk_sizes_ns[ci % chunk_sizes_ns.len()]);
        ci += 1;
        let out = c_chunked
            .run(&mut obs_chunked, Some(target), None)
            .expect("run chunk");
        if out.stop != ClusterStop::Paused {
            break out;
        }
    };

    assert_eq!(out_whole.stop, out_chunked.stop);
    assert_eq!(out_whole.cluster_ns, out_chunked.cluster_ns);
    assert_eq!(out_whole.cluster_step, out_chunked.cluster_step);
    assert_eq!(out_whole.nodes, out_chunked.nodes);
    assert_eq!(obs_whole.records, obs_chunked.records);
    assert_eq!(obs_whole.net, obs_chunked.net);
}

#[test]
fn snapshot_fault_snapshot_restore_and_standalone_replay() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };

    let tmp = TempHome::new("snap-fault-snap");
    let spec = ClusterSpecFile {
        name: "snap-fault-snap".into(),
        mem_mib: Some(128),
        cores: Some(1),
        stop_when: Some("driver".into()),
        max_virtual_ms: Some(10_000),
        slice_us: None,
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: Some(2),
            latency_us: None,
            jitter_ms: None,
            jitter_us: Some(100),
            drop_ppm: Some(0),
            duplicate_ppm: Some(0),
            links: Vec::new(),
        },
        faults: Vec::new(),
        nemesis: None,
        nodes: vec![
            node_spec(
                "srv",
                "10.0.0.1",
                "service",
                "printf 'POST /signal/ready HTTP/1.1\\r\\nHost: rewind\\r\\nContent-Length: 0\\r\\nConnection: close\\r\\n\\r\\n' | /rewind/tools/bin/nc rewind 80 >/dev/null; \
                 while true; do /rewind/tools/bin/nc -l -p 7000 -e /bin/sh -c 'echo pong'; done",
                0,
                0,
            ),
            node_spec(
                "cli",
                "10.0.0.2",
                "driver",
                "set -e; \
                 sig() { printf 'POST /signal/%s HTTP/1.1\\r\\nHost: rewind\\r\\nContent-Length: %d\\r\\nConnection: close\\r\\n\\r\\n%s' \"$1\" \"${#2}\" \"$2\" | /rewind/tools/bin/nc rewind 80 >/dev/null; }; \
                 bar() { printf 'GET /barrier/%s HTTP/1.1\\r\\nHost: rewind\\r\\nConnection: close\\r\\n\\r\\n' \"$1\" | /rewind/tools/bin/nc rewind 80 >/dev/null; }; \
                 bar start; \
                 p1=$(/rewind/tools/bin/nc -w 1 srv 7000 2>/dev/null || echo blocked); \
                 sig p1 \"$p1\"; \
                 bar phase2; \
                 p2=$(/rewind/tools/bin/nc -w 1 srv 7000 2>/dev/null || echo blocked); \
                 sig p2 \"$p2\"",
                5,
                500,
            ),
        ],
    };

    let opts = ClusterRunOptions {
        seed: 5,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Take,
        ..ClusterRunOptions::default()
    };

    let mut session =
        ClusterSession::start(tmp.home.clone(), &guest, &spec, PathBuf::from(".").as_path(), &opts)
            .expect("session start");

    let srv_ready = session
        .wait_signal(
            Some(&["ready".into()]),
            Some(&["srv".into()]),
            Some(false),
            Some(5_000_000_000),
            false,
            None,
        )
        .expect("wait srv ready");
    assert!(srv_ready.matched);
    let cli_start = session
        .wait_signal(
            Some(&["start".into()]),
            Some(&["cli".into()]),
            Some(true),
            Some(5_000_000_000),
            false,
            None,
        )
        .expect("wait cli start barrier");
    assert!(cli_start.matched);
    session
        .release_barrier("start", Some("cli"), 200, None, Vec::new())
        .expect("release start");

    let p1 = session
        .wait_signal(
            Some(&["p1".into()]),
            Some(&["cli".into()]),
            Some(false),
            Some(5_000_000_000),
            false,
            None,
        )
        .expect("wait p1");
    assert_eq!(p1.signal.as_ref().map(|s| s.payload.as_str()), Some("pong"));

    let b2 = session
        .wait_signal(
            Some(&["phase2".into()]),
            Some(&["cli".into()]),
            Some(true),
            Some(5_000_000_000),
            false,
            None,
        )
        .expect("wait phase2 barrier");
    assert!(b2.matched);

    // Snapshot BEFORE partition, then immediately partition, then immediately
    // snapshot AFTER partition (no virtual time advance in between!).
    let (snap_a, _, step_a) = session.snapshot(Some("before-part".into())).expect("snap a");
    session
        .partition(&["srv".into()], Some(&["cli".into()]), true)
        .expect("partition");
    let (snap_b, _, step_b) = session.snapshot(Some("after-part".into())).expect("snap b");
    assert!(
        step_b > step_a,
        "applying a fault must advance cluster_step so consecutive snapshots are distinct"
    );

    // Advance on partitioned branch -> P2 must be blocked.
    session
        .release_barrier("phase2", Some("cli"), 200, None, Vec::new())
        .expect("release phase2 blocked");
    let p2_blocked = session
        .wait_signal(
            Some(&["p2".into()]),
            Some(&["cli".into()]),
            Some(false),
            Some(5_000_000_000),
            false,
            None,
        )
        .expect("wait p2 blocked");
    assert_eq!(
        p2_blocked.signal.as_ref().map(|s| s.payload.as_str()),
        Some("blocked")
    );

    // Restore `after-part` -> partition MUST still be active!
    session.restore(&snap_b).expect("restore snap_b");
    assert!(
        !session.status().unwrap().active_partitions.is_empty(),
        "restoring snapshot taken immediately after partition must keep partition active"
    );
    session
        .release_barrier("phase2", Some("cli"), 200, None, Vec::new())
        .expect("release phase2 still blocked");
    let p2_still_blocked = session
        .wait_signal(
            Some(&["p2".into()]),
            Some(&["cli".into()]),
            Some(false),
            Some(5_000_000_000),
            false,
            None,
        )
        .expect("wait p2 still blocked");
    assert_eq!(
        p2_still_blocked.signal.as_ref().map(|s| s.payload.as_str()),
        Some("blocked")
    );

    // Restore `before-part` -> partition must be gone -> P2 succeeds!
    session.restore(&snap_a).expect("restore snap_a");
    assert!(session.status().unwrap().active_partitions.is_empty());
    session
        .release_barrier("phase2", Some("cli"), 200, None, Vec::new())
        .expect("release phase2 ok");
    let p2_ok = session
        .wait_signal(
            Some(&["p2".into()]),
            Some(&["cli".into()]),
            Some(false),
            Some(5_000_000_000),
            false,
            None,
        )
        .expect("wait p2 ok");
    assert_eq!(
        p2_ok.signal.as_ref().map(|s| s.payload.as_str()),
        Some("pong")
    );

    let exit = session
        .wait_exit(Some("cli"), Some(5_000_000_000), None)
        .expect("wait exit");
    assert!(exit.exited && exit.exit_code == Some(0));

    let run = session.finish(None, None).expect("finish");
    assert!(run.manifest.verdict.passed());

    let replayed = run
        .replay(&tmp.home, CompareMachine::Every)
        .expect("replay finished session");
    assert!(
        replayed.identical,
        "finished session replay diverged: {replayed:?}"
    );

    // Verify exact mid-run node seeking via ClusterRun::seek_node.
    let total_cli_steps = run
        .manifest
        .outcome
        .as_ref()
        .unwrap()
        .nodes
        .iter()
        .find(|n| n.name == "cli")
        .unwrap()
        .steps;
    let target_step = (total_cli_steps / 2).max(1);
    let (_m, actual_step) = run
        .seek_node(&tmp.home, "cli", target_step)
        .expect("seek_node");
    assert_eq!(actual_step, target_step);
}

#[test]
fn in_place_dirty_page_restore_and_crash_fallback() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };

    let tmp = TempHome::new("in-place-restore");
    let spec = three_node_tcp_spec(Vec::new(), 1_500);
    let spec_src = serde_json::to_string(&spec).unwrap();
    let opts = ClusterRunOptions {
        seed: 99,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Take,
        ..ClusterRunOptions::default()
    };
    let mut prep =
        prepare_cluster(&tmp.home, &guest, &spec, PathBuf::from(".").as_path(), &spec_src, &opts)
            .expect("prepare");
    prep.cluster_config.parallel = true;

    let mut store = rewind_store::Store::open(&tmp.home.store()).expect("open store");
    let mut cluster =
        Cluster::boot(prep.cluster_config.clone(), DirtyLog::On).expect("boot cluster");

    // Advance past kernel + server startup, then capture a full cluster keyframe
    // directly into the page store (anchoring each node's origin for in-place rollback).
    let mut boot_obs = CaptureObserver {
        records: vec![Vec::new(); 3],
        net: Vec::new(),
    };
    let paused = cluster
        .run(&mut boot_obs, Some(180_000_000), None)
        .expect("advance to boot");
    assert_eq!(paused.stop, ClusterStop::Paused);

    let kf0 = {
        let mut sp = rewind_core::keyframes::StorePages(&mut store);
        cluster
            .keyframe(&mut sp, None, &[None, None, None])
            .expect("capture full keyframe")
    };
    let encoders_kf0 = cluster.node_encoders();
    let total_kf0_pages: usize = kf0
        .nodes
        .iter()
        .filter_map(|n| n.keyframe.as_ref().map(|k| k.pages.len()))
        .sum();
    assert!(total_kf0_pages > 1000, "expected full keyframe pages");

    // Branch 1: run to completion.
    let mut obs1 = CaptureObserver {
        records: vec![Vec::new(); 3],
        net: Vec::new(),
    };
    let out1 = cluster.run(&mut obs1, None, None).expect("run branch 1");
    assert_eq!(out1.stop, ClusterStop::Completed);

    // Roll back in place to kf0: all 3 nodes must use in-place dirty-page rollback
    // and rewrite strictly fewer pages than a full restore!
    let stats1 = cluster
        .restore_in_place(
            std::slice::from_ref(&kf0),
            &rewind_core::keyframes::ReadPages(&store),
            &boot_obs.records,
        )
        .expect("in-place restore 1");
    cluster.set_node_encoders(&encoders_kf0);
    assert_eq!(stats1.in_place_nodes, 3, "expected all 3 nodes in place: {stats1:?}");
    assert_eq!(stats1.full_restore_nodes, 0, "unexpected full restore: {stats1:?}");
    assert_eq!(stats1.crashed_nodes, 0);
    assert!(stats1.pages_rewritten > 0, "expected dirty pages rewritten");
    assert!(
        stats1.pages_rewritten < total_kf0_pages,
        "in-place restore rewrote {} pages vs {} full pages",
        stats1.pages_rewritten,
        total_kf0_pages
    );

    // Branch 2: must produce bit-for-bit identical execution to Branch 1!
    let mut obs2 = CaptureObserver {
        records: vec![Vec::new(); 3],
        net: Vec::new(),
    };
    let out2 = cluster.run(&mut obs2, None, None).expect("run branch 2");
    assert_eq!(out1.stop, out2.stop);
    assert_eq!(out1.cluster_ns, out2.cluster_ns);
    assert_eq!(out1.cluster_step, out2.cluster_step);
    assert_eq!(out1.nodes, out2.nodes);
    assert_eq!(obs1.records, obs2.records, "branch 2 records diverged after in-place restore");
    assert_eq!(obs1.net, obs2.net, "branch 2 net events diverged after in-place restore");

    // Now crash node 1 (s2) and restore kf0 again: live nodes (0, 2) must roll
    // back in place while crashed node 1 seamlessly falls back to a full restore
    // inside its existing worker!
    let mut crash_obs = CaptureObserver {
        records: vec![Vec::new(); 3],
        net: Vec::new(),
    };
    cluster
        .apply_fault_now(&rewind_vmm::net::FaultKind::Crash { node: 1 }, &mut crash_obs)
        .expect("crash s2");
    let stats2 = cluster
        .restore_in_place(
            std::slice::from_ref(&kf0),
            &rewind_core::keyframes::ReadPages(&store),
            &boot_obs.records,
        )
        .expect("in-place restore after crash");
    cluster.set_node_encoders(&encoders_kf0);
    assert_eq!(stats2.in_place_nodes, 2, "expected 2 live nodes in place: {stats2:?}");
    assert_eq!(stats2.full_restore_nodes, 1, "expected 1 crashed node full restore: {stats2:?}");
    assert_eq!(stats2.crashed_nodes, 0);

    // Branch 3: must STILL be bit-for-bit identical to Branch 1!
    let mut obs3 = CaptureObserver {
        records: vec![Vec::new(); 3],
        net: Vec::new(),
    };
    let out3 = cluster.run(&mut obs3, None, None).expect("run branch 3");
    assert_eq!(out1.stop, out3.stop);
    assert_eq!(out1.cluster_ns, out3.cluster_ns);
    assert_eq!(out1.cluster_step, out3.cluster_step);
    assert_eq!(out1.nodes, out3.nodes);
    assert_eq!(obs1.records, obs3.records, "branch 3 records diverged after crash+restore");
    assert_eq!(obs1.net, obs3.net, "branch 3 net events diverged after crash+restore");
}

#[test]
fn deadlock_detection_on_barrier_mismatch_and_exited_target() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let tmp = TempHome::new("deadlock");
    let spec = ClusterSpecFile {
        name: "deadlock-test".into(),
        mem_mib: Some(128),
        cores: Some(1),
        stop_when: Some("driver".into()),
        max_virtual_ms: Some(20_000),
        slice_us: None,
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: Some(1),
            latency_us: None,
            jitter_ms: None,
            jitter_us: None,
            drop_ppm: Some(0),
            duplicate_ppm: Some(0),
            links: Vec::new(),
        },
        faults: Vec::new(),
        nemesis: None,
        nodes: vec![
            node_spec("srv", "10.0.0.1", "service", "exit 7", 0, 0),
            node_spec(
                "cli",
                "10.0.0.2",
                "driver",
                "printf 'GET /barrier/actual HTTP/1.1\\r\\nHost: rewind\\r\\nConnection: close\\r\\n\\r\\n' | /rewind/tools/bin/nc rewind 80 >/dev/null",
                0,
                0,
            ),
        ],
    };

    let opts = ClusterRunOptions {
        seed: 1,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Skip,
        ..ClusterRunOptions::default()
    };

    let mut session =
        ClusterSession::start(tmp.home.clone(), &guest, &spec, PathBuf::from(".").as_path(), &opts)
            .expect("session start");

    // 1. Waiting for signal from exited service fails fast with `targets_dead`.
    let r_dead = session
        .wait_signal(
            Some(&["ready".into()]),
            Some(&["srv".into()]),
            None,
            Some(10_000_000_000),
            false,
            None,
        )
        .expect("wait srv");
    assert!(!r_dead.matched);
    let dl_dead = r_dead.deadlock.expect("expected targets_dead deadlock");
    assert_eq!(dl_dead.kind, "targets_dead");
    assert!(dl_dead.cluster_ns < 500_000_000);

    // 2. Waiting for mismatched signal on `cli` fails fast with `barriers_parked`.
    let r_bar = session
        .wait_signal(
            Some(&["typo".into()]),
            Some(&["cli".into()]),
            None,
            Some(10_000_000_000),
            false,
            None,
        )
        .expect("wait cli");
    assert!(!r_bar.matched);
    let dl_bar = r_bar.deadlock.expect("expected barriers_parked deadlock");
    assert_eq!(dl_bar.kind, "barriers_parked");
    assert!(dl_bar.cluster_ns < 500_000_000);
    assert_eq!(dl_bar.waiting_barriers.len(), 1);
    assert_eq!(dl_bar.waiting_barriers[0].node, "cli");
    assert_eq!(dl_bar.waiting_barriers[0].name, "actual");

    // 3. `wait_exit` while parked on barrier fails fast too.
    let r_exit = session
        .wait_exit(Some("cli"), Some(10_000_000_000), None)
        .expect("wait_exit cli");
    assert!(!r_exit.exited);
    assert_eq!(
        r_exit.deadlock.as_ref().map(|d| d.kind.as_str()),
        Some("barriers_parked")
    );

    // 4. Releasing the actual barrier unblocks `cli` and lets it exit cleanly.
    let released = session
        .release_barrier("actual", Some("cli"), 200, None, Vec::new())
        .expect("release actual");
    assert_eq!(released, 1);
    let ok_exit = session
        .wait_exit(Some("cli"), Some(5_000_000_000), None)
        .expect("wait_exit after release");
    assert!(ok_exit.exited && ok_exit.exit_code == Some(0));
    assert!(ok_exit.deadlock.is_none());
}

#[derive(Default)]
struct InMemPages {
    pages: std::collections::HashMap<[u8; 32], Vec<u8>>,
}

impl rewind_vmm::snapshot::Pages for InMemPages {
    fn put_all(&mut self, pages: &[&[u8]]) -> anyhow::Result<Vec<[u8; 32]>> {
        let mut out = Vec::with_capacity(pages.len());
        for &p in pages {
            let h = *blake3::hash(p).as_bytes();
            self.pages.entry(h).or_insert_with(|| p.to_vec());
            out.push(h);
        }
        Ok(out)
    }

    fn get(&self, hash: &[u8; 32], out: &mut [u8]) -> anyhow::Result<()> {
        let data = self
            .pages
            .get(hash)
            .ok_or_else(|| anyhow::anyhow!("missing test page"))?;
        out.copy_from_slice(data);
        Ok(())
    }
}

struct FailingPutPages;

impl rewind_vmm::snapshot::Pages for FailingPutPages {
    fn put_all(&mut self, _pages: &[&[u8]]) -> anyhow::Result<Vec<[u8; 32]>> {
        anyhow::bail!("injected put_all failure")
    }

    fn get(&self, _hash: &[u8; 32], _out: &mut [u8]) -> anyhow::Result<()> {
        anyhow::bail!("injected get failure")
    }
}

#[test]
fn restore_in_place_failure_preserves_siblings_checkpoints_and_worker_sync() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let tmp = TempHome::new("restore-rollback-2node");
    let spec = ClusterSpecFile {
        name: "rollback-2node".into(),
        mem_mib: Some(128),
        cores: Some(1),
        stop_when: Some("all".into()),
        max_virtual_ms: Some(5_000),
        slice_us: None,
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: Some(1),
            latency_us: None,
            jitter_ms: None,
            jitter_us: None,
            drop_ppm: Some(0),
            duplicate_ppm: Some(0),
            links: Vec::new(),
        },
        faults: Vec::new(),
        nemesis: None,
        nodes: vec![
            node_spec("n0", "10.0.0.1", "service", "sleep 2; echo n0", 0, 0),
            node_spec("n1", "10.0.0.2", "service", "sleep 2; echo n1", 0, 0),
        ],
    };
    let opts = ClusterRunOptions {
        seed: 7,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Skip,
        ..ClusterRunOptions::default()
    };
    let mut prepared =
        prepare_cluster(&tmp.home, &guest, &spec, PathBuf::from(".").as_path(), "{}", &opts)
            .expect("prepare");
    prepared.cluster_config.parallel = true;

    let mut cluster =
        Cluster::boot(prepared.cluster_config.clone(), DirtyLog::On).expect("boot 2-node");
    let mut obs = CaptureObserver {
        records: vec![Vec::new(); 2],
        net: Vec::new(),
    };
    let _ = cluster.run(&mut obs, Some(150_000_000), None).expect("run 150ms");

    let mut pages = InMemPages::default();
    let kf0 = cluster
        .keyframe(&mut pages, None, &[None, None])
        .expect("kf0");

    let _ = cluster
        .run(&mut obs, Some(220_000_000), None)
        .expect("run 220ms");
    let cp = cluster.checkpoint().expect("checkpoint");
    let pre_steps = [cluster.node_steps(0), cluster.node_steps(1)];
    let pre_ns = cluster.cluster_ns();
    let pre_hashes = cluster.ram_hashes().expect("pre ram hashes");
    let traces = vec![Vec::new(), Vec::new()];

    // Fault 1: Corrupt node 1's keyframe by zeroing all its non-zero pages
    // (wiping the guest PV shared interface version) while node 0 is valid ->
    // restore must fail atomically without moving node 0 (#1151).
    let mut bad_iface = kf0.clone();
    if let Some(nk) = bad_iface.nodes[1].keyframe.as_mut() {
        nk.pages.clear();
    }
    assert!(
        cluster
            .restore_in_place(&[bad_iface], &pages, &traces)
            .is_err(),
        "corrupt sibling PV interface must fail restore_in_place"
    );
    assert_eq!(cluster.cluster_ns(), pre_ns);
    assert_eq!([cluster.node_steps(0), cluster.node_steps(1)], pre_steps);
    assert_eq!(cluster.ram_hashes().expect("post fault1 hashes"), pre_hashes);

    // Fault 2: Missing page hash on node 1 -> restore fails, siblings untouched.
    let mut bad_page = kf0.clone();
    if let Some(nk) = bad_page.nodes[1].keyframe.as_mut() {
        nk.pages.push((0, [0xEEu8; 32]));
    }
    assert!(
        cluster
            .restore_in_place(&[bad_page], &pages, &traces)
            .is_err(),
        "missing sibling page must fail restore_in_place"
    );
    assert_eq!(cluster.cluster_ns(), pre_ns);
    assert_eq!([cluster.node_steps(0), cluster.node_steps(1)], pre_steps);
    assert_eq!(cluster.ram_hashes().expect("post fault2 hashes"), pre_hashes);

    // Fault 3: Failing Pages::put_all in Cluster::keyframe must drain ALL
    // workers AND retain dirty pages so retrying the delta succeeds with
    // bit-for-bit identical RAM upon restore (#1164, #1199).
    let mut bad_pages = FailingPutPages;
    assert!(
        cluster
            .keyframe(&mut bad_pages, Some(0), &[Some(0), Some(0)])
            .is_err()
    );
    assert_eq!(cluster.ram_hashes().expect("post keyframe-err hashes"), pre_hashes);
    let kf1_retry = cluster
        .keyframe(&mut pages, Some(0), &[Some(0), Some(0)])
        .expect("retry delta after put_all failure");
    let restored_from_retry = Cluster::restore(
        prepared.cluster_config.clone(),
        &[kf0.clone(), kf1_retry],
        &pages,
        &traces,
        DirtyLog::On,
    )
    .expect("restore retried delta chain");
    assert_eq!(
        restored_from_retry.ram_hashes().expect("retried delta hashes"),
        pre_hashes,
        "retried delta keyframe lost dirty RAM after failed put_all (#1199)"
    );

    // Pre-failure checkpoint still rewinds cleanly without panicking.
    let _ = cluster.rewind(cp).expect("rewind after failed restores");
    assert_eq!([cluster.node_steps(0), cluster.node_steps(1)], pre_steps);

    // Valid restore_in_place succeeds and invalidates pre-restore checkpoints
    // so rewinding `cp` returns a clean Err instead of panicking (#1163).
    let _ = cluster
        .restore_in_place(std::slice::from_ref(&kf0), &pages, &traces)
        .expect("valid restore_in_place");
    assert!(
        cluster.rewind(cp).is_err(),
        "pre-restore checkpoint must be invalidated after restore_in_place"
    );
    let cp2 = cluster.checkpoint().expect("post-restore checkpoint");
    assert_ne!(cp2, cp);
    let _ = cluster.rewind(cp2).expect("new checkpoint rewinds cleanly");

    // Fresh Cluster::restore with a diskless keyframe must NOT attach a boot-
    // time configured disk (#1159).
    let mut cfg_with_disk = prepared.cluster_config.clone();
    cfg_with_disk.nodes[0].config.disk_mib = Some(4);
    let restored_diskless =
        Cluster::restore(cfg_with_disk, &[kf0], &pages, &traces, DirtyLog::On)
            .expect("restore diskless over disk config");
    assert!(
        restored_diskless
            .node_disk_stats(0)
            .expect("disk stats")
            .is_none(),
        "diskless snapshot must not attach boot-time disk (#1159)"
    );
}

#[test]
fn local_full_restore_failure_preserves_vm_and_checkpoints() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let tmp = TempHome::new("local-full-restore-rollback");
    let spec = ClusterSpecFile {
        name: "local-rollback".into(),
        mem_mib: Some(128),
        cores: Some(1),
        stop_when: Some("all".into()),
        max_virtual_ms: Some(5_000),
        slice_us: None,
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: Some(1),
            latency_us: None,
            jitter_ms: None,
            jitter_us: None,
            drop_ppm: Some(0),
            duplicate_ppm: Some(0),
            links: Vec::new(),
        },
        faults: Vec::new(),
        nemesis: None,
        nodes: vec![node_spec("n0", "10.0.0.1", "driver", "sleep 2; echo n0", 0, 0)],
    };
    let opts = ClusterRunOptions {
        seed: 11,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Skip,
        ..ClusterRunOptions::default()
    };
    let mut prepared =
        prepare_cluster(&tmp.home, &guest, &spec, PathBuf::from(".").as_path(), "{}", &opts)
            .expect("prepare");
    prepared.cluster_config.parallel = false;

    let mut cluster =
        Cluster::boot(prepared.cluster_config, DirtyLog::On).expect("boot 1-node local");
    let mut obs = CaptureObserver {
        records: vec![Vec::new(); 1],
        net: Vec::new(),
    };
    let _ = cluster.run(&mut obs, Some(150_000_000), None).expect("run 150ms");

    let mut pages = InMemPages::default();
    let kf0 = cluster.keyframe(&mut pages, None, &[None]).expect("kf0");
    let _ = cluster
        .run(&mut obs, Some(220_000_000), None)
        .expect("run 220ms");
    let cp = cluster.checkpoint().expect("checkpoint");
    let pre_steps = cluster.node_steps(0);
    let pre_hashes = cluster.ram_hashes().expect("pre hashes");
    let traces = vec![Vec::new()];

    // Force the local Full-restore path by bumping `boot_count` on a corrupt
    // target (zeroed PV shared page) -> must fail without destroying the local
    // VM or losing its checkpoint tree (#1152, #1153).
    let mut bad_full = kf0.clone();
    bad_full.nodes[0].boot_count += 1;
    if let Some(nk) = bad_full.nodes[0].keyframe.as_mut() {
        nk.pages.clear();
    }
    assert!(
        cluster
            .restore_in_place(&[bad_full], &pages, &traces)
            .is_err()
    );
    assert!(!cluster.node_is_crashed(0));
    assert_eq!(cluster.node_steps(0), pre_steps);
    assert_eq!(cluster.ram_hashes().expect("post hashes"), pre_hashes);
    let _ = cluster
        .rewind(cp)
        .expect("checkpoint rewind must still succeed after failed local full restore (#1153)");
}

#[test]
fn session_save_snapshot_on_dir_does_not_block_gc_and_restore_invalidates_checkpoints() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let tmp = TempHome::new("session-save-dir-gc");
    let spec = ClusterSpecFile {
        name: "save-dir-gc".into(),
        mem_mib: Some(128),
        cores: Some(1),
        stop_when: Some("driver".into()),
        max_virtual_ms: Some(5_000),
        slice_us: None,
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: Some(1),
            latency_us: None,
            jitter_ms: None,
            jitter_us: None,
            drop_ppm: Some(0),
            duplicate_ppm: Some(0),
            links: Vec::new(),
        },
        faults: Vec::new(),
        nemesis: None,
        nodes: vec![node_spec("n0", "10.0.0.1", "driver", "sleep 2; echo ok", 0, 0)],
    };
    let opts = ClusterRunOptions {
        seed: 19,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Skip,
        ..ClusterRunOptions::default()
    };

    let existing_dir = tmp.dir.join("already-a-directory");
    fs::create_dir_all(&existing_dir).unwrap();

    {
        let mut session = ClusterSession::start(
            tmp.home.clone(),
            &guest,
            &spec,
            PathBuf::from(".").as_path(),
            &opts,
        )
        .expect("session start");
        let _ = session
            .advance(Some(150_000_000), None, None)
            .expect("advance 150ms");
        let (snap_name, _, _) = session.snapshot(Some("s0".into())).expect("snapshot");
        let _ = session
            .advance(Some(50_000_000), None, None)
            .expect("advance 50ms");
        let (cp_name, _, _) = session.checkpoint(Some("cp0".into())).expect("checkpoint");

        // Saving to an existing directory must fail BEFORE registering a GC
        // root marker or publishing a new in-memory snapshot label (#1157, #1210).
        assert!(
            session
                .save_snapshot(Some("unsaved-label".into()), &existing_dir)
                .is_err(),
            "save_snapshot to an existing directory must fail"
        );
        assert!(
            session.restore("unsaved-label").is_err(),
            "rejected save_snapshot must not publish new snapshot label (#1210)"
        );

        // Restoring `s0` must invalidate `cp0` cleanly (Err, no panic, #1163).
        let _ = session.restore(&snap_name).expect("restore s0");
        assert!(
            session.rewind(&cp_name, None).is_err(),
            "pre-restore named checkpoint must return Err after session restore (#1163)"
        );
    }

    // GC must succeed on the same home after the failed directory save (#1157).
    rewind_core::gc::collect(&tmp.home, rewind_core::gc::Act::DryRun)
        .expect("GC must not be blocked after failed save_snapshot to directory");
}

/// Finding #1417: opening a saved 2-node cluster with `DirtyLog::On`, taking
/// a checkpoint, dirtying an originally non-zero restored page on node B, and
/// calling `Cluster::rewind` must succeed cleanly on BOTH nodes with
/// byte-identical RAM hashes.
#[test]
fn restored_two_node_cluster_rewinds_modified_nonzero_origin_pages_cleanly() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let tmp = TempHome::new("restored-2node-rewind");
    let spec = ClusterSpecFile {
        name: "restored-2node-rewind".into(),
        mem_mib: Some(128),
        cores: Some(1),
        stop_when: Some("all".into()),
        max_virtual_ms: Some(10_000),
        slice_us: None,
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: Some(1),
            latency_us: None,
            jitter_ms: None,
            jitter_us: None,
            drop_ppm: Some(0),
            duplicate_ppm: Some(0),
            links: Vec::new(),
        },
        faults: Vec::new(),
        nemesis: None,
        nodes: vec![
            node_spec("a", "10.0.0.1", "service", "sleep 2; echo a", 0, 0),
            node_spec(
                "b",
                "10.0.0.2",
                "service",
                "sleep 1; head -c 16384 /dev/zero >/tmp/dirty; echo b",
                0,
                0,
            ),
        ],
    };
    let opts = ClusterRunOptions {
        seed: 71,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Take,
        ..ClusterRunOptions::default()
    };
    let prepared = prepare_cluster(
        &tmp.home,
        &guest,
        &spec,
        PathBuf::from(".").as_path(),
        "",
        &opts,
    )
    .expect("prepare");
    let mut cfg = prepared.cluster_config.clone();
    cfg.parallel = true;

    let mut pages = InMemPages::default();
    let kf0 = {
        let mut c = Cluster::boot(cfg.clone(), DirtyLog::On).expect("boot");
        let mut obs = CaptureObserver {
            records: vec![Vec::new(); 2],
            net: Vec::new(),
        };
        let _ = c.run(&mut obs, Some(200_000_000), None).expect("warm 200ms");
        c.keyframe(&mut pages, None, &[None, None]).expect("kf0")
    };

    // Reopen fresh from the saved keyframe with DirtyLog::On.
    let mut restored = Cluster::restore(
        cfg,
        &[kf0],
        &pages,
        &[Vec::new(), Vec::new()],
        DirtyLog::On,
    )
    .expect("restore 2-node cluster");
    let cp = restored.checkpoint().expect("checkpoint restored cluster");
    let expected_hashes = restored.ram_hashes().expect("hashes at checkpoint");

    // Advance past node B's 1s sleep so guest execution dirties originally
    // non-zero restored pages (stack, kernel heap, page cache) on node B.
    let mut obs = CaptureObserver {
        records: vec![Vec::new(); 2],
        net: Vec::new(),
    };
    let _ = restored
        .run(&mut obs, Some(1_500_000_000), None)
        .expect("advance after checkpoint");
    let mutated_hashes = restored.ram_hashes().expect("hashes after run");
    assert_ne!(
        mutated_hashes[1], expected_hashes[1],
        "node B guest execution must have mutated restored pages"
    );

    let stats = restored
        .rewind(cp)
        .expect("rewind on restored 2-node cluster must succeed without external page store");
    assert!(
        stats.pages_rewritten > 0,
        "rewind must rewrite dirtied restored pages"
    );
    assert_eq!(
        restored.ram_hashes().expect("hashes after rewind"),
        expected_hashes,
        "both nodes must return to byte-identical RAM after rewind"
    );
}

/// Finding #1421: branching a live session to enable a nemesis + custom seed
/// and jitter absent from the base spec, saving a snapshot, and reopening it
/// fresh must preserve the active branch's effective `NetSwitchConfig`.
#[test]
fn branched_session_snapshot_preserves_active_switch_config_across_save_reopen() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let tmp = TempHome::new("branched-snap-switch-cfg");
    let spec = ClusterSpecFile {
        name: "branched-snap-switch-cfg".into(),
        mem_mib: Some(128),
        cores: Some(1),
        stop_when: Some("driver".into()),
        max_virtual_ms: Some(5_000),
        slice_us: None,
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: Some(1),
            latency_us: None,
            jitter_ms: None,
            jitter_us: None,
            drop_ppm: Some(0),
            duplicate_ppm: Some(0),
            links: Vec::new(),
        },
        faults: Vec::new(),
        nemesis: None,
        nodes: vec![node_spec("n0", "10.0.0.1", "driver", "sleep 2; echo ok", 0, 0)],
    };
    let opts = ClusterRunOptions {
        seed: 23,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Take,
        ..ClusterRunOptions::default()
    };
    let snap_path = tmp.dir.join("branched.rwcsnap");
    let nem = rewind_vmm::net::NemesisConfig {
        tick_ns: 20_000_000,
        partition_prob_ppm: 150_000,
        heal_prob_ppm: 250_000,
        crash_prob_ppm: 50_000,
        restart_prob_ppm: 300_000,
        max_crashed: 1,
        eligible_nodes: vec![0],
        clog_prob_ppm: 0,
        pause_prob_ppm: 0,
    };
    let expected_cfg = {
        let mut session = ClusterSession::start(
            tmp.home.clone(),
            &guest,
            &spec,
            PathBuf::from(".").as_path(),
            &opts,
        )
        .expect("start session");
        let _ = session
            .advance(Some(120_000_000), None, None)
            .expect("warm 120ms");
        let (cp, _, _) = session.checkpoint(Some("root".into())).expect("cp");
        let branch = rewind_vmm::cluster::BranchConfig {
            seed: 0x9999_8888,
            schedule: 42,
            fault_window: 50_000_000..4_000_000_000,
            jitter_ns: Some(375_000),
            nemesis: Some(nem.clone()),
            buggify_enabled: true,
            ..rewind_vmm::cluster::BranchConfig::default()
        };
        let _ = session
            .rewind(&cp, Some(&branch))
            .expect("rewind with branch");
        let cfg = session.switch_config().clone();
        assert_eq!(cfg.jitter_ns, 375_000);
        assert_eq!(cfg.nemesis, Some(nem));
        assert!(cfg.buggify_enabled);
        let _ = session
            .save_snapshot(Some("branched".into()), &snap_path)
            .expect("save branched snapshot");
        cfg
    };

    let reopened = ClusterSession::start_from_snapshot(
        tmp.home.clone(),
        &snap_path,
        None,
        Keyframes::Take,
        false,
    )
    .expect("reopen branched snapshot");
    assert_eq!(
        reopened.switch_config(),
        &expected_cfg,
        "reopened session must preserve active branch switch_config"
    );
}

#[test]
fn virtio_blk_console_rng_end_to_end_and_replay_determinism() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };

    const GUEST_SCRIPT: &str = include_str!("guest/virtio_v2_e2e.sh");

    let wait_for_output = |session: &mut ClusterSession, needle: &str| -> String {
        for _ in 0..150 {
            let (lines, _) = session
                .logs("n0", rewind_core::cluster_session::LogStream::Output, 0)
                .expect("read n0 logs");
            let joined = lines.join("\n");
            if joined.contains(needle) {
                return joined;
            }
            session
                .advance(Some(100_000_000), None, None)
                .expect("advance 100ms");
        }
        let (lines, _) = session
            .logs("n0", rewind_core::cluster_session::LogStream::Output, 0)
            .expect("read n0 logs");
        panic!(
            "timed out waiting for {needle:?}; output:\n{}",
            lines.join("\n")
        );
    };

    let run_once =
        |tag: &str, seed: u64, home: &Home, save_snap_to: Option<&std::path::Path>| -> (String, String) {
            let mut node = node_spec("n0", "10.0.0.1", "driver", "true", 0, 0);
        node.command = vec!["/bin/sh".into(), "/tmp/virtio_v2_e2e.sh".into()];
        node.mem_mib = Some(256);
        node.disk_mib = Some(16);
        node.disk_mount = Some(String::new());
        node.files = vec![rewind_trace::cluster::NodeFileSpec {
            path: "/tmp/virtio_v2_e2e.sh".into(),
            contents: GUEST_SCRIPT.into(),
        }];
        let spec = ClusterSpecFile {
            name: tag.into(),
            mem_mib: Some(256),
            cores: Some(1),
            stop_when: Some("driver".into()),
            max_virtual_ms: Some(30_000),
            slice_us: None,
            packages: Vec::new(),
            network: NetworkSpecFile {
                subnet: Some("10.0.0.0/24".into()),
                latency_ms: Some(1),
                latency_us: None,
                jitter_ms: None,
                jitter_us: None,
                drop_ppm: Some(0),
                duplicate_ppm: Some(0),
                links: Vec::new(),
            },
            faults: Vec::new(),
            nemesis: None,
            nodes: vec![node],
        };
        let opts = ClusterRunOptions {
            seed,
            schedule: 0,
            epoch: Some(1_700_000_000),
            cpu,
            clock: ClockSource::Exits,
            keyframes: Keyframes::Take,
            ..ClusterRunOptions::default()
        };
        let mut session = ClusterSession::start(
            home.clone(),
            &guest,
            &spec,
            PathBuf::from(".").as_path(),
            &opts,
        )
        .expect("start virtio v2 session");

        let _ = wait_for_output(&mut session, "READY_FOR_CONSOLE");
        session
            .send_input("n0", b"PING-VIRTIO-CONSOLE\n".to_vec())
            .expect("send virtio-console input");
        let _ = wait_for_output(&mut session, "READY_FOR_CRASH");

        // Verify the unflushed direct write actually landed in VirtioBlk's volatile
        // cache before simulating power loss.
        let pre_crash_stats = session
            .disk_stats("n0")
            .expect("query pre-crash disk_stats")
            .expect("expected pre-crash disk_stats on n0");
        assert!(
            pre_crash_stats.dirty_sectors >= 8,
            "expected volatile write in device dirty cache before crash: {pre_crash_stats:?}"
        );

        if let Some(snap_path) = save_snap_to {
            session
                .save_snapshot(Some("pre-crash".into()), snap_path)
                .expect("save v10 snapshot with virtio-blk/console/rng");
        }

        session.crash("n0").expect("crash n0");
        session.restart("n0").expect("restart n0");
        let exited = session
            .wait_exit(Some("n0"), Some(15_000_000_000), None)
            .expect("wait n0 exit");
        assert!(exited.exited, "expected n0 exit after restart: {exited:?}");

        let (lines, _) = session
            .logs("n0", rewind_core::cluster_session::LogStream::Output, 0)
            .expect("read final n0 logs");
        let out = lines.join("\n");
        assert!(out.contains("VIRTIO_BLK_SIZE=32768"), "bad blk size:\n{out}");
        assert!(
            out.contains("VIRTIO_BLK_SERIAL=rewind-vda"),
            "bad blk serial:\n{out}"
        );
        assert!(
            out.contains("CONSOLE_RX=PING-VIRTIO-CONSOLE"),
            "missing virtio-console RX:\n{out}"
        );
        assert!(
            out.contains("POST_CRASH_PERSISTED=durable-virtio-blk"),
            "durable virtio-blk write lost on crash:\n{out}"
        );
        assert!(
            out.contains("POST_CRASH_UNFLUSHED=dropped"),
            "unflushed virtio-blk volatile write unexpectedly survived power loss:\n{out}"
        );

        let stats = session
            .disk_stats("n0")
            .expect("query disk_stats")
            .expect("expected disk_stats on n0");
        assert!(stats.flushes >= 1, "expected flushes >= 1: {stats:?}");
        assert_eq!(stats.power_losses, 1, "expected 1 power loss: {stats:?}");
        assert!(stats.writes > 0 && stats.reads > 0, "expected disk I/O: {stats:?}");

        // Verify virtio-console TX arrived verbatim as fd=3 output records
        // without TTY echo or ONLCR (\r\n) translation (proving raw mode persisted).
        let trace = session.node_trace("n0").expect("read n0 trace");
        let mut console_tx = Vec::new();
        for ev in &trace.events {
            if let rewind_trace::EventKind::Output { fd: 3, bytes } = &ev.kind {
                console_tx.extend_from_slice(bytes);
            }
        }
        let tx_text = String::from_utf8_lossy(&console_tx);
        assert_eq!(
            tx_text, "PONG-VIRTIO-CONSOLE\n",
            "virtio-console TX must match raw output without echo/ONLCR: {tx_text:?}"
        );

        let rng_hex = out
            .lines()
            .find_map(|l| l.strip_prefix("VIRTIO_RNG_HEX="))
            .expect("missing VIRTIO_RNG_HEX line")
            .trim()
            .to_string();
        assert_eq!(rng_hex.len(), 64, "unexpected rng hex: {rng_hex:?}");

        let run = session
            .finish(Some(true), None)
            .expect("finish virtio v2 run");
        let replayed = run
            .replay(home, CompareMachine::Every)
            .expect("replay virtio v2 run");
        assert!(
            replayed.identical,
            "virtio v2 replay diverged: {replayed:?}"
        );
        (rng_hex, out)
    };

    let snap_tmp = TempHome::new("virtio-v2-snap");
    let snap_path = snap_tmp.dir.join("pre-crash.rwcsnap");
    let tmp_b = TempHome::new("virtio-v2-seed42-b");
    let tmp_c = TempHome::new("virtio-v2-seed99");
    let (rng1, out1) = run_once("virtio-v2-seed42-a", 42, &snap_tmp.home, Some(&snap_path));
    let (rng2, out2) = run_once("virtio-v2-seed42-b", 42, &tmp_b.home, None);
    let (rng3, _) = run_once("virtio-v2-seed99", 99, &tmp_c.home, None);

    assert_eq!(rng1, rng2, "virtio-rng must be deterministic across equal seeds");
    assert_eq!(out1, out2, "virtio v2 guest output must match across equal seeds");
    assert_ne!(rng1, rng3, "virtio-rng must vary across distinct seeds");

    // Reopen the v10 saved snapshot and confirm virtio-blk power-loss recovery still works.
    let mut reopened = ClusterSession::start_from_snapshot(
        snap_tmp.home.clone(),
        &snap_path,
        None,
        Keyframes::Take,
        false,
    )
    .expect("reopen v10 virtio snapshot");
    reopened.crash("n0").expect("crash reopened n0");
    reopened.restart("n0").expect("restart reopened n0");
    let exited = reopened
        .wait_exit(Some("n0"), Some(15_000_000_000), None)
        .expect("wait reopened n0 exit");
    assert!(exited.exited, "expected reopened n0 exit: {exited:?}");
    let (lines, _) = reopened
        .logs("n0", rewind_core::cluster_session::LogStream::Output, 0)
        .expect("read reopened logs");
    let reopened_out = lines.join("\n");
    assert!(
        reopened_out.contains("POST_CRASH_PERSISTED=durable-virtio-blk"),
        "reopened v10 snapshot lost persisted virtio-blk data:\n{reopened_out}"
    );
    assert!(
        reopened_out.contains("POST_CRASH_UNFLUSHED=dropped"),
        "reopened v10 snapshot did not drop volatile virtio-blk write:\n{reopened_out}"
    );

    // Verify virtio-rng's background hwrng kthread parks without arming a
    // periodic 300s reseed timer (zero virtio-rng IRQs over a 320s idle sleep).
    let idle_tmp = TempHome::new("virtio-rng-idle");
    let idle_spec = ClusterSpecFile {
        name: "virtio-rng-idle".into(),
        mem_mib: Some(128),
        cores: Some(1),
        stop_when: Some("driver".into()),
        max_virtual_ms: Some(400_000),
        slice_us: None,
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: Some(1),
            latency_us: None,
            jitter_ms: None,
            jitter_us: None,
            drop_ppm: Some(0),
            duplicate_ppm: Some(0),
            links: Vec::new(),
        },
        faults: Vec::new(),
        nemesis: None,
        nodes: vec![node_spec(
            "n0",
            "10.0.0.1",
            "driver",
            "sleep 1; D=$(basename /sys/bus/virtio/drivers/virtio_rng/virtio*); B=$(awk -v d=\"$D\" '$NF==d {print $2}' /proc/interrupts); sleep 320; A=$(awk -v d=\"$D\" '$NF==d {print $2}' /proc/interrupts); echo \"HWRNG_IRQ=$D:$B:$A\"; test -n \"$B\" && test \"$B\" = \"$A\"",
            0,
            0,
        )],
    };
    let idle_opts = ClusterRunOptions {
        seed: 7,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Skip,
        ..ClusterRunOptions::default()
    };
    let mut idle_session = ClusterSession::start(
        idle_tmp.home.clone(),
        &guest,
        &idle_spec,
        PathBuf::from(".").as_path(),
        &idle_opts,
    )
    .expect("start idle virtio-rng session");
    let idle_exit = idle_session
        .wait_exit(Some("n0"), Some(360_000_000_000), None)
        .expect("wait idle virtio-rng exit");
    assert!(
        idle_exit.exited && idle_exit.exit_code == Some(0),
        "virtio-rng fired background IRQs during 320s idle sleep: {idle_exit:?}"
    );
}

#[test]
fn interactive_set_disk_faults_records_and_replays_deterministically() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    const GUEST_SCRIPT: &str = include_str!("guest/disk_faults_replay.sh");
    let wait_for_output = |session: &mut ClusterSession, needle: &str| -> String {
        for _ in 0..150 {
            let (lines, _) = session
                .logs("n0", rewind_core::cluster_session::LogStream::Output, 0)
                .expect("read n0 logs");
            let joined = lines.join("\n");
            if joined.contains(needle) {
                return joined;
            }
            session
                .advance(Some(100_000_000), None, None)
                .expect("advance 100ms");
        }
        let (lines, _) = session
            .logs("n0", rewind_core::cluster_session::LogStream::Output, 0)
            .expect("read n0 logs");
        panic!(
            "timed out waiting for {needle:?}; output:\n{}",
            lines.join("\n")
        );
    };

    let tmp = TempHome::new("disk-faults-replay");
    let mut n0 = node_spec("n0", "10.0.0.1", "driver", "true", 0, 0);
    n0.command = vec!["/bin/sh".into(), "/tmp/disk_faults_replay.sh".into()];
    n0.mem_mib = Some(192);
    n0.disk_mib = Some(16);
    n0.disk_mount = Some(String::new());
    n0.files = vec![rewind_trace::cluster::NodeFileSpec {
        path: "/tmp/disk_faults_replay.sh".into(),
        contents: GUEST_SCRIPT.into(),
    }];
    let n1 = node_spec("n1", "10.0.0.2", "service", "sleep 60", 0, 0);

    let spec = ClusterSpecFile {
        name: "disk-faults-replay".into(),
        mem_mib: Some(192),
        cores: Some(1),
        stop_when: Some("driver".into()),
        max_virtual_ms: Some(30_000),
        slice_us: None,
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: Some(1),
            latency_us: None,
            jitter_ms: None,
            jitter_us: None,
            drop_ppm: Some(0),
            duplicate_ppm: Some(0),
            links: Vec::new(),
        },
        faults: Vec::new(),
        nemesis: None,
        nodes: vec![n0, n1],
    };
    let opts = ClusterRunOptions {
        seed: 100,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Take,
        ..ClusterRunOptions::default()
    };
    let mut session = ClusterSession::start(
        tmp.home.clone(),
        &guest,
        &spec,
        PathBuf::from(".").as_path(),
        &opts,
    )
    .expect("start disk_faults_replay session");

    let _ = wait_for_output(&mut session, "READY_FOR_EIO");

    // Rejected set_disk_faults on a diskless node must fail closed without
    // polluting recorded_faults or breaking the live session.
    assert!(
        session
            .set_disk_faults(
                "n1",
                rewind_vmm::disk::DiskFaultConfig {
                    seed: 177,
                    io_error_ppm: 1_000_000,
                    ..Default::default()
                },
            )
            .is_err(),
        "expected set_disk_faults on diskless node n1 to fail"
    );

    session
        .set_disk_faults(
            "n0",
            rewind_vmm::disk::DiskFaultConfig {
                seed: 177,
                io_error_ppm: 1_000_000,
                ..Default::default()
            },
        )
        .expect("enable io_error_ppm on n0");
    session
        .send_input("n0", b"GO_EIO\n".to_vec())
        .expect("release EIO phase");
    let _ = wait_for_output(&mut session, "EIO_OBSERVED");

    // Capture a mid-run keyframe while EIO is still enabled so we also verify
    // historical keyframe restore fires the subsequent interactive EIO clear.
    let (_snap_label, _mid_ns, _mid_cluster_step) = session
        .snapshot(Some("during-eio".into()))
        .expect("capture keyframe during EIO");

    session
        .set_disk_faults(
            "n0",
            rewind_vmm::disk::DiskFaultConfig {
                seed: 177,
                io_error_ppm: 0,
                ..Default::default()
            },
        )
        .expect("clear io_error_ppm on n0");
    session
        .send_input("n0", b"GO_CLEAR\n".to_vec())
        .expect("release clear phase");

    // Advance until the post-clear readback file exists and record n0's step
    // while n0 is still alive waiting on /dev/hvc0 (strictly between the
    // `during-eio` keyframe and the final post-exit keyframe).
    let _ = wait_for_output(&mut session, "CLEAR_READBACK=disk-fault-baseline");
    let post_clear_step = session
        .status()
        .expect("query cluster status after clear")
        .nodes
        .iter()
        .find(|n| n.name == "n0")
        .expect("n0 in status")
        .step;
    session
        .send_input("n0", b"GO_EXIT\n".to_vec())
        .expect("release exit phase");

    let exited = session
        .wait_exit(Some("n0"), Some(15_000_000_000), None)
        .expect("wait n0 exit");
    assert!(
        exited.exited && exited.exit_code == Some(0),
        "disk_faults_replay failed: {exited:?}"
    );
    let (lines, _) = session
        .logs("n0", rewind_core::cluster_session::LogStream::Output, 0)
        .expect("read n0 logs");
    let out = lines.join("\n");
    assert!(
        out.contains("DISK_FAULTS_REPLAY_OK"),
        "expected DISK_FAULTS_REPLAY_OK:\n{out}"
    );
    let stats = session
        .disk_stats("n0")
        .expect("query disk_stats")
        .expect("n0 disk_stats");
    assert!(
        stats.io_errors_injected >= 1,
        "expected at least one injected EIO in disk_stats: {stats:?}"
    );

    let run = session
        .finish(Some(true), None)
        .expect("finish disk_faults_replay session");
    let replayed = run
        .replay(&tmp.home, CompareMachine::Every)
        .expect("replay disk_faults_replay");
    assert!(
        replayed.identical,
        "set_disk_faults replay diverged: {replayed:?}"
    );
    assert!(
        replayed.keyframes_compared >= 1,
        "expected replay to compare at least one keyframe: {replayed:?}"
    );

    // Seek n0 from the `during-eio` keyframe to `post_clear_step` and inspect
    // `/tmp/readback`: this fails if the keyframe lost the later interactive
    // `SetDiskFaults(io_error_ppm=0)` fault.
    let (mut sought, actual_step) = run
        .seek_node(&tmp.home, "n0", post_clear_step)
        .expect("seek n0 past interactive EIO clear using mid-EIO keyframe");
    let readback = rewind_core::inspect::cat_on_machine(
        &mut sought,
        actual_step,
        None,
        "/tmp/readback",
    )
    .expect("cat /tmp/readback on sought n0");
    match readback {
        rewind_core::inspect::Inspection::Contents(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                text.starts_with("disk-fault-baseline"),
                "unexpected /tmp/readback after keyframe seek past EIO clear: {text:?}"
            );
        }
        other => panic!(
            "expected /tmp/readback after keyframe seek past EIO clear, got {other:?}"
        ),
    }
}

#[test]
fn interactive_finish_with_inflight_packet_past_horizon_replays_identically() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let tmp = TempHome::new("inflight-horizon-replay");
    let n0 = node_spec(
        "n0",
        "10.0.0.1",
        "driver",
        "ping -c 1 -W 5 10.0.0.2 >/dev/null 2>&1 || true; sleep 10",
        0,
        0,
    );
    let n1 = node_spec("n1", "10.0.0.2", "service", "sleep 10", 0, 0);
    let spec = ClusterSpecFile {
        name: "inflight-horizon-replay".into(),
        mem_mib: Some(128),
        cores: Some(1),
        stop_when: Some("driver".into()),
        max_virtual_ms: Some(30_000),
        slice_us: None,
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: Some(500),
            latency_us: None,
            jitter_ms: None,
            jitter_us: None,
            drop_ppm: Some(0),
            duplicate_ppm: Some(0),
            links: Vec::new(),
        },
        faults: Vec::new(),
        nemesis: None,
        nodes: vec![n0, n1],
    };
    let opts = ClusterRunOptions {
        seed: 502,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Take,
        ..ClusterRunOptions::default()
    };
    let mut session = ClusterSession::start(
        tmp.home.clone(),
        &guest,
        &spec,
        PathBuf::from(".").as_path(),
        &opts,
    )
    .expect("start inflight-horizon session");

    // Advance until at least one packet is transmitted (with 500ms latency),
    // then stop mid-flight while all nodes are idle before the 500ms delivery.
    let mut saw_tx = false;
    for _ in 0..40 {
        session
            .advance(Some(50_000_000), None, None)
            .expect("advance 50ms");
        let (evs, _) = session.net_events(0);
        if evs.iter().any(|e| matches!(e, NetEvent::Tx { .. })) {
            saw_tx = true;
            break;
        }
    }
    assert!(saw_tx, "expected at least one transmitted packet before horizon stop");

    let run = session
        .finish(Some(true), None)
        .expect("finish inflight-horizon session");
    let replayed = run
        .replay(&tmp.home, CompareMachine::Every)
        .expect("replay inflight-horizon session");
    assert!(
        replayed.identical,
        "replay must clamp idle-skip to max_virtual_ns at stop_at_step without delivering past-horizon frames: {replayed:?}"
    );
    assert!(
        replayed.keyframes_compared >= 1,
        "expected replay to compare at least one keyframe: {replayed:?}"
    );
}

#[test]
fn recorded_branch_in_place_replays_and_seeks_deterministically() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let tmp = TempHome::new("branch-in-place-replay");

    let n0 = node_spec(
        "n0",
        "10.0.0.1",
        "driver",
        "sleep 0.2; echo post-branch-ok > /tmp/marker; echo MARKER_WRITTEN; read -r _ < /dev/hvc0",
        0,
        0,
    );
    let n1 = node_spec("n1", "10.0.0.2", "service", "sleep 5", 0, 0);
    let spec = ClusterSpecFile {
        name: "branch-in-place-replay".into(),
        mem_mib: Some(128),
        cores: Some(1),
        stop_when: Some("driver".into()),
        max_virtual_ms: Some(10_000),
        slice_us: None,
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: Some(1),
            latency_us: None,
            jitter_ms: None,
            jitter_us: None,
            drop_ppm: Some(0),
            duplicate_ppm: Some(0),
            links: Vec::new(),
        },
        faults: Vec::new(),
        nemesis: None,
        nodes: vec![n0, n1],
    };
    let opts = ClusterRunOptions {
        seed: 77,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Take,
        ..ClusterRunOptions::default()
    };
    let mut session = ClusterSession::start(
        tmp.home.clone(),
        &guest,
        &spec,
        PathBuf::from(".").as_path(),
        &opts,
    )
    .expect("start branch-in-place session");

    // Advance past an initial warm prefix and capture a pre-branch keyframe.
    session
        .advance(None, Some(100_000_000), None)
        .expect("advance to 100ms");
    let _ = session
        .snapshot(Some("pre-branch".into()))
        .expect("capture pre-branch keyframe");

    // Apply a branch_in_place mutation carrying schedule + RNG reseed +
    // BUGGIFY + immediate Pause + delayed Resume (covering dynamic_faults).
    let branch = rewind_vmm::cluster::BranchConfig {
        seed: 24,
        schedule: 23,
        fault_window: 100_000_000..u64::MAX,
        jitter_ns: Some(250_000),
        nemesis: None,
        buggify_enabled: true,
        link_overrides: Vec::new(),
        disk_faults: None,
        force_buggify: Vec::new(),
        faults: vec![rewind_vmm::net::FaultKind::Pause { node: 0 }],
        delayed_faults: vec![(
            150_000_000,
            rewind_vmm::net::FaultKind::Resume { node: 0 },
        )],
    };
    session
        .branch_in_place(&branch)
        .expect("apply branch_in_place");

    // Capture a post-branch keyframe BEFORE the delayed Resume fires so
    // `seek_node` below must restore `dynamic_faults` + branched schedule from
    // this v11 keyframe to wake n0 and write `/tmp/marker`.
    let _ = session
        .snapshot(Some("post-branch-paused".into()))
        .expect("capture post-branch-paused keyframe");

    // Advance until delayed Resume wakes n0 and it writes `/tmp/marker`, then
    // capture n0's exact step while n0 is still alive on /dev/hvc0.
    let mut saw_marker = false;
    for _ in 0..40 {
        session
            .advance(Some(50_000_000), None, None)
            .expect("advance 50ms waiting for MARKER_WRITTEN");
        let (lines, _) = session
            .logs("n0", rewind_core::cluster_session::LogStream::Output, 0)
            .expect("read n0 logs");
        if lines.iter().any(|l| l.contains("MARKER_WRITTEN")) {
            saw_marker = true;
            break;
        }
    }
    assert!(saw_marker, "expected n0 to print MARKER_WRITTEN after delayed Resume");
    let marker_step = session
        .status()
        .expect("query cluster status after MARKER_WRITTEN")
        .nodes
        .iter()
        .find(|n| n.name == "n0")
        .expect("n0 in status")
        .step;

    session
        .send_input("n0", b"GO\n".to_vec())
        .expect("release n0 exit");
    let exited = session
        .wait_exit(Some("n0"), Some(5_000_000_000), None)
        .expect("wait n0 exit");
    assert!(
        exited.exited && exited.exit_code == Some(0),
        "branch_in_place driver failed: {exited:?}"
    );
    let run = session
        .finish(None, None)
        .expect("finish branch-in-place session");

    let replayed = run
        .replay(&tmp.home, CompareMachine::Every)
        .expect("replay branch-in-place session");
    assert!(
        replayed.identical,
        "recorded branch_in_place session must replay bit-for-bit identically: {replayed:?}"
    );
    assert!(
        replayed.keyframes_compared >= 1,
        "expected replay to compare final keyframe after branch_in_place: {replayed:?}"
    );

    // Seek n0 to `marker_step`: restores `post-branch-paused` v11 keyframe,
    // fires the persisted delayed Resume, and reads `/tmp/marker`.
    let (mut machine, actual_step) = run
        .seek_node(&tmp.home, "n0", marker_step)
        .expect("seek n0 post-branch");
    assert!(
        actual_step >= marker_step.saturating_sub(1),
        "expected seek near step {marker_step}, got {actual_step}"
    );
    let marker = rewind_core::inspect::cat_on_machine(
        &mut machine,
        actual_step,
        None,
        "/tmp/marker",
    )
    .expect("cat /tmp/marker after post-branch seek");
    match marker {
        rewind_core::inspect::Inspection::Contents(bytes) => {
            assert_eq!(
                String::from_utf8_lossy(&bytes).trim(),
                "post-branch-ok",
                "post-branch keyframe seek must observe exact branched guest state"
            );
        }
        other => panic!("expected /tmp/marker contents after post-branch seek, got {other:?}"),
    }
}

/// Regression test for `#2729`, `#2730`, and `#2732`: `ClusterSession::rewind`
/// with a `BranchConfig` on a single-node local (`NodeBackend::Local`) cluster
/// must reject nested `ApplyBranch` without poisoning the session, record the
/// step-pinned `FaultKind::ApplyBranch` and immediate branch `NetEvent`s,
/// return the live post-branch `cluster_step`, preserve the new branch schedule
/// in subsequent local keyframes, and replay/seek bit-for-bit identically.
#[test]
fn checkpoint_rewind_with_branch_records_and_replays_deterministically() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let tmp = TempHome::new("checkpoint-rewind-branch-replay");

    let n0 = node_spec(
        "n0",
        "10.0.0.1",
        "driver",
        "sleep 0.2; echo post-rewind-ok > /tmp/marker; echo MARKER_WRITTEN; read -r _ < /dev/hvc0",
        0,
        0,
    );
    let spec = ClusterSpecFile {
        name: "checkpoint-rewind-branch-replay".into(),
        mem_mib: Some(128),
        cores: Some(1),
        stop_when: Some("driver".into()),
        max_virtual_ms: Some(10_000),
        slice_us: None,
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: Some(1),
            latency_us: None,
            jitter_ms: None,
            jitter_us: None,
            drop_ppm: Some(0),
            duplicate_ppm: Some(0),
            links: Vec::new(),
        },
        faults: Vec::new(),
        nemesis: None,
        nodes: vec![n0],
    };
    let opts = ClusterRunOptions {
        seed: 77,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Take,
        ..ClusterRunOptions::default()
    };
    let mut session = ClusterSession::start(
        tmp.home.clone(),
        &guest,
        &spec,
        PathBuf::from(".").as_path(),
        &opts,
    )
    .expect("start local checkpoint-rewind session");

    session
        .advance(None, Some(100_000_000), None)
        .expect("advance to 100ms");
    let (cp_name, cp_ns, cp_step) = session
        .checkpoint(Some("warm".into()))
        .expect("capture in-RAM checkpoint");

    // Advance beyond the checkpoint so rewind actually rewrites dirty pages.
    session
        .advance(Some(50_000_000), None, None)
        .expect("advance past checkpoint");

    // Nested ApplyBranch must be rejected BEFORE mutating or poisoning session.
    let invalid_nested = rewind_vmm::cluster::BranchConfig {
        seed: 5,
        schedule: 7,
        faults: vec![rewind_vmm::net::FaultKind::ApplyBranch {
            branch: Box::new(rewind_vmm::cluster::BranchConfig::default()),
        }],
        ..Default::default()
    };
    assert!(
        session.rewind(&cp_name, Some(&invalid_nested)).is_err(),
        "nested ApplyBranch during checkpoint rewind must fail closed"
    );

    // Valid rewind with a BranchConfig must succeed on the same live session,
    // return live post-branch step (cp_step + 1), and deliver immediate NetEvents.
    let branch = rewind_vmm::cluster::BranchConfig {
        seed: 24,
        schedule: 23,
        fault_window: 100_000_000..u64::MAX,
        jitter_ns: Some(250_000),
        nemesis: None,
        buggify_enabled: true,
        link_overrides: Vec::new(),
        disk_faults: None,
        force_buggify: Vec::new(),
        faults: vec![rewind_vmm::net::FaultKind::Pause { node: 0 }],
        delayed_faults: vec![(
            150_000_000,
            rewind_vmm::net::FaultKind::Resume { node: 0 },
        )],
    };
    let (rewound_ns, rewound_step, _pages) = session
        .rewind(&cp_name, Some(&branch))
        .expect("valid rewind with BranchConfig succeeds after rejected nested call");
    let st = session.status().expect("status after rewind");
    assert_eq!(rewound_ns, cp_ns);
    assert_eq!(rewound_ns, st.cluster_ns);
    assert_eq!(
        rewound_step,
        cp_step + 1,
        "rewind with BranchConfig must return live post-branch step, not stale pre-branch step"
    );
    assert_eq!(rewound_step, st.cluster_step);
    let (net_events, _) = session.net_events(0);
    assert!(
        net_events
            .iter()
            .any(|e| matches!(e, NetEvent::NodePause { node: 0, .. })),
        "rewind with BranchConfig must record immediate branch NetEvents: {net_events:?}"
    );

    // Capture a post-rewind keyframe BEFORE the delayed Resume fires so both
    // the new local active_schedule (#2730) and dynamic_faults are persisted.
    let _ = session
        .snapshot(Some("post-rewind-paused".into()))
        .expect("capture post-rewind-paused keyframe");

    let mut saw_marker = false;
    for _ in 0..40 {
        session
            .advance(Some(50_000_000), None, None)
            .expect("advance 50ms waiting for MARKER_WRITTEN");
        let (lines, _) = session
            .logs("n0", rewind_core::cluster_session::LogStream::Output, 0)
            .expect("read n0 logs");
        if lines.iter().any(|l| l.contains("MARKER_WRITTEN")) {
            saw_marker = true;
            break;
        }
    }
    assert!(
        saw_marker,
        "expected n0 to print MARKER_WRITTEN after delayed Resume"
    );
    let marker_step = session
        .status()
        .expect("query status after MARKER_WRITTEN")
        .nodes
        .iter()
        .find(|n| n.name == "n0")
        .expect("n0 in status")
        .step;

    session
        .send_input("n0", b"GO\n".to_vec())
        .expect("release n0 exit");
    let exited = session
        .wait_exit(Some("n0"), Some(5_000_000_000), None)
        .expect("wait n0 exit");
    assert!(
        exited.exited && exited.exit_code == Some(0),
        "checkpoint-rewind branch driver failed: {exited:?}"
    );
    let run = session
        .finish(None, None)
        .expect("finish checkpoint-rewind session");

    let replayed = run
        .replay(&tmp.home, CompareMachine::Every)
        .expect("replay checkpoint-rewind session");
    assert!(
        replayed.identical,
        "recorded checkpoint-rewind branch session must replay bit-for-bit identically: {replayed:?}"
    );

    let (mut machine, actual_step) = run
        .seek_node(&tmp.home, "n0", marker_step)
        .expect("seek n0 post-rewind");
    assert!(
        actual_step >= marker_step.saturating_sub(1),
        "expected seek near step {marker_step}, got {actual_step}"
    );
    let marker = rewind_core::inspect::cat_on_machine(
        &mut machine,
        actual_step,
        None,
        "/tmp/marker",
    )
    .expect("cat /tmp/marker after post-rewind seek");
    match marker {
        rewind_core::inspect::Inspection::Contents(bytes) => {
            assert_eq!(
                String::from_utf8_lossy(&bytes).trim(),
                "post-rewind-ok",
                "post-rewind keyframe seek must observe exact branched guest state"
            );
        }
        other => panic!("expected /tmp/marker contents after post-rewind seek, got {other:?}"),
    }
}

/// Regression test for the rewind fast-path (`#2998`, `#3008`):
/// - Taking an in-RAM checkpoint after boot must not re-dirty boot pages in
///   `monitor_dirty_pages` (immediate rewind rewrites `<= 16` pages).
/// - Rewinding to checkpoint C across a later snapshot K2 (which cleared
///   `keyframe_dirty_pages`) must still restore dirtiness relative to C's
///   keyframe parent K1, so a delta keyframe K3 taken after rewind preserves
///   pages modified between K1 and C when restored on a fresh machine.
#[test]
fn first_rewind_skips_boot_pages_and_preserves_keyframe_dirty_set() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let tmp = TempHome::new("first-rewind-dirty-split");

    let n0 = node_spec(
        "n0",
        "10.0.0.1",
        "driver",
        "echo BOOT_READY; read -r _ < /dev/hvc0; echo dirty-page-ok > /tmp/dirty_check; echo DIRTY_WRITTEN; read -r _ < /dev/hvc0; echo DONE",
        0,
        0,
    );
    let n1 = node_spec("n1", "10.0.0.2", "service", "sleep 5", 0, 0);
    let spec = ClusterSpecFile {
        name: "first-rewind-dirty-split".into(),
        mem_mib: Some(128),
        cores: Some(1),
        stop_when: Some("driver".into()),
        max_virtual_ms: Some(10_000),
        slice_us: None,
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: Some(1),
            latency_us: None,
            jitter_ms: None,
            jitter_us: None,
            drop_ppm: Some(0),
            duplicate_ppm: Some(0),
            links: Vec::new(),
        },
        faults: Vec::new(),
        nemesis: None,
        nodes: vec![n0, n1],
    };
    let opts = ClusterRunOptions {
        seed: 91,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Take,
        ..ClusterRunOptions::default()
    };
    let mut session = ClusterSession::start(
        tmp.home.clone(),
        &guest,
        &spec,
        PathBuf::from(".").as_path(),
        &opts,
    )
    .expect("start 2-node session");

    let mut boot_ready = false;
    for _ in 0..80 {
        session
            .advance(Some(50_000_000), None, None)
            .expect("advance waiting for BOOT_READY");
        let (lines, _) = session
            .logs("n0", rewind_core::cluster_session::LogStream::Output, 0)
            .expect("read n0 logs");
        if lines.iter().any(|l| l.contains("BOOT_READY")) {
            boot_ready = true;
            break;
        }
    }
    assert!(boot_ready, "expected n0 to print BOOT_READY");

    // K1: baseline keyframe captured BEFORE `/tmp/dirty_check` exists.
    let _ = session
        .snapshot(Some("k1-before-write".into()))
        .expect("capture K1 before file write");

    session
        .send_input("n0", b"WRITE\n".to_vec())
        .expect("trigger /tmp/dirty_check write");
    let mut dirty_written = false;
    for _ in 0..80 {
        session
            .advance(Some(50_000_000), None, None)
            .expect("advance waiting for DIRTY_WRITTEN");
        let (lines, _) = session
            .logs("n0", rewind_core::cluster_session::LogStream::Output, 0)
            .expect("read n0 logs");
        if lines.iter().any(|l| l.contains("DIRTY_WRITTEN")) {
            dirty_written = true;
            break;
        }
    }
    assert!(dirty_written, "expected n0 to print DIRTY_WRITTEN");

    // Checkpoint C captures state where `/tmp/dirty_check` exists relative to K1.
    let (cp_name, cp_ns, cp_step) = session
        .checkpoint(Some("warm".into()))
        .expect("capture warm checkpoint");

    // Rewinding immediately from the checkpoint must only touch the minimal
    // shared/interface pages (<= 16), never the tens of thousands of boot pages.
    let (rewound_ns, rewound_step, first_pages) = session
        .rewind(&cp_name, None)
        .expect("immediate rewind after checkpoint");
    assert_eq!(rewound_ns, cp_ns);
    assert_eq!(rewound_step, cp_step);
    assert!(
        first_pages <= 16,
        "immediate rewind after checkpoint rewrote {first_pages} pages (expected <= 16)"
    );

    // Advance and capture K2 (clearing `keyframe_dirty_pages`) without modifying
    // `/tmp/dirty_check`, then rewind back to C (rolling keyframe parent back
    // to K1) and capture delta keyframe K3.
    session
        .advance(Some(50_000_000), None, None)
        .expect("advance 50ms past checkpoint");
    let _ = session
        .snapshot(Some("k2-clears-bitmap".into()))
        .expect("capture K2 to clear keyframe_dirty_pages");
    let _ = session
        .rewind(&cp_name, None)
        .expect("rewind back to C across K2");
    let _ = session
        .snapshot(Some("k3-delta-after-rewind".into()))
        .expect("capture delta keyframe K3 after rewind");
    let k3_step = session
        .status()
        .expect("query status at K3")
        .nodes
        .iter()
        .find(|n| n.name == "n0")
        .expect("n0 in status")
        .step;

    session
        .send_input("n0", b"GO\n".to_vec())
        .expect("release n0 exit");
    session
        .advance(None, None, None)
        .expect("run cluster to completion");
    let run = session.finish(None, None).expect("finish session");

    // Restore directly from delta keyframe K3 on a fresh machine and verify the
    // bytes written between K1 and C survived across K2 + rewind (#2998, #3008).
    let (mut machine, actual_step) = run
        .seek_node(&tmp.home, "n0", k3_step)
        .expect("seek n0 to post-rewind delta keyframe K3");
    let contents = rewind_core::inspect::cat_on_machine(
        &mut machine,
        actual_step,
        None,
        "/tmp/dirty_check",
    )
    .expect("cat /tmp/dirty_check from restored K3");
    match contents {
        rewind_core::inspect::Inspection::Contents(bytes) => {
            assert_eq!(
                String::from_utf8_lossy(&bytes).trim(),
                "dirty-page-ok",
                "restoring delta K3 after rewinding across K2 must preserve pre-C dirty pages"
            );
        }
        other => panic!("expected /tmp/dirty_check contents from restored K3, got {other:?}"),
    }

    let replayed = run
        .replay(&tmp.home, CompareMachine::Every)
        .expect("replay cluster after checkpoint/rewind");
    assert!(
        replayed.identical,
        "cluster run with clock striding, buffered switches, and checkpoint/rewind must replay identically: {replayed:?}"
    );
}
