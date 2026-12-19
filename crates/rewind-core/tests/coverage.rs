//! The coverage region end to end: a guest program built with the C SDK
//! (`tests/guest/cov_probes.c`) counts probes, draws BUGGIFY and maps its
//! sanitizer edge counters into `/dev/rewind-cov`, and the host reads it
//! straight from guest memory.
//!
//! Tests require `/dev/kvm`, `REWIND_KERNEL`/`REWIND_INITRD` and a C
//! compiler that links static programs (`CC`, else `cc`; `clang` for the
//! sanitizer test), and are skipped without KVM or the guest, as the other
//! cluster tests are.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use rewind_core::cluster::{ClusterRun, ClusterRunOptions, prepare_cluster};
use rewind_core::run::{CompareMachine, Keyframes};
use rewind_core::{Guest, Home};
use rewind_trace::cluster::{ClusterSpecFile, NetworkSpecFile, NodeSpecFile};
use rewind_vmm::cluster::{BranchConfig, Cluster, ClusterObserver, ClusterOutcome, ClusterStop};
use rewind_vmm::coverage::{self, Coverage};
use rewind_vmm::{ClockSource, CpuModel, DirtyLog};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rewind-coverage-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("creating temp dir");
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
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

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Builds `tests/guest/cov_probes.c` static into `root`, with `cc` and the
/// extra flags, as the node's root filesystem.
fn build_program(root: &Path, cc: &str, extra: &[&str]) {
    let sdk = repo().join("sdk/c");
    let mut cmd = Command::new(cc);
    cmd.args(["-static", "-O2", "-o"])
        .arg(root.join("cov_probes"))
        .arg("-I")
        .arg(&sdk)
        .args(extra)
        .arg(repo().join("crates/rewind-core/tests/guest/cov_probes.c"));
    if extra.iter().any(|f| f.starts_with("-fsanitize-coverage")) {
        cmd.arg(sdk.join("rewind-cov.c"));
    }
    let status = cmd.status().unwrap_or_else(|e| panic!("running {cc}: {e}"));
    assert!(
        status.success(),
        "{cc} failed to build cov_probes: {status}"
    );
}

fn spec(root: &Path, args: &[&str]) -> ClusterSpecFile {
    let mut command = vec!["/cov_probes".to_string()];
    command.extend(args.iter().map(|a| a.to_string()));
    ClusterSpecFile {
        name: "coverage-test".into(),
        mem_mib: Some(128),
        cores: Some(1),
        stop_when: Some("driver".into()),
        max_virtual_ms: Some(10_000),
        slice_us: None,
        packages: Vec::new(),
        network: NetworkSpecFile {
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
        nodes: vec![NodeSpecFile {
            name: "n1".into(),
            ip: Some("10.0.0.1".into()),
            root: Some(root.to_path_buf()),
            packages: Vec::new(),
            cwd: None,
            command,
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
    }
}

struct Noop;
impl ClusterObserver for Noop {}

/// A booted one-node cluster running `cov_probes` with `args`.
fn boot(home: &Home, guest: &Guest, cpu: CpuModel, root: &Path, args: &[&str]) -> Cluster {
    let spec = spec(root, args);
    let src = serde_json::to_string(&spec).expect("encoding the spec");
    let opts = ClusterRunOptions {
        seed: 7,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Skip,
        ..ClusterRunOptions::default()
    };
    let mut prep =
        prepare_cluster(home, guest, &spec, Path::new("."), &src, &opts).expect("prepare");
    prep.cluster_config.parallel = false;
    Cluster::boot(prep.cluster_config, DirtyLog::On).expect("boot")
}

fn run_to_end(c: &mut Cluster) -> ClusterOutcome {
    let out = c.run(&mut Noop, None, None).expect("run");
    assert_eq!(out.stop, ClusterStop::Completed);
    out
}

fn node_coverage(c: &Cluster) -> Coverage {
    c.coverage()
        .expect("reading coverage")
        .remove(0)
        .expect("node 1 has a coverage region")
}

/// A probe is a store, not an exit: a hundred thousand of them make exactly
/// the steps one makes, and every one is counted. The one exit probing costs
/// is the file event of a process's first open of `/dev/rewind-cov`, which
/// the same program without probes does not make.
#[test]
fn probes_make_no_exits_and_are_all_counted() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let root = TempDir::new("root");
    build_program(
        &root.0,
        &std::env::var("CC").unwrap_or_else(|_| "cc".into()),
        &[],
    );
    let home_dir = TempDir::new("home");
    let home = Home::at(home_dir.0.join("home")).expect("making a home");

    let mut probed = boot(&home, &guest, cpu, &root.0, &["probe", "100000"]);
    let probed_out = run_to_end(&mut probed);
    let mut once = boot(&home, &guest, cpu, &root.0, &["probe", "1"]);
    let once_out = run_to_end(&mut once);
    let mut plain = boot(&home, &guest, cpu, &root.0, &["plain", "100000"]);
    let plain_out = run_to_end(&mut plain);

    assert_eq!(probed_out.nodes[0].steps, once_out.nodes[0].steps);
    assert_eq!(probed_out.cluster_ns, once_out.cluster_ns);
    assert!(probed_out.nodes[0].steps > plain_out.nodes[0].steps);

    let cov = node_coverage(&probed);
    assert_eq!(
        cov.probes(),
        BTreeMap::from([("loop".to_string(), 100_000), ("seven".to_string(), 14_286)])
    );
    // A program built without sanitizer coverage has no edges.
    assert_eq!(cov.edges, BTreeMap::new());
    // The event log has each bucket "loop" entered, in order, with times
    // that never go back, and logging them made no exit: the steps above
    // match one probe's.
    let loop_hash = coverage::name_hash(b"loop");
    let crossings: Vec<u8> = cov
        .events
        .iter()
        .filter(|e| e.hash == loop_hash)
        .map(|e| e.bucket)
        .collect();
    assert_eq!(crossings, [1, 2, 4, 8, 16, 32, 64, 128]);
    assert!(
        cov.events.windows(2).all(|w| w[0].time_ns <= w[1].time_ns),
        "{:?}",
        cov.events
    );
    assert_eq!(cov.stats.events_dropped, 0);
    assert_eq!(node_coverage(&plain).probes(), BTreeMap::new());
}

/// The region is RAM: a checkpoint holds it, a rewind puts it back, and the
/// run from there counts the same bytes into it again.
#[test]
fn coverage_survives_checkpoint_rewind_and_branch() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let root = TempDir::new("root");
    build_program(
        &root.0,
        &std::env::var("CC").unwrap_or_else(|_| "cc".into()),
        &[],
    );
    let home_dir = TempDir::new("home");
    let home = Home::at(home_dir.0.join("home")).expect("making a home");
    let mut c = boot(&home, &guest, cpu, &root.0, &["phases"]);

    // Probe "phase-a" comes before the first 100 ms sleep, wherever the job
    // starts; stop between it and "phase-b".
    let mut at_a = None;
    for ms in (10..2_000).step_by(10) {
        assert_eq!(
            c.run(&mut Noop, Some(ms * 1_000_000), None)
                .expect("run")
                .stop,
            ClusterStop::Paused
        );
        let probes = node_coverage(&c).probes();
        if probes.contains_key("phase-a") {
            assert_eq!(probes, BTreeMap::from([("phase-a".to_string(), 1)]));
            at_a = Some(ms);
            break;
        }
    }
    assert!(at_a.is_some(), "phase-a never probed");
    let before = node_coverage(&c);
    let cp = c.checkpoint().expect("checkpoint");

    run_to_end(&mut c);
    let all = node_coverage(&c);
    let three = BTreeMap::from([
        ("phase-a".to_string(), 1),
        ("phase-b".to_string(), 1),
        ("phase-c".to_string(), 1),
    ]);
    assert_eq!(all.probes(), three);

    c.rewind(cp).expect("rewind");
    assert_eq!(node_coverage(&c), before);
    run_to_end(&mut c);
    assert_eq!(node_coverage(&c), all);

    // A branch with another seed keeps what was counted before its step.
    c.rewind_with_branch(
        cp,
        &BranchConfig {
            seed: 99,
            schedule: 3,
            ..BranchConfig::default()
        },
    )
    .expect("branch");
    assert_eq!(node_coverage(&c).probes(), before.probes());
    run_to_end(&mut c);
    assert_eq!(node_coverage(&c).probes(), three);
}

/// Two recordings of the same inputs leave the same probes in their
/// manifests, and a replay, which compares every page of the machine at its
/// keyframes, the region's included, is identical.
#[test]
fn coverage_is_identical_across_replays() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let root = TempDir::new("root");
    build_program(
        &root.0,
        &std::env::var("CC").unwrap_or_else(|_| "cc".into()),
        &[],
    );
    let home_dir = TempDir::new("home");
    let home = Home::at(home_dir.0.join("home")).expect("making a home");
    let spec = spec(&root.0, &["phases"]);
    let src = serde_json::to_string(&spec).expect("encoding the spec");
    let opts = ClusterRunOptions {
        seed: 3,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Take,
        ..ClusterRunOptions::default()
    };
    let prep = prepare_cluster(&home, &guest, &spec, Path::new("."), &src, &opts).expect("prepare");
    let run = ClusterRun::record(&home, &prep, Keyframes::Take, false, None).expect("record");
    assert_eq!(
        run.manifest.probes,
        BTreeMap::from([
            ("phase-a".to_string(), 1),
            ("phase-b".to_string(), 1),
            ("phase-c".to_string(), 1),
        ])
    );
    let replayed = run.replay(&home, CompareMachine::Every).expect("replay");
    assert!(replayed.identical, "replay diverged: {replayed:?}");
    assert!(replayed.keyframes_compared >= 1);
}

/// BUGGIFY draws in the guest: nothing fires while it is off, a branch that
/// turns it on fires the same calls every time for one seed, and forcing a
/// site off stops it firing.
#[test]
fn buggify_draws_in_the_guest_without_the_host() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let root = TempDir::new("root");
    build_program(
        &root.0,
        &std::env::var("CC").unwrap_or_else(|_| "cc".into()),
        &[],
    );
    let home_dir = TempDir::new("home");
    let home = Home::at(home_dir.0.join("home")).expect("making a home");
    let mut c = boot(&home, &guest, cpu, &root.0, &["buggify", "16000"]);
    let cp = c.checkpoint().expect("checkpoint at boot");

    run_to_end(&mut c);
    let off = node_coverage(&c);
    assert_eq!(off.buggify_sites(), BTreeMap::new());

    let on = BranchConfig {
        seed: 5,
        buggify_enabled: true,
        ..BranchConfig::default()
    };
    let mut drawn = Vec::new();
    for _ in 0..2 {
        c.rewind_with_branch(cp, &on).expect("branch");
        run_to_end(&mut c);
        drawn.push(node_coverage(&c));
    }
    assert_eq!(drawn[0], drawn[1]);
    let sites = drawn[0].buggify_sites();
    assert_eq!(sites.len(), 16);
    let active: Vec<&String> = sites.iter().filter(|(_, a)| **a).map(|(n, _)| n).collect();
    // The branch's seed is mixed into the switch's, which the region holds;
    // each site's activation is the monitor's draw under it.
    let seed = drawn[0].buggify.seed;
    assert!(drawn[0].buggify.enabled);
    for (name, is_active) in &sites {
        let h = coverage::name_hash(name.as_bytes());
        let expect = coverage::draw_hits(
            coverage::buggify_draw(seed, h, 0),
            coverage::DEFAULT_ACTIVATE_PPM,
        );
        assert_eq!(*is_active, expect, "site {name}");
    }
    assert!(!active.is_empty(), "seed 5 activates no site of 16");
    let calls: u64 = drawn[0].sites.values().map(|s| s.calls).sum();
    assert_eq!(calls, 1000 * active.len() as u64);
}

/// Sanitizer edge counters land in the region: the shim maps a run of the
/// counter space over the binary's page-aligned counter section, a module
/// of its own, and without the linker script it maps only the section's
/// whole pages and says how much it lost.
#[test]
fn sanitizer_edge_counters_land_in_the_region() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let ld = repo().join("sdk/c/rewind-cov.ld");
    let ld_arg = format!("-Wl,-T,{}", ld.display());
    let flags = [
        "-fsanitize-coverage=inline-8bit-counters,pc-table",
        "-fno-sanitize-link-runtime",
    ];

    let aligned = TempDir::new("root-aligned");
    build_program(&aligned.0, "clang", &[flags[0], flags[1], &ld_arg]);
    let home_dir = TempDir::new("home");
    let home = Home::at(home_dir.0.join("home")).expect("making a home");
    let mut c = boot(&home, &guest, cpu, &aligned.0, &["probe", "10"]);
    run_to_end(&mut c);
    let cov = node_coverage(&c);
    assert_eq!(cov.stats.sancov_modules, 1);
    assert_eq!(cov.stats.sancov_partial, 0);
    assert_eq!(cov.stats.sancov_lost, 0);
    assert_eq!(cov.edges.len(), 1, "one module");
    let edges = cov.edges_reached();
    assert!(edges > 10, "only {edges} edges counted");
    // The probes count apart from the edges.
    assert_eq!(cov.probes()["loop"], 10);

    // Bool flags, which never wrap, land the same way.
    let bools = TempDir::new("root-bools");
    build_program(
        &bools.0,
        "clang",
        &[
            "-fsanitize-coverage=inline-bool-flag,pc-table",
            flags[1],
            &ld_arg,
        ],
    );
    let mut c = boot(&home, &guest, cpu, &bools.0, &["probe", "10"]);
    run_to_end(&mut c);
    let cov = node_coverage(&c);
    assert_eq!(
        (
            cov.stats.sancov_modules,
            cov.stats.sancov_partial,
            cov.stats.sancov_lost
        ),
        (1, 0, 0)
    );
    let flags_set = cov.edges_reached();
    assert!(flags_set > 10, "only {flags_set} edge flags set");
    assert!(
        cov.edges.values().flatten().all(|c| *c <= 1),
        "a bool flag counted past 1"
    );

    let unaligned = TempDir::new("root-unaligned");
    build_program(&unaligned.0, "clang", &flags);
    let mut c = boot(&home, &guest, cpu, &unaligned.0, &["probe", "10"]);
    run_to_end(&mut c);
    let cov = node_coverage(&c);
    assert_eq!(cov.stats.sancov_modules, 1);
    assert_eq!(cov.stats.sancov_partial, 1);
    assert!(cov.stats.sancov_lost > 0);
}

/// A branch applied in place where a checkpoint was taken is the branch a
/// rewind to that checkpoint makes, and a lineage of branches applied in
/// place along a run goes the same way every time it is run from the root.
#[test]
fn a_lineage_branched_in_place_repeats_exactly() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let root = TempDir::new("root");
    build_program(
        &root.0,
        &std::env::var("CC").unwrap_or_else(|_| "cc".into()),
        &[],
    );
    let home_dir = TempDir::new("home");
    let home = Home::at(home_dir.0.join("home")).expect("making a home");
    let mut c = boot(&home, &guest, cpu, &root.0, &["phases"]);
    assert_eq!(
        c.run(&mut Noop, Some(20_000_000), None)
            .expect("run to the root")
            .stop,
        ClusterStop::Paused
    );
    let cp = c.checkpoint().expect("root checkpoint");
    let b1 = BranchConfig {
        seed: 11,
        schedule: 5,
        ..BranchConfig::default()
    };
    let b2 = BranchConfig {
        seed: 12,
        schedule: 6,
        ..BranchConfig::default()
    };

    c.rewind_with_branch(cp, &b1).expect("branch by rewind");
    let by_rewind = run_to_end(&mut c);
    let cov_by_rewind = node_coverage(&c);
    c.rewind(cp).expect("rewind");
    c.branch_in_place(&b1).expect("branch in place");
    let in_place = run_to_end(&mut c);
    assert_eq!(in_place.nodes, by_rewind.nodes);
    assert_eq!(in_place.cluster_step, by_rewind.cluster_step);
    assert_eq!(node_coverage(&c), cov_by_rewind);

    let mut lineage = || {
        c.rewind(cp).expect("rewind");
        c.branch_in_place(&b1).expect("first step");
        assert_eq!(
            c.run(&mut Noop, Some(150_000_000), None)
                .expect("run to the second step")
                .stop,
            ClusterStop::Paused
        );
        c.branch_in_place(&b2).expect("second step");
        let out = run_to_end(&mut c);
        (out.nodes, out.cluster_ns, node_coverage(&c))
    };
    let first = lineage();
    let second = lineage();
    assert_eq!(first, second);

    // A checkpoint at the second step's moment, as an explore worker keeps
    // one: the run from it is the run the replay from the root was.
    c.rewind(cp).expect("rewind");
    c.branch_in_place(&b1).expect("first step");
    c.run(&mut Noop, Some(150_000_000), None)
        .expect("run to the second step");
    let fork = c.checkpoint().expect("checkpoint at the fork");
    for _ in 0..2 {
        c.rewind(fork).expect("rewind to the fork");
        c.branch_in_place(&b2).expect("second step");
        let out = run_to_end(&mut c);
        assert_eq!((out.nodes, out.cluster_ns, node_coverage(&c)), first);
    }

    // It can go once the cluster is elsewhere, and is gone; the checkpoint
    // the cluster last rewound to cannot, and the rejected release must leave
    // the root completely intact and rewindable.
    c.rewind(cp).expect("rewind");
    assert!(c.release_checkpoint(cp).is_err(), "the root is the anchor");
    c.rewind(cp)
        .expect("rejected release must leave root rewindable");
    c.release_checkpoint(fork).expect("release the fork");
    assert!(c.rewind(fork).is_err(), "a released checkpoint");
    assert!(c.release_checkpoint(fork).is_err(), "released already");
    c.branch_in_place(&b1).expect("first step");
    c.run(&mut Noop, Some(150_000_000), None)
        .expect("run to the second step");
    c.branch_in_place(&b2).expect("second step");
    let out = run_to_end(&mut c);
    assert_eq!((out.nodes, out.cluster_ns, node_coverage(&c)), first);

    // Prefix checkpoint reuse: rewind to an earlier mid-branch checkpoint
    // (`fork_early` at 100 ms) without re-branching, advance to 150 ms, take a
    // nested child checkpoint (`fork_mid`), and verify both bit-identical
    // execution and leaf-only checkpoint release.
    c.rewind(cp).expect("rewind to root");
    c.branch_in_place(&b1).expect("first step");
    c.run(&mut Noop, Some(100_000_000), None)
        .expect("run to 100 ms");
    let fork_early = c.checkpoint().expect("checkpoint at 100 ms");

    c.rewind(fork_early).expect("rewind to 100 ms");
    c.run(&mut Noop, Some(150_000_000), None)
        .expect("advance from 100 ms to 150 ms");
    let fork_mid = c.checkpoint().expect("nested checkpoint at 150 ms");
    assert!(
        !c.can_release_checkpoint(fork_early),
        "parent checkpoint under fork_mid cannot be released"
    );
    assert!(
        !c.can_release_checkpoint(fork_mid),
        "anchor checkpoint cannot be released"
    );
    c.branch_in_place(&b2).expect("second step");
    let resumed = run_to_end(&mut c);
    assert_eq!((resumed.nodes, resumed.cluster_ns, node_coverage(&c)), first);

    // Rewinding back to root makes the leaf `fork_mid` releasable first, and
    // once `fork_mid` is gone its parent `fork_early` becomes releasable too.
    c.rewind(cp).expect("rewind to root");
    assert!(c.can_release_checkpoint(fork_mid));
    assert!(!c.can_release_checkpoint(fork_early));
    c.release_checkpoint(fork_mid).expect("release child leaf");
    assert!(c.can_release_checkpoint(fork_early));
    c.release_checkpoint(fork_early)
        .expect("release former parent leaf");
}

/// Finding #1282 & #1291: every backend stamps cluster virtual time directly
/// into `HDR_NOW_NS` before each slice, so probe timestamps are non-zero and
/// subsequent `StepClock` / `SetClockDrift` faults never rewrite historical
/// probe crossing times.
#[test]
fn clock_step_and_drift_preserve_earlier_probe_timestamps() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let root = TempDir::new("root-clock");
    build_program(
        &root.0,
        &std::env::var("CC").unwrap_or_else(|_| "cc".into()),
        &[],
    );
    let home_dir = TempDir::new("home-clock");
    let home = Home::at(home_dir.0.join("home")).expect("making a home");
    let mut c = boot(&home, &guest, cpu, &root.0, &["phases"]);
    let phase_a = coverage::name_hash(b"phase-a");

    // Advance until `phase-a` is logged.
    let mut t_before = None;
    for step in 1..=40u64 {
        let out = c
            .run(&mut Noop, Some(step * 25_000_000), None)
            .expect("run slice");
        let crossings = node_coverage(&c).first_crossings();
        if let Some(&t) = crossings.get(&(phase_a, coverage::bucket(1))) {
            t_before = Some(t);
            break;
        }
        if out.stop != ClusterStop::Paused {
            break;
        }
    }
    let t_before = t_before.expect("phase-a crossing logged");
    assert!(t_before > 0, "probe timestamp must be stamped non-zero");

    // Apply a large forward clock step and clock drift, then run to completion.
    c.apply_fault_now(
        &rewind_vmm::net::FaultKind::StepClock {
            node: 0,
            delta_ns: 500_000_000,
        },
        &mut Noop,
    )
    .expect("step clock");
    c.apply_fault_now(
        &rewind_vmm::net::FaultKind::SetClockDrift {
            node: 0,
            drift_ppm: 200_000,
        },
        &mut Noop,
    )
    .expect("set clock drift");
    run_to_end(&mut c);

    let crossings_after = node_coverage(&c).first_crossings();
    assert_eq!(
        crossings_after.get(&(phase_a, coverage::bucket(1))),
        Some(&t_before),
        "clock faults must not rewrite earlier probe timestamps"
    );
}

/// Findings #1283, #1284, #1285, #1286: checkpoints taken before and after a
/// node crash/restart belong to distinct boots; rewinding restores each boot's
/// exact CPU/RAM/metadata, releasing a parked boot's last checkpoint drops
/// that boot's VM, and `Machine::rewind_local` rejects a released leaf.
#[cfg(target_os = "linux")]
#[test]
fn cached_fork_across_node_restart_restores_each_boot_and_releases_cleanly() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let root_dir = TempDir::new("root-reboot");
    build_program(
        &root_dir.0,
        &std::env::var("CC").unwrap_or_else(|_| "cc".into()),
        &[],
    );
    let home_dir = TempDir::new("home-reboot");
    let home = Home::at(home_dir.0.join("home")).expect("making a home");
    let mut c = boot(&home, &guest, cpu, &root_dir.0, &["phases"]);

    // Boot 1: reach a warm point and take `root` checkpoint.
    assert_eq!(
        c.run(&mut Noop, Some(20_000_000), None)
            .expect("boot 1 warm")
            .stop,
        ClusterStop::Paused
    );
    assert_eq!(c.node_boot_count(0), 1);
    let root_cp = c.checkpoint().expect("boot 1 root checkpoint");
    let root_ram = c.ram_hashes().expect("root ram hash");

    // Crash boot 1 and restart into boot 2, run, and take `fork` checkpoint.
    c.apply_fault_now(&rewind_vmm::net::FaultKind::Crash { node: 0 }, &mut Noop)
        .expect("crash node 0");
    c.apply_fault_now(&rewind_vmm::net::FaultKind::Restart { node: 0 }, &mut Noop)
        .expect("restart node 0");
    assert_eq!(c.node_boot_count(0), 2);
    assert_eq!(
        c.run(&mut Noop, Some(c.cluster_ns() + 20_000_000), None)
            .expect("boot 2 warm")
            .stop,
        ClusterStop::Paused
    );
    let fork_cp = c.checkpoint().expect("boot 2 fork checkpoint");
    let fork_ram = c.ram_hashes().expect("fork ram hash");
    assert_ne!(root_ram, fork_ram, "boot 1 and boot 2 RAM must differ");

    // Rewind to boot 2 fork while boot 2 is active, then to boot 1 root, then
    // back to boot 2 fork: each must restore its own boot's RAM & boot_count.
    c.rewind(fork_cp).expect("rewind to boot 2 fork");
    assert_eq!(c.node_boot_count(0), 2);
    assert_eq!(c.ram_hashes().expect("fork ram after rewind"), fork_ram);

    c.rewind(root_cp).expect("rewind to boot 1 root");
    assert_eq!(c.node_boot_count(0), 1);
    assert_eq!(c.ram_hashes().expect("root ram after rewind"), root_ram);

    c.rewind(fork_cp).expect("rewind back to boot 2 fork");
    assert_eq!(c.node_boot_count(0), 2);
    assert_eq!(c.ram_hashes().expect("fork ram second rewind"), fork_ram);

    // Return to boot 1 root: rejected release of active root must not break it;
    // releasing parked boot 2 fork succeeds and drops boot 2's parked VM.
    c.rewind(root_cp).expect("return to boot 1 root");
    assert!(c.release_checkpoint(root_cp).is_err());
    c.rewind(root_cp)
        .expect("root remains rewindable after rejected release");
    c.release_checkpoint(fork_cp)
        .expect("releasing parked boot 2 fork succeeds");
    assert!(c.rewind(fork_cp).is_err(), "released fork cannot rewind");
    assert!(
        c.release_checkpoint(fork_cp).is_err(),
        "already released fork cannot release again"
    );

    // Verify Machine::rewind_local directly rejects a released leaf (#1285).
    let mut m = c.take_node_machine(0).expect("take boot 1 machine");
    let base = m.checkpoint().expect("take base checkpoint");
    let leaf = m.checkpoint().expect("take leaf checkpoint");
    m.rewind_local(base).expect("rewind to base");
    m.release_checkpoint(leaf).expect("release leaf");
    assert!(
        m.rewind_local(leaf).is_err(),
        "Machine::rewind_local must reject a released checkpoint"
    );
}

/// Finding #1348: sibling branches that both rewind to boot 1 and restart into
/// boot 2 receive distinct monotonic `vm_gen`s so rewinding branch A while
/// branch B is active restores branch A's exact CPU/RAM rather than B's.
#[test]
fn sibling_reboots_keep_distinct_vm_gens_across_rewind() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let root_dir = TempDir::new("root-sibling-reboot");
    build_program(
        &root_dir.0,
        &std::env::var("CC").unwrap_or_else(|_| "cc".into()),
        &[],
    );
    let home_dir = TempDir::new("home-sibling-reboot");
    let home = Home::at(home_dir.0.join("home")).expect("making a home");
    let mut c = boot(&home, &guest, cpu, &root_dir.0, &["phases"]);

    // Boot 1 (vm_gen 1): warm up and take `root_cp`.
    assert_eq!(
        c.run(&mut Noop, Some(20_000_000), None)
            .expect("boot 1 warm")
            .stop,
        ClusterStop::Paused
    );
    assert_eq!(c.node_boot_count(0), 1);
    assert_eq!(c.node_vm_gens(), vec![1]);
    let root_cp = c.checkpoint().expect("root checkpoint");
    let root_ram = c.ram_hashes().expect("root ram");

    // Branch A: crash + restart into boot 2 (vm_gen 2), run 20ms, checkpoint A.
    c.apply_fault_now(&rewind_vmm::net::FaultKind::Crash { node: 0 }, &mut Noop)
        .expect("crash A");
    c.apply_fault_now(&rewind_vmm::net::FaultKind::Restart { node: 0 }, &mut Noop)
        .expect("restart A");
    assert_eq!(c.node_boot_count(0), 2);
    assert_eq!(c.node_vm_gens(), vec![2]);
    let branch_a = BranchConfig {
        seed: 101,
        ..Default::default()
    };
    c.branch_in_place(&branch_a).expect("branch A");
    assert_eq!(
        c.run(&mut Noop, Some(c.cluster_ns() + 20_000_000), None)
            .expect("run A")
            .stop,
        ClusterStop::Paused
    );
    let cp_a = c.checkpoint().expect("checkpoint A");
    let ram_a = c.ram_hashes().expect("ram A");

    // Rewind to root (boot 1, vm_gen 1), then Branch B: crash + restart into
    // boot 2 (vm_gen 3!), run 30ms with a different seed, checkpoint B.
    c.rewind(root_cp).expect("rewind to root");
    assert_eq!(c.node_boot_count(0), 1);
    assert_eq!(c.node_vm_gens(), vec![1]);
    assert_eq!(c.ram_hashes().expect("root ram check"), root_ram);

    c.apply_fault_now(&rewind_vmm::net::FaultKind::Crash { node: 0 }, &mut Noop)
        .expect("crash B");
    c.apply_fault_now(&rewind_vmm::net::FaultKind::Restart { node: 0 }, &mut Noop)
        .expect("restart B");
    assert_eq!(c.node_boot_count(0), 2);
    assert_eq!(c.node_vm_gens(), vec![3]);
    let branch_b = BranchConfig {
        seed: 202,
        ..Default::default()
    };
    c.branch_in_place(&branch_b).expect("branch B");
    assert_eq!(
        c.run(&mut Noop, Some(c.cluster_ns() + 30_000_000), None)
            .expect("run B")
            .stop,
        ClusterStop::Paused
    );
    let cp_b = c.checkpoint().expect("checkpoint B");
    let ram_b = c.ram_hashes().expect("ram B");
    assert_ne!(ram_a, ram_b, "sibling boots A and B must have distinct RAM");

    // Rewind to A while B (same boot_count == 2!) is active: must restore A's
    // exact vm_gen and RAM, NOT B's.
    c.rewind(cp_a).expect("rewind to sibling A while B is active");
    assert_eq!(c.node_boot_count(0), 2);
    assert_eq!(c.node_vm_gens(), vec![2]);
    assert_eq!(c.ram_hashes().expect("ram after rewind to A"), ram_a);

    // Rewind back to B while A is active: must restore B's exact vm_gen and RAM.
    c.rewind(cp_b).expect("rewind to sibling B while A is active");
    assert_eq!(c.node_boot_count(0), 2);
    assert_eq!(c.node_vm_gens(), vec![3]);
    assert_eq!(c.ram_hashes().expect("ram after rewind to B"), ram_b);

    // Return to root and release both sibling branches cleanly.
    c.rewind(root_cp).expect("return to root");
    c.release_checkpoint(cp_a).expect("release A");
    c.release_checkpoint(cp_b).expect("release B");
    assert!(c.rewind(cp_a).is_err());
    assert!(c.rewind(cp_b).is_err());
    c.rewind(root_cp).expect("root still rewindable");
}

/// Finding #1354: taking and releasing 500 checkpoints on a live KVM cluster
/// keeps both cluster and machine checkpoint maps bounded at size 1 (root only)
/// and permanently rejects released checkpoint IDs.
#[test]
fn sparse_checkpoint_tables_stay_bounded_over_500_cycles() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let root_dir = TempDir::new("root-sparse-500");
    build_program(
        &root_dir.0,
        &std::env::var("CC").unwrap_or_else(|_| "cc".into()),
        &[],
    );
    let home_dir = TempDir::new("home-sparse-500");
    let home = Home::at(home_dir.0.join("home")).expect("making a home");
    let mut c = boot(&home, &guest, cpu, &root_dir.0, &["phases"]);
    assert_eq!(
        c.run(&mut Noop, Some(15_000_000), None)
            .expect("warm up")
            .stop,
        ClusterStop::Paused
    );
    let root_cp = c.checkpoint().expect("root checkpoint");
    let mut released = Vec::with_capacity(500);
    for _ in 0..500 {
        let fork = c.checkpoint().expect("take fork");
        c.rewind(root_cp).expect("rewind to root");
        c.release_checkpoint(fork).expect("release fork");
        released.push(fork);
    }
    assert_eq!(c.live_checkpoint_count(), 1);
    assert_eq!(c.local_checkpoint_table_sizes(0), Some((1, 1, 0)));
    for old in released {
        assert!(c.rewind(old).is_err());
        assert!(c.release_checkpoint(old).is_err());
    }
    c.rewind(root_cp).expect("root remains rewindable");
}

/// `REWIND_PROBE_MAX` makes zero exits beyond opening `/dev/rewind-cov`,
/// tracks the exact peak value, and stays separate from a regular probe of the
/// same name.
#[test]
fn max_probes_make_no_exits_and_track_peak() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let root = TempDir::new("root");
    build_program(
        &root.0,
        &std::env::var("CC").unwrap_or_else(|_| "cc".into()),
        &[],
    );
    let home_dir = TempDir::new("home");
    let home = Home::at(home_dir.0.join("home")).expect("making a home");

    let mut big = boot(&home, &guest, cpu, &root.0, &["max", "100000"]);
    let big_out = run_to_end(&mut big);
    let mut one = boot(&home, &guest, cpu, &root.0, &["max", "1"]);
    let one_out = run_to_end(&mut one);

    assert_eq!(big_out.nodes[0].steps, one_out.nodes[0].steps);
    assert_eq!(big_out.cluster_ns, one_out.cluster_ns);

    let cov = node_coverage(&big);
    assert_eq!(cov.probes(), BTreeMap::from([("loop".to_string(), 1)]));
    assert_eq!(
        cov.max_probes(),
        BTreeMap::from([("loop".to_string(), 99_999)])
    );
    let site = &cov.sites[&coverage::max_hash(b"loop")];
    assert!(site.calls > 0, "max probe must stamp slice time");
    assert_eq!(site.calls, cov.events[0].time_ns);
}

/// A program built with the C SDK names every site it has in its
/// `rewind_sites` section, so the host can list them without running it.
/// (Guest programs are Linux ELF; the host's compiler makes one only there.)
#[cfg(target_os = "linux")]
#[test]
fn the_binary_names_its_sites() {
    let root = TempDir::new("root");
    build_program(
        &root.0,
        &std::env::var("CC").unwrap_or_else(|_| "cc".into()),
        &[],
    );
    let elf = fs::read(root.0.join("cov_probes")).expect("reading the program");
    let sites = rewind_core::coverage::sites_in_elf(&elf).expect("an ELF");
    let mut expect: Vec<(u8, String)> = ["loop", "phase-a", "phase-b", "phase-c", "seven"]
        .iter()
        .map(|n| (coverage::KIND_PROBE, n.to_string()))
        .chain([(coverage::KIND_MAX, "loop".to_string())])
        .chain((0..16).map(|i| (coverage::KIND_BUGGIFY, format!("site-{i}"))))
        .collect();
    expect.sort();
    assert_eq!(sites, expect);
}

/// Finding #1358: rebooting after 3 hits of probe "loop" seeds the probe's
/// hit count into boot 2's `/dev/rewind-cov`, so boot 2's 5 additional hits
/// produce cumulative count 8 (no double-counting) and log exact interior
/// bucket crossings (bucket 4..=7 on boot 2's 1st hit, bucket 8..=15 on boot
/// 2's 5th hit).
#[test]
fn reboot_seeds_probe_sites_for_exact_interior_bucket_timestamps() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let root = TempDir::new("root-seed-reboot");
    build_program(
        &root.0,
        &std::env::var("CC").unwrap_or_else(|_| "cc".into()),
        &[],
    );
    let home_dir = TempDir::new("home-seed-reboot");
    let home = Home::at(home_dir.0.join("home")).expect("making a home");
    let mut c = boot(&home, &guest, cpu, &root.0, &["paced", "5", "40"]);

    // Run boot 1 in 10ms slices until "loop" has been hit exactly 3 times.
    let mut reached_three = false;
    for step in 1..=200u64 {
        let out = c
            .run(&mut Noop, Some(step * 10_000_000), None)
            .expect("boot 1 slice");
        assert_eq!(out.stop, ClusterStop::Paused);
        if node_coverage(&c).probes().get("loop") == Some(&3) {
            reached_three = true;
            break;
        }
    }
    assert!(reached_three, "boot 1 never reached 3 hits of probe 'loop'");

    // Crash and restart node 0 into boot 2.
    let restart_ns = c.cluster_ns();
    c.apply_fault_now(&rewind_vmm::net::FaultKind::Crash { node: 0 }, &mut Noop)
        .expect("crash node 0");
    c.apply_fault_now(&rewind_vmm::net::FaultKind::Restart { node: 0 }, &mut Noop)
        .expect("restart node 0");
    assert_eq!(c.node_boot_count(0), 2);

    // Boot 2 runs `paced 5 40` from the start (5 more hits -> cumulative 8).
    let out = run_to_end(&mut c);
    let cov = node_coverage(&c);
    assert_eq!(
        cov.probes().get("loop"),
        Some(&8),
        "expected 3 + 5 = 8 cumulative hits without double-counting"
    );

    let loop_hash = coverage::name_hash(b"loop");
    let crossings = cov.first_crossings();
    let t1 = *crossings
        .get(&(loop_hash, coverage::bucket(1)))
        .expect("bucket 1 crossing");
    let t2 = *crossings
        .get(&(loop_hash, coverage::bucket(2)))
        .expect("bucket 2 crossing");
    let t3 = *crossings
        .get(&(loop_hash, coverage::bucket(3)))
        .expect("bucket 3 crossing");
    let t4 = *crossings
        .get(&(loop_hash, coverage::bucket(4)))
        .expect("bucket 4..=7 crossing");
    let t8 = *crossings
        .get(&(loop_hash, coverage::bucket(8)))
        .expect("bucket 8..=15 interior crossing must be logged");

    assert!(t1 <= t2 && t2 <= t3 && t3 <= restart_ns, "{crossings:?}");
    assert!(
        t4 >= restart_ns,
        "bucket 4..=7 must be logged in boot 2 (restart_ns={restart_ns}, t4={t4})"
    );
    // 4 sleeps of 40ms separate boot 2's 1st hit (cum 4) and 5th hit (cum 8).
    // `HDR_NOW_NS` is stamped with each slice's horizon (`<= out.cluster_ns + slice_ns`).
    assert!(
        t8 >= t4 + 120_000_000 && t8 <= out.cluster_ns + 2_000_000,
        "bucket 8..=15 timestamp {t8} out of expected range [{}..={}]",
        t4 + 120_000_000,
        out.cluster_ns + 2_000_000
    );
}

/// Finding #1363: a pre-populated abandoned `MODULE_CLAIMING` slot in
/// `/dev/rewind-cov` must not hang a subsequent C sancov binary; it recovers
/// the slot under the byte-1 POSIX lock and maps its counters cleanly.
#[test]
fn c_sancov_recovers_abandoned_module_claim_slot() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let ld = repo().join("sdk/c/rewind-cov.ld");
    let ld_arg = format!("-Wl,-T,{}", ld.display());
    let flags = [
        "-fsanitize-coverage=inline-8bit-counters,pc-table",
        "-fno-sanitize-link-runtime",
    ];
    let root = TempDir::new("root-abandoned-mod");
    build_program(&root.0, "clang", &[flags[0], flags[1], &ld_arg]);
    let home_dir = TempDir::new("home-abandoned-mod");
    let home = Home::at(home_dir.0.join("home")).expect("making a home");

    let mut c = boot(&home, &guest, cpu, &root.0, &["probe", "10"]);
    let boot_cp = c.checkpoint().expect("checkpoint before guest starts");
    run_to_end(&mut c);
    let cov1 = node_coverage(&c);
    let (&module_key, _) = cov1
        .edges
        .iter()
        .next()
        .expect("instrumented binary registers a sancov module");

    // Rewind to pre-start and inject an abandoned MODULE_CLAIMING entry for
    // `module_key` in slot 0.
    c.rewind(boot_cp).expect("rewind to boot");
    c.write_node_coverage_region(0, coverage::MODULES_OFFSET, &module_key.to_le_bytes())
        .expect("write abandoned MOD_KEY");
    c.write_node_coverage_region(
        0,
        coverage::MODULES_OFFSET + coverage::MOD_STATE,
        &coverage::MODULE_CLAIMING.to_le_bytes(),
    )
    .expect("write abandoned MODULE_CLAIMING");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let out = c
        .run(&mut Noop, None, Some(deadline))
        .expect("run with abandoned module slot");
    assert_eq!(
        out.stop,
        ClusterStop::Completed,
        "guest must recover abandoned MODULE_CLAIMING slot instead of hanging"
    );
    let cov2 = node_coverage(&c);
    assert!(cov2.edges.contains_key(&module_key));
    assert!(cov2.edges_reached() > 10);

    // Finding #1420: `write_node_coverage_region` must NOT destroy live
    // checkpoints (on macOS HVF or Linux KVM), so rewinding to `boot_cp`
    // continues to succeed cleanly.
    c.rewind(boot_cp)
        .expect("boot_cp must remain rewindable after write_node_coverage_region");
}

/// Finding #1427: rewinding a `ClusterSession` to a sibling checkpoint after
/// exploring a different branch must restore the target branch's exact trace
/// records and verdict (zero contamination from the other branch).
#[test]
fn sibling_session_rewind_preserves_target_branch_trace() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let root = TempDir::new("root-sibling-session");
    build_program(
        &root.0,
        &std::env::var("CC").unwrap_or_else(|_| "cc".into()),
        &[],
    );
    let home_dir = TempDir::new("home-sibling-session");
    let home = Home::at(home_dir.0.join("home")).expect("making a home");
    let cluster_spec = spec(&root.0, &["sibling-branch"]);
    let opts = ClusterRunOptions {
        seed: 7,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Take,
        ..ClusterRunOptions::default()
    };
    let mut session = rewind_core::cluster_session::ClusterSession::start(
        home,
        &guest,
        &cluster_spec,
        Path::new("."),
        &opts,
    )
    .expect("start ClusterSession");

    // Advance 10ms into the initial 20ms sleep and checkpoint `root`.
    session
        .advance(None, Some(10_000_000), None)
        .expect("warm up to root");
    session
        .checkpoint(Some("root".into()))
        .expect("checkpoint root");

    // Branch A: enable BUGGIFY -> emits `branch-a-invariant` and pauses before exit.
    let branch_a = BranchConfig {
        seed: 101,
        schedule: 1,
        fault_window: 0..u64::MAX,
        buggify_enabled: true,
        ..BranchConfig::default()
    };
    session
        .rewind("root", Some(&branch_a))
        .expect("rewind to root for A");
    session
        .advance(None, Some(40_000_000), None)
        .expect("advance branch A");
    session
        .checkpoint(Some("branch_a".into()))
        .expect("checkpoint branch_a");

    // Rewind to `root` and run Branch B: disable BUGGIFY -> emits two
    // different assertions (`branch-b-invariant` and `branch-b-extra`).
    let branch_b = BranchConfig {
        seed: 202,
        schedule: 2,
        fault_window: 0..u64::MAX,
        buggify_enabled: false,
        ..BranchConfig::default()
    };
    session
        .rewind("root", Some(&branch_b))
        .expect("rewind to root for B");
    session
        .advance(None, Some(40_000_000), None)
        .expect("advance branch B");

    // Rewind to sibling checkpoint `branch_a` and finish: must carry ONLY A's trace!
    session
        .rewind("branch_a", None)
        .expect("rewind to sibling branch_a");
    session.advance(None, None, None).expect("finish branch A");
    let run = session.finish(None, None).expect("finish session");
    let rewind_trace::cluster::ClusterVerdict::Failed { reasons } = &run.manifest.verdict else {
        panic!("expected failed verdict from branch A, got {:?}", run.manifest.verdict);
    };
    let joined = reasons.join("\n");
    assert!(
        joined.contains("branch-a-invariant"),
        "expected branch A assertion in verdict, got: {joined}"
    );
    assert!(
        !joined.contains("branch-b-invariant") && !joined.contains("branch-b-extra"),
        "branch B records contaminated branch A verdict: {joined}"
    );
}

/// Finding #1428: verifies `sdk/c/rewind-cov.c` compiles cleanly with
/// `-Wall -Wextra -Werror` without `-ldl`, resolves DSO path + ASLR-invariant
/// offset (including `.bss` tails across 8 KiB buffer boundaries) identically
/// to `sdk/rust/src/cov.rs`, and separates real `dlopen`ed plugins with
/// identical counter lengths.
#[cfg(target_os = "linux")]
#[test]
fn c_sancov_dso_module_key_matches_rust_and_separates_dlopen_plugins() {
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    let sdk = repo().join("sdk/c");
    let dir = TempDir::new("c-dso-parity");

    // 1. Standalone compile of `sdk/c/rewind-cov.c` with strict warnings and zero extra libs.
    let obj = dir.0.join("rewind-cov.o");
    let st = Command::new(&cc)
        .args(["-Wall", "-Wextra", "-Werror", "-c", "-I"])
        .arg(&sdk)
        .arg(sdk.join("rewind-cov.c"))
        .arg("-o")
        .arg(&obj)
        .status()
        .expect("compiling rewind-cov.c");
    assert!(st.success(), "rewind-cov.c failed strict compile: {st}");

    // 2. Build two distinct .so plugins with identical counter section layout.
    let plugin_src = repo().join("crates/rewind-core/tests/guest/dso_plugin.c");
    let liba = dir.0.join("libplugin_a.so");
    let libb = dir.0.join("libplugin_b.so");
    for lib in [&liba, &libb] {
        let st = Command::new(&cc)
            .args(["-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-Werror", "-o"])
            .arg(lib)
            .arg(&plugin_src)
            .status()
            .expect("building test plugin .so");
        assert!(st.success(), "building {} failed: {st}", lib.display());
    }

    // 3. Build and run the C parity + dlopen harness.
    let harness_bin = dir.0.join("dso_cov_test");
    let st = Command::new(&cc)
        .args(["-O2", "-Wall", "-Wextra", "-Werror", "-I"])
        .arg(&sdk)
        .arg(repo().join("crates/rewind-core/tests/guest/dso_cov_test.c"))
        .args(["-o"])
        .arg(&harness_bin)
        .arg("-ldl")
        .status()
        .expect("compiling dso_cov_test.c");
    assert!(st.success(), "dso_cov_test.c compile failed: {st}");

    let out = Command::new(&harness_bin)
        .arg(&dir.0)
        .arg(&liba)
        .arg(&libb)
        .output()
        .expect("running dso_cov_test");
    assert!(
        out.status.success(),
        "dso_cov_test failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 4. Verify bit-for-bit parity with the Rust FNV-1a + SplitMix draw formula.
    let draw = |seed: u64, hash: u64, call: u64| -> u64 {
        let mut z = seed ^ hash ^ call.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        let k = z ^ (z >> 31);
        if k == 0 { 1 } else { k }
    };
    let expected = [
        draw(coverage::name_hash(b"/opt/plugins/libalpha.so"), 4096, 0x3000),
        draw(coverage::name_hash(b"/opt/plugins/libbeta.so"), 4096, 0x3000),
        draw(coverage::name_hash(b"/opt/plugins/libalpha.so"), 4096, 0x8000),
        draw(coverage::name_hash(b"/usr/bin/host-app"), 4096, 3),
    ];
    let stdout = String::from_utf8_lossy(&out.stdout);
    let actual: Vec<u64> = stdout
        .split_whitespace()
        .map(|tok| u64::from_str_radix(tok, 16).expect("hex key"))
        .collect();
    assert_eq!(actual, expected, "C and Rust DSO module keys diverged");
}

#[test]
fn branch_in_place_observed_delivers_immediate_fault_to_trace_observer() {
    use rewind_vmm::net::NetEvent;

    struct NetRecorder(Vec<NetEvent>);
    impl ClusterObserver for NetRecorder {
        fn net_event(&mut self, ev: &NetEvent) {
            self.0.push(ev.clone());
        }
    }

    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let dir = TempDir::new("branch-observed");
    let home = Home::at(dir.0.join("home")).expect("home");
    let root = dir.0.join("root");
    fs::create_dir_all(&root).unwrap();
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    build_program(&root, &cc, &[]);

    let mut cluster = boot(&home, &guest, cpu, &root, &["phases"]);
    let warm = cluster
        .run(&mut Noop, Some(50_000_000), None)
        .expect("warm run");
    assert_eq!(warm.stop, ClusterStop::Paused);
    let cp = cluster.checkpoint().expect("checkpoint");

    // Parent: continues unbranched from the checkpoint.
    cluster.rewind(cp).expect("rewind parent");
    let mut parent_obs = NetRecorder(Vec::new());
    let parent_out = cluster.run(&mut parent_obs, None, None).expect("parent run");
    assert_eq!(parent_out.stop, ClusterStop::Completed);

    // Child: applies an immediate Pause and a zero-delay Resume at the fork.
    cluster.rewind(cp).expect("rewind child");
    let mut child_obs = NetRecorder(Vec::new());
    let branch = BranchConfig {
        seed: 2,
        schedule: 2,
        faults: vec![rewind_vmm::net::FaultKind::Pause { node: 0 }],
        delayed_faults: vec![(0, rewind_vmm::net::FaultKind::Resume { node: 0 })],
        ..BranchConfig::default()
    };
    cluster
        .branch_in_place_observed(&branch, &mut child_obs)
        .expect("observed branch");
    let child_out = cluster.run(&mut child_obs, None, None).expect("child run");
    assert_eq!(child_out.stop, ClusterStop::Completed);

    assert!(
        parent_obs
            .0
            .iter()
            .all(|e| !matches!(e, NetEvent::NodePause { .. } | NetEvent::NodeResume { .. })),
        "unbranched parent must not record pause/resume: {:?}",
        parent_obs.0
    );
    assert!(
        child_obs
            .0
            .iter()
            .any(|e| matches!(e, NetEvent::NodePause { node: 0, .. })),
        "immediate branch fault must reach the observer: {:?}",
        child_obs.0
    );
    assert!(
        child_obs
            .0
            .iter()
            .any(|e| matches!(e, NetEvent::NodeResume { node: 0, .. })),
        "zero-delay branch fault must reach the observer: {:?}",
        child_obs.0
    );
}

#[test]
fn minimized_reproducer_replays_from_exported_artifact_with_overrides() {
    use rewind_core::cluster::PreparedClusterTemplate;
    use rewind_core::explore::{
        LineageStep, MINIMIZED_REPRODUCER_VERSION, MinimizedReproducer, ReproducerNodeInput,
        replay_minimized_reproducer,
    };

    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let dir = TempDir::new("repro-replay");
    let home = Home::at(dir.0.join("home")).expect("home");
    let root = dir.0.join("root");
    fs::create_dir_all(&root).unwrap();
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    build_program(&root, &cc, &[]);

    let cluster_spec = spec(&root, &["sibling-branch"]);
    let spec_source = serde_json::to_string(&cluster_spec).expect("spec json");
    let base_opts = ClusterRunOptions {
        seed: 1,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        max_virtual_ms_override: Some(5_000),
        keyframes: Keyframes::Skip,
        ..ClusterRunOptions::default()
    };
    let prepared = PreparedClusterTemplate::prepare(
        &home,
        &guest,
        &cluster_spec,
        &dir.0,
        &spec_source,
        &base_opts,
    )
    .expect("prepare base template");
    let manifest = prepared.base_manifest();
    let node_inputs: Vec<ReproducerNodeInput> = manifest
        .nodes
        .iter()
        .map(|n| ReproducerNodeInput {
            name: n.name.clone(),
            root_image: n.spec.image.as_ref().map(|p| p.display().to_string()),
            root_image_hash: n.spec.image_hash.clone(),
            disk_image: n.disk_image.as_ref().map(|p| p.display().to_string()),
            disk_image_hash: n.disk_image_hash.clone(),
        })
        .collect();
    let branch_template = BranchConfig {
        seed: 1,
        schedule: 1,
        buggify_enabled: true,
        jitter_ns: Some(250_000),
        ..BranchConfig::default()
    };

    let repro = MinimizedReproducer {
        format_version: MINIMIZED_REPRODUCER_VERSION,
        name: cluster_spec.name.clone(),
        spec: cluster_spec,
        spec_dir: dir.0.display().to_string(),
        spec_source,
        warm_ms: 10,
        warm_until_signal: None,
        quiesce_ms: 0,
        root_ns: 10_000_000,
        seed: 1,
        epoch: manifest.epoch,
        cpu,
        clock: ClockSource::Exits,
        mem_mib_override: None,
        cores_override: None,
        max_virtual_ms_override: Some(5_000),
        wall_timeout_ms: Some(30_000),
        base_cluster_id: prepared.base_id().as_str().to_string(),
        node_inputs,
        branch_template,
        lineage: vec![LineageStep {
            from_ns: 10_000_000,
            seed: 42,
            schedule: 42,
            buggify: true,
            nemesis: false,
            force_buggify: Vec::new(),
            faults: Vec::new(),
            delayed_faults: Vec::new(),
        }],
        stop: ClusterStop::Completed,
        failure_reasons: vec!["node n1: assertion failed: branch-a-invariant".into()],
        divergence: None,
    };

    let repro_path = dir.0.join("repro.json");
    fs::write(
        &repro_path,
        serde_json::to_vec_pretty(&repro).expect("encode repro"),
    )
    .expect("write repro");

    let loaded = MinimizedReproducer::load(&repro_path).expect("load repro");
    let outcome = replay_minimized_reproducer(&home, &guest, &loaded, None)
        .expect("replay minimized reproducer");
    assert!(
        !outcome.passed,
        "replayed reproducer must reproduce the buggify failure: {outcome:?}"
    );
    assert!(
        outcome
            .failure_reasons
            .iter()
            .any(|r| r.contains("branch-a-invariant")),
        "unexpected failure reasons: {:?}",
        outcome.failure_reasons
    );

    // Mutating the root directory after export must fail closed on hash check (#1570).
    fs::write(root.join("tampered.txt"), b"mutated").expect("tamper root");
    let err = replay_minimized_reproducer(&home, &guest, &loaded, None)
        .expect_err("mutated root input must fail closed on replay");
    assert!(
        err.to_string().contains("hash mismatch"),
        "expected root image hash mismatch error, got: {err:#}"
    );

    // Removing the original source root directory while the pinned prepared
    // `.erofs` image still exists in `home` must fall back cleanly and verify
    // the exact hash (#1570).
    fs::remove_dir_all(&root).expect("remove source root dir");
    let fallback_outcome = replay_minimized_reproducer(&home, &guest, &loaded, None)
        .expect("replay via pinned prepared image after source removal");
    assert!(
        !fallback_outcome.passed
            && fallback_outcome
                .failure_reasons
                .iter()
                .any(|r| r.contains("branch-a-invariant")),
        "pinned image fallback must reproduce exact failure: {fallback_outcome:?}"
    );

    // Missing base_cluster_id must fail closed on replay (#1584).
    let mut missing_id = loaded.clone();
    missing_id.base_cluster_id.clear();
    assert!(
        replay_minimized_reproducer(&home, &guest, &missing_id, None).is_err(),
        "reproducer missing base_cluster_id must be rejected fail-closed (#1584)"
    );

    // Effective overrides carried in a valid artifact (e.g. max_virtual_ms_override)
    // must be honored on replay.
    let mut capped_spec = loaded.spec.clone();
    capped_spec.nodes[0].root = Some(PathBuf::from(
        loaded.node_inputs[0]
            .root_image
            .as_deref()
            .expect("pinned root image"),
    ));
    let capped_opts = ClusterRunOptions {
        max_virtual_ms_override: Some(15),
        ..base_opts
    };
    let capped_prepared = PreparedClusterTemplate::prepare(
        &home,
        &guest,
        &capped_spec,
        &dir.0,
        &loaded.spec_source,
        &capped_opts,
    )
    .expect("prepare capped template");
    let mut capped = loaded;
    capped.spec = capped_spec;
    capped.max_virtual_ms_override = Some(15);
    capped.base_cluster_id = capped_prepared.base_id().as_str().to_string();
    let capped_outcome = replay_minimized_reproducer(&home, &guest, &capped, None)
        .expect("replay capped reproducer");
    assert_eq!(
        capped_outcome.stop,
        ClusterStop::MaxVirtualTime,
        "max_virtual_ms_override from reproducer must take effect during replay"
    );
}

#[test]
fn clear_edge_counters_for_trace_detects_repeated_post_fork_edges() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let clang = std::env::var("CLANG").unwrap_or_else(|_| "clang".into());
    if Command::new(&clang).arg("--version").output().is_err() {
        eprintln!("skipped: {clang} unavailable");
        return;
    }
    let dir = TempDir::new("clear-edges");
    let home = Home::at(dir.0.join("home")).expect("home");
    let root = dir.0.join("root");
    fs::create_dir_all(&root).unwrap();
    let ld = repo().join("sdk/c/rewind-cov.ld");
    let ld_arg = format!("-Wl,-T,{}", ld.display());
    build_program(
        &root,
        &clang,
        &[
            "-fsanitize-coverage=inline-bool-flag,pc-table",
            "-fno-sanitize-link-runtime",
            &ld_arg,
        ],
    );

    let mut cluster = boot(&home, &guest, cpu, &root, &["paced", "4", "20"]);
    let warm = cluster
        .run(&mut Noop, Some(30_000_000), None)
        .expect("warm run");
    assert_eq!(warm.stop, ClusterStop::Paused);
    let pre = node_coverage(&cluster);
    let pre_nonzero: usize = pre
        .edges
        .values()
        .map(|v| v.iter().filter(|&&c| c != 0).count())
        .sum();
    assert!(
        pre_nonzero > 0,
        "guest must record non-zero sanitizer edges before fork"
    );

    cluster
        .clear_edge_counters_for_trace()
        .expect("clear edge counters");
    let cleared = node_coverage(&cluster);
    let cleared_nonzero: usize = cleared
        .edges
        .values()
        .map(|v| v.iter().filter(|&&c| c != 0).count())
        .sum();
    assert_eq!(
        cleared_nonzero, 0,
        "clear_edge_counters_for_trace must zero all active edge counters"
    );

    let end = run_to_end(&mut cluster);
    assert_eq!(end.stop, ClusterStop::Completed);
    let post = node_coverage(&cluster);
    let post_nonzero: usize = post
        .edges
        .values()
        .map(|v| v.iter().filter(|&&c| c != 0).count())
        .sum();
    assert!(
        post_nonzero > 0,
        "subsequent post-fork loop iterations must freshly trigger zeroed edge counters"
    );
}

fn build_syscall_cov_program(root: &Path) {
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    let status = Command::new(&cc)
        .args(["-static", "-O2", "-o"])
        .arg(root.join("syscall_cov_test"))
        .arg(repo().join("crates/rewind-core/tests/guest/syscall_cov_test.c"))
        .status()
        .unwrap_or_else(|e| panic!("running {cc}: {e}"));
    assert!(
        status.success(),
        "{cc} failed to build syscall_cov_test: {status}"
    );
}

fn syscall_spec(root: &Path, args: &[&str]) -> ClusterSpecFile {
    let mut command = vec!["/syscall_cov_test".to_string()];
    command.extend(args.iter().map(|a| a.to_string()));
    let mut s = spec(root, &[]);
    s.name = "syscall-cov-test".into();
    s.nodes[0].command = command;
    s
}

#[test]
fn syscall_coverage_records_l1_outcomes_l2_args_and_is_deterministic() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let root = TempDir::new("sc-root");
    build_syscall_cov_program(&root.0);
    let home_dir = TempDir::new("sc-home");
    let home = Home::at(home_dir.0.join("home")).expect("making a home");

    let boot_sc = |seed: u64| -> Cluster {
        let s = syscall_spec(&root.0, &["syscalls"]);
        let src = serde_json::to_string(&s).expect("encoding spec");
        let opts = ClusterRunOptions {
            seed,
            epoch: Some(1_700_000_000),
            cpu,
            clock: ClockSource::Exits,
            keyframes: Keyframes::Skip,
            ..ClusterRunOptions::default()
        };
        let mut prep =
            prepare_cluster(&home, &guest, &s, Path::new("."), &src, &opts).expect("prepare");
        prep.cluster_config.parallel = false;
        Cluster::boot(prep.cluster_config, DirtyLog::On).expect("boot")
    };

    let mut run1 = boot_sc(7);
    let out1 = run_to_end(&mut run1);
    let cov1 = node_coverage(&run1);

    let mut run2 = boot_sc(7);
    let out2 = run_to_end(&mut run2);
    let cov2 = node_coverage(&run2);

    assert_eq!(out1.nodes[0].steps, out2.nodes[0].steps);
    assert_eq!(out1.cluster_ns, out2.cluster_ns);
    assert_eq!(cov1.syscalls, cov2.syscalls);

    let labels: std::collections::BTreeSet<String> = cov1.syscalls.formatted().into_iter().collect();
    assert_eq!(cov1.syscalls.total_dropped(), 0, "tables must not saturate");
    assert!(
        cov1.probes().is_empty() && cov1.edges.is_empty(),
        "workload must be completely uninstrumented"
    );

    // Level 1: ok vs specific -errno separation.
    for expected in [
        "openat:ok",
        "openat:-ENOENT",
        "openat:-EEXIST",
        "close:ok",
        "close:-EBADF",
        "read:ok",
        "read:-EAGAIN",
        "fcntl:ok",
        "fcntl:-EBADF",
        "futex:ok",
        "futex:-EAGAIN",
        "renameat2:-EEXIST",
    ] {
        assert!(
            labels.contains(expected),
            "missing Level 1 target {expected:?} in {labels:?}"
        );
    }

    // Level 2: distinct enum-like arguments paired with outcomes.
    let expected_substrings = [
        "ioctl(0x5401):",
        "ioctl(0x541b):",
        "fcntl(0x3):ok",     // F_GETFL
        "fcntl(0x1):ok",     // F_GETFD
        "fcntl(0x3):-EBADF", // F_GETFL on invalid fd
        "futex(0x0):-EAGAIN", // FUTEX_WAIT
        "futex(0x1):ok",      // FUTEX_WAKE
        "madvise(0x3):ok",    // MADV_WILLNEED
        "madvise(0x4):ok",    // MADV_DONTNEED
        "prctl(0x10):ok",     // PR_GET_NAME
        "epoll_ctl(0x1):ok",  // EPOLL_CTL_ADD
        "epoll_ctl(0x2):ok",  // EPOLL_CTL_DEL
        "socket(1,1):ok",     // AF_UNIX, SOCK_STREAM
        "socket(1,2):ok",     // AF_UNIX, SOCK_DGRAM
        "setsockopt(1,2):ok", // SOL_SOCKET, SO_REUSEADDR
        "lseek(0x0):ok",      // SEEK_SET
        "lseek(0x2):ok",      // SEEK_END
        "flock(0x6):ok",      // LOCK_EX | LOCK_NB
        "flock(0x8):ok",      // LOCK_UN
        "clock_gettime(0x1):ok", // CLOCK_MONOTONIC
        "clock_gettime(0x0):ok", // CLOCK_REALTIME
        "openat(0x0):-ENOENT",   // O_RDONLY enum
        "openat(0x2):ok",        // O_RDWR enum
        "mmap(0x3):ok",          // PROT_READ | PROT_WRITE
    ];
    for needle in expected_substrings {
        assert!(
            labels.iter().any(|l| l.starts_with(needle)),
            "missing Level 2 target starting with {needle:?} in {labels:?}"
        );
    }
    // Level 2 bitmask decomposition: openat flag bits, mmap flags, fallocate mode, renameat2 flags.
    assert!(
        labels.iter().any(|l| l.starts_with("openat(bit1=") && l.ends_with(":ok")),
        "missing openat bitmask flag entries in {labels:?}"
    );
    assert!(
        !labels.iter().any(|l| {
            l.strip_prefix("openat(bit1=")
                .and_then(|rest| rest.split(')').next())
                .and_then(|bit| bit.parse::<u32>().ok())
                .is_some_and(|bit| bit >= 32)
        }),
        "ignored upper 32-bit openat flag bits must not create targets: {labels:?}"
    );
    assert!(
        labels.iter().any(|l| l.starts_with("mmap(bit1=") && l.ends_with(":ok")),
        "missing mmap bitmask flag entries in {labels:?}"
    );
    assert!(
        labels.iter().any(|l| l == "fallocate(bit=0):ok"),
        "missing fallocate FALLOC_FL_KEEP_SIZE bit in {labels:?}"
    );
    assert!(
        labels.iter().any(|l| l == "renameat2(bit=0):-EEXIST"),
        "missing renameat2 RENAME_NOREPLACE bit in {labels:?}"
    );

    // Checkpoint / clear / rewind determinism: clearing before checkpoint gives
    // an empty baseline; rewinding and re-running produces identical syscalls.
    let mut c = boot_sc(11);
    let cp = c.checkpoint().expect("checkpoint at t=0");
    let end_a = run_to_end(&mut c);
    let sc_a = node_coverage(&c).syscalls;
    c.rewind(cp).expect("rewind to t=0");
    c.clear_syscall_coverage().expect("clear syscall cov");
    assert_eq!(node_coverage(&c).syscalls_reached(), 0);
    let end_b = run_to_end(&mut c);
    let sc_b = node_coverage(&c).syscalls;
    assert_eq!(end_a.nodes[0].steps, end_b.nodes[0].steps);
    assert_eq!(sc_a, sc_b);
}

#[test]
fn syscall_coverage_replay_matches_whole_machine_state() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let root = TempDir::new("sc-replay-root");
    build_syscall_cov_program(&root.0);
    let home_dir = TempDir::new("sc-replay-home");
    let home = Home::at(home_dir.0.join("home")).expect("making a home");

    let s = syscall_spec(&root.0, &["syscalls"]);
    let src = serde_json::to_string(&s).expect("encoding spec");
    let opts = ClusterRunOptions {
        seed: 19,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Take,
        ..ClusterRunOptions::default()
    };
    let prep =
        prepare_cluster(&home, &guest, &s, Path::new("."), &src, &opts).expect("prepare");
    let run = ClusterRun::record(&home, &prep, Keyframes::Take, false, None)
        .expect("record syscall_cov_test cluster");
    let replayed = run
        .replay(&home, CompareMachine::Every)
        .expect("replay syscall_cov_test cluster with machine=every");
    assert!(
        replayed.identical,
        "replay(machine=every) must match bit-for-bit with syscall coverage enabled: {replayed:?}"
    );
    assert!(replayed.keyframes_compared >= 1);
}

#[test]
fn wait_probe_aims_fault_injection_across_reboot_and_replays_deterministically() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let root = TempDir::new("wait-probe-root");
    build_program(
        &root.0,
        &std::env::var("CC").unwrap_or_else(|_| "cc".into()),
        &[],
    );
    let home_dir = TempDir::new("wait-probe-home");
    let home = Home::at(home_dir.0.join("home")).expect("making a home");

    let s = spec(&root.0, &["phases"]);
    let opts = ClusterRunOptions {
        seed: 7,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Take,
        ..ClusterRunOptions::default()
    };
    let mut session = rewind_core::cluster_session::ClusterSession::start(
        Home::at(home_dir.0.join("home")).expect("making a home"),
        &guest,
        &s,
        Path::new("."),
        &opts,
    )
    .expect("start cluster session");

    // Adversarial inputs fail cleanly and leave the live session usable.
    assert!(
        session
            .wait_probe(&[], None, None, Some(1_000_000_000), false, None)
            .is_err()
    );
    assert!(
        session
            .wait_probe(
                &["phase-a".into()],
                None,
                Some(0),
                Some(1_000_000_000),
                false,
                None
            )
            .is_err()
    );
    assert!(
        session
            .wait_probe(
                &["phase-a".into()],
                Some(&["no-such-node".into()]),
                None,
                Some(1_000_000_000),
                false,
                None
            )
            .is_err()
    );

    // Wait for zero-exit /dev/rewind-cov probe "phase-a" on n1: must pause
    // on the exact slice where phase-a hits 1, before phase-b and phase-c fire.
    let first = session
        .wait_probe(
            &["phase-a".into()],
            Some(&["n1".into()]),
            None,
            Some(5_000_000_000),
            false,
            None,
        )
        .expect("wait_probe phase-a");
    assert!(first.matched, "phase-a must match: {first:?}");
    let hit1 = first.probe.expect("probe hit");
    assert_eq!(hit1.name, "phase-a");
    assert_eq!(hit1.node.as_deref(), Some("n1"));
    assert_eq!(hit1.hits, 1);
    assert_eq!(hit1.node_hits.get("n1"), Some(&1));
    let probes_at_a = session.probes().expect("probes at phase-a");
    assert_eq!(probes_at_a.get("phase-a"), Some(&1));
    assert_eq!(
        probes_at_a.get("phase-b"),
        None,
        "wait_probe must stop at phase-a before phase-b fires: {probes_at_a:?}"
    );

    // `from_start=true` returns immediately at the same coordinate.
    let immediate = session
        .wait_probe(
            &["phase-a".into()],
            Some(&["n1".into()]),
            None,
            Some(1_000_000_000),
            true,
            None,
        )
        .expect("wait_probe from_start");
    assert!(immediate.matched);
    assert_eq!(immediate.cluster_ns, first.cluster_ns);
    assert_eq!(immediate.cluster_step, first.cluster_step);

    // Aim a deterministic crash + restart right at phase-a, then wait for the
    // NEXT hit of phase-a (hits == 2 across coverage_carry + rebooted live RAM).
    session.crash("n1").expect("crash n1 at phase-a");
    session.restart("n1").expect("restart n1");
    let second = session
        .wait_probe(
            &["phase-a".into()],
            Some(&["n1".into()]),
            None,
            Some(5_000_000_000),
            false,
            None,
        )
        .expect("wait_probe phase-a after restart");
    assert!(second.matched, "phase-a must match after restart: {second:?}");
    let hit2 = second.probe.expect("second probe hit");
    assert_eq!(hit2.name, "phase-a");
    assert_eq!(hit2.node.as_deref(), Some("n1"));
    assert_eq!(hit2.hits, 2);

    // Now wait for phase-c to complete and verify deterministic standalone replay.
    let third = session
        .wait_probe(
            &["phase-c".into()],
            None,
            Some(1),
            Some(5_000_000_000),
            false,
            None,
        )
        .expect("wait_probe phase-c");
    assert!(third.matched, "phase-c must match: {third:?}");
    let hit3 = third.probe.expect("phase-c hit");
    assert_eq!(hit3.name, "phase-c");
    assert_eq!(hit3.hits, 1);

    let run = session.finish(None, None).expect("finish session");
    let replayed = run
        .replay(&home, CompareMachine::Every)
        .expect("replay aimed-fault session");
    assert!(
        replayed.identical,
        "aimed-fault wait_probe session must replay bit-for-bit: {replayed:?}"
    );
}
