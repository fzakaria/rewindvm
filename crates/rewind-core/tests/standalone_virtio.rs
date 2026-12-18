//! End-to-end standalone VirtIO integration test (`virtio-console`, `virtio-rng`,
//! `virtio-vsock`, whole-machine replay, and `inspect::{cat, list, files, shell}`).
//!
//! Runs on Linux x86_64 and ARM64 KVM when `/dev/kvm`, `REWIND_KERNEL`, and
//! `REWIND_INITRD` are available.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rewind_core::Guest;
use rewind_core::home::Home;
use rewind_core::inspect::{self, Inspection, Session};
use rewind_core::run::{
    BASE_CMDLINE, CompareMachine, DEFAULT_CORES, DEFAULT_QUANTUM, Echo, Execution, Keyframes,
    RestoreStore, Run, Start, TimeLimit,
};
use rewind_init::{Job, JobFile, Output, Root, Sandbox};
use rewind_trace::manifest::{Source, Spec};
use rewind_trace::schedule::StallMax;
use rewind_vmm::{ClockSource, CpuModel, Extras, Input, Preemption};

const GUEST_SCRIPT: &str = include_str!("guest/standalone_virtio_e2e.sh");

struct TempHome {
    dir: PathBuf,
    home: Home,
}

impl TempHome {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "rewind-standalone-virtio-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let home = Home::at(dir.clone()).expect("create temp home");
        Self { dir, home }
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn kvm_and_guest() -> Option<(Guest, CpuModel)> {
    if std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_err()
    {
        eprintln!("skipped: /dev/kvm unavailable");
        return None;
    }
    let kernel = std::env::var_os("REWIND_KERNEL").map(PathBuf::from)?;
    let initrd = std::env::var_os("REWIND_INITRD").map(PathBuf::from)?;
    if !kernel.exists() || !initrd.exists() {
        eprintln!("skipped: REWIND_KERNEL or REWIND_INITRD missing");
        return None;
    }
    let cpu = if cfg!(target_arch = "aarch64") {
        CpuModel::Host
    } else {
        CpuModel::V3
    };
    Some((
        Guest {
            kernel,
            initrd,
            kernel_debug: None,
        },
        cpu,
    ))
}

fn standalone_spec(guest: &Guest, cpu: CpuModel, seed: u64) -> Spec {
    Spec {
        kernel: guest.kernel.clone(),
        initrd: guest.initrd.clone(),
        kernel_debug: None,
        image: None,
        image_hash: None,
        layers: Vec::new(),
        mem_mib: 256,
        cores: DEFAULT_CORES,
        seed,
        epoch: 1_700_000_000,
        quantum: DEFAULT_QUANTUM,
        schedule: 0,
        schedule_from: 0,
        schedule_until: u64::MAX,
        stall_max: StallMax::default(),
        inherited_schedules: Vec::new(),
        reseeds: Vec::new(),
        cpu,
        clock: ClockSource::Exits,
        preemption: Preemption::AtExits,
        extras: Extras::Absent,
        virtio_devices: true,
        cmdline: BASE_CMDLINE.to_string(),
        job: Job {
            program: None,
            argv: vec!["/bin/sh".into(), "/tmp/standalone_virtio_e2e.sh".into()],
            env: vec![(
                "PATH".into(),
                "/rewind/tools/bin:/bin:/usr/bin".into(),
            )],
            cwd: "/".into(),
            uid: 0,
            gid: 0,
            hostname: "localhost".into(),
            root: Root::Initramfs,
            files: vec![JobFile {
                path: "/tmp/standalone_virtio_e2e.sh".into(),
                contents: GUEST_SCRIPT.to_string(),
            }],
            outputs: Vec::new(),
            output: Output::Plain,
            sandbox: Sandbox::Shared,
            layers: 0,
            boot: None,
            net: None,
            disk_mount: None,
        },
    }
}

struct ScriptedInput(Option<Vec<u8>>);

impl Input for ScriptedInput {
    fn wait(&mut self, _timeout: Option<Duration>) -> Vec<u8> {
        self.0.take().unwrap_or_default()
    }
}

fn extract_rng_hex(run: &Run) -> String {
    let trace = run.trace().expect("read trace");
    let mut out = Vec::new();
    for ev in &trace.events {
        if let rewind_trace::EventKind::Output { fd: 1, bytes } = &ev.kind {
            out.extend_from_slice(bytes);
        }
    }
    let text = String::from_utf8_lossy(&out);
    assert!(
        text.contains("STANDALONE_VIRTIO_OK"),
        "standalone run missing completion marker:\n{text}"
    );
    let hex = text
        .lines()
        .find_map(|l| l.strip_prefix("STANDALONE_RNG_HEX="))
        .expect("missing STANDALONE_RNG_HEX")
        .trim()
        .to_string();
    assert_eq!(hex.len(), 64, "unexpected rng hex: {hex:?}");
    hex
}

#[test]
fn standalone_virtio_console_rng_replay_and_inspect_end_to_end() {
    let Some((guest, cpu)) = kvm_and_guest() else {
        return;
    };

    let run_once = |tag: &str, seed: u64| -> (TempHome, Run, String) {
        let tmp = TempHome::new(tag);
        let spec = standalone_spec(&guest, cpu, seed);
        let run = Run::execute(
            &tmp.home,
            tag.to_string(),
            Source::Image {
                root: "initramfs".into(),
            },
            spec,
            Start::Boot,
            Execution {
                echo: Echo::Quiet,
                keyframes: Keyframes::Take,
                limit: TimeLimit::Wall(Duration::from_secs(60)),
                store: RestoreStore::Own,
                handoff: None,
                created: None,
                at_exit: None,
            },
        )
        .expect("execute standalone virtio run");
        assert!(run.manifest.spec.virtio_devices);
        let rng_hex = extract_rng_hex(&run);
        (tmp, run, rng_hex)
    };

    let (tmp_a, run_a, rng_a) = run_once("seed42-a", 42);
    let (_tmp_b, _run_b, rng_b) = run_once("seed42-b", 42);
    let (_tmp_c, _run_c, rng_c) = run_once("seed99", 99);

    assert_eq!(rng_a, rng_b, "standalone virtio-rng must be deterministic");
    assert_ne!(rng_a, rng_c, "standalone virtio-rng must vary with seed");

    // Every recorded keyframe must carry valid standalone VirtIO state and pass
    // whole-machine replay (covering virtio-vsock, virtio-console, virtio-rng,
    // and ARM64 GICv3 state_differences).
    let layers = run_a.keyframes().expect("open keyframes");
    let kf_steps = layers.steps();
    assert!(!kf_steps.is_empty(), "expected at least one keyframe");
    for step in &kf_steps {
        let kf = layers.load(*step).expect("load keyframe");
        rewind_core::keyframes::validate_standalone_virtio(true, &kf)
            .expect("validate standalone keyframe virtio state");
    }

    let replayed = run_a
        .replay_machine(&tmp_a.home, None, CompareMachine::Every)
        .expect("whole-machine standalone replay");
    assert!(
        replayed.divergence.is_none(),
        "standalone replay diverged: {:?}",
        replayed.divergence
    );
    assert!(
        replayed.machine.first.is_none(),
        "standalone replay state differences: {:?}",
        replayed.machine.first
    );
    assert!(
        !replayed.machine.compared.is_empty(),
        "expected whole-machine comparison at >=1 keyframe"
    );

    let end_step = run_a
        .manifest
        .outcome
        .as_ref()
        .expect("run outcome")
        .step;

    // 1. inspect::cat
    assert_eq!(
        inspect::cat(&tmp_a.home, &run_a, end_step, None, "/tmp/probe.txt").expect("inspect cat"),
        Inspection::Contents(b"hello-standalone-virtio\n".to_vec())
    );

    // 2. inspect::list
    match inspect::list(&tmp_a.home, &run_a, end_step, None, "/tmp").expect("inspect list") {
        Inspection::Contents(bytes) => {
            let listing = String::from_utf8_lossy(&bytes);
            assert!(listing.contains("probe.txt"), "missing probe.txt:\n{listing}");
            assert!(listing.contains("second.txt"), "missing second.txt:\n{listing}");
        }
        other => panic!("unexpected list inspection: {other:?}"),
    }

    // 3. inspect::files (feeds path list over /dev/rewind-console -> virtio-console RX)
    match inspect::files(
        &tmp_a.home,
        &run_a,
        end_step,
        None,
        &["/tmp/probe.txt".to_string(), "/tmp/second.txt".to_string()],
    )
    .expect("inspect files")
    {
        Inspection::Contents(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                text.contains("hello-standalone-virtio"),
                "missing probe.txt payload:\n{text}"
            );
            assert!(
                text.contains("second-file-payload"),
                "missing second.txt payload:\n{text}"
            );
        }
        other => panic!("unexpected files inspection: {other:?}"),
    }

    // 4. inspect::shell (bidirectional interactive virtio-console RX/TX)
    let shell_out = Arc::new(Mutex::new(Vec::new()));
    let sink = shell_out.clone();
    inspect::shell(
        &tmp_a.home,
        &run_a,
        end_step,
        Session {
            pid: None,
            size: (80, 24),
            extras: None,
        },
        Box::new(ScriptedInput(Some(
            b"cat /tmp/probe.txt\necho SHELL-STANDALONE-OK\nexit\n".to_vec(),
        ))),
        Box::new(move |bytes| {
            sink.lock().unwrap().extend_from_slice(bytes);
        }),
    )
    .expect("inspect shell over virtio-console");
    let shell_text = String::from_utf8_lossy(&shell_out.lock().unwrap()).into_owned();
    assert!(
        shell_text.contains("hello-standalone-virtio"),
        "missing probe output from shell:\n{shell_text}"
    );
    assert!(
        shell_text.contains("SHELL-STANDALONE-OK"),
        "missing shell marker:\n{shell_text}"
    );

    // 5. rewind gc dry-run accepts the standalone VirtIO keyframes cleanly.
    let garbage = rewind_core::gc::collect(&tmp_a.home, rewind_core::gc::Act::DryRun)
        .expect("gc dry-run on standalone virtio home");
    assert_eq!(garbage.unreadable_keyframes, 0);
}

fn encode_b64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Determinism regression test: verifies EL0/ring-3 counter traps
/// (`CNTVCT_EL0`/`CNTVCTSS_EL0` on ARM64, `RDTSC` on x86_64) stay enforced even
/// after `prctl(PR_SET_TSC, PR_TSC_ENABLE)`, `/dev/sysgenid` is present and
/// maps read-only (with writable mmap rejected), `AT_HWCAP2` hides `RNG`/`WFxT`,
/// and `getrandom(2)` + counters are bit-for-bit identical across runs and
/// replays.
#[test]
fn determinism_counter_traps_sysgenid_and_getrandom() {
    let Some((guest, cpu)) = kvm_and_guest() else {
        return;
    };
    let probe_src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/guest/determinism_probe.c");
    let build_dir = TempHome::new("det-probe-build");
    let probe_bin = build_dir.dir.join("determinism_probe");
    let compile = std::process::Command::new("cc")
        .args(["-O2", "-Wall", "-Wextra", "-Werror", "-static", "-o"])
        .arg(&probe_bin)
        .arg(&probe_src)
        .output();
    let probe_b64 = match compile {
        Ok(out) if out.status.success() => {
            encode_b64(&std::fs::read(&probe_bin).expect("read compiled determinism_probe"))
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            panic!("cc -static failed for determinism_probe.c: {stderr}");
        }
        Err(e) => {
            panic!("cc unavailable for determinism_probe.c: {e}");
        }
    };

    let run_probe = |tag: &str, seed: u64| -> (TempHome, Run, String) {
        let tmp = TempHome::new(tag);
        let mut spec = standalone_spec(&guest, cpu, seed);
        spec.job.program = Some("/bin/sh".into());
        spec.job.argv = vec![
            "sh".into(),
            "-c".into(),
            "base64 -d /tmp/probe.b64 > /tmp/determinism_probe && chmod +x /tmp/determinism_probe && exec /tmp/determinism_probe".into(),
        ];
        spec.job.files = vec![JobFile {
            path: "/tmp/probe.b64".into(),
            contents: probe_b64.clone(),
        }];
        let run = Run::execute(
            &tmp.home,
            tag.to_string(),
            Source::Image {
                root: "initramfs".into(),
            },
            spec,
            Start::Boot,
            Execution {
                echo: Echo::Quiet,
                keyframes: Keyframes::Take,
                limit: TimeLimit::Wall(Duration::from_secs(60)),
                store: RestoreStore::Own,
                handoff: None,
                created: None,
                at_exit: None,
            },
        )
        .expect("execute determinism_probe");
        let trace = run.trace().expect("read trace");
        let mut out = Vec::new();
        for ev in &trace.events {
            if let rewind_trace::EventKind::Output { fd: 1 | 2, bytes } = &ev.kind {
                out.extend_from_slice(bytes);
            }
        }
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(
            text.contains("DETERMINISM_PROBE_OK"),
            "probe failed:\n{text}"
        );
        (tmp, run, text)
    };

    let (tmp_a, run_a, out_a) = run_probe("det-a", 42);
    let (_tmp_b, _run_b, out_b) = run_probe("det-b", 42);
    let (_tmp_c, _run_c, out_c) = run_probe("det-c", 99);

    assert_eq!(
        out_a, out_b,
        "counters, /dev/sysgenid, and getrandom() must be identical across runs with the same seed"
    );
    let rnd_a = out_a
        .lines()
        .find_map(|l| l.strip_prefix("GETRANDOM="))
        .expect("GETRANDOM line");
    let rnd_c = out_c
        .lines()
        .find_map(|l| l.strip_prefix("GETRANDOM="))
        .expect("GETRANDOM line");
    assert_ne!(rnd_a, rnd_c, "getrandom() must diverge across different seeds");

    let replayed = run_a
        .replay_machine(&tmp_a.home, None, CompareMachine::Every)
        .expect("whole-machine replay of determinism_probe");
    assert!(
        replayed.divergence.is_none() && replayed.machine.first.is_none(),
        "determinism_probe replay diverged: divergence={:?} machine={:?}",
        replayed.divergence,
        replayed.machine
    );
    assert!(
        !replayed.machine.compared.is_empty(),
        "expected whole-machine replay to compare at least one keyframe"
    );

    // Fork run_a mid-flight (between PRE_FORK_GEN=0 and POST_FORK_GEN=) with a
    // new seed and verify /dev/sysgenid transitions 0 -> 1 in the live mapping
    // AND wakes the watcher (poll POLLIN, 4-byte read == 1, follow-up read
    // returns EAGAIN rather than EOF), while post-fork getrandom() diverges
    // and whole-machine replay of the fork stays bit-for-bit identical.
    let trace_a = run_a.trace().expect("read run_a trace");
    let fork_step = trace_a
        .events
        .iter()
        .find_map(|ev| match &ev.kind {
            rewind_trace::EventKind::Output { fd: 1, bytes }
                if String::from_utf8_lossy(bytes).contains("PRE_FORK_GEN=0") =>
            {
                Some(ev.step + 5)
            }
            _ => None,
        })
        .expect("PRE_FORK_GEN=0 event step in run_a");
    let fork_spec = run_a
        .manifest
        .spec
        .fork(fork_step, 0)
        .reseeded(fork_step, 0xbeef_cafe);
    let fork_run = Run::execute(
        &tmp_a.home,
        "det-fork-reseed".to_string(),
        Source::Image {
            root: "initramfs".into(),
        },
        fork_spec,
        Start::Fork {
            parent: run_a.manifest.id.clone(),
            step: fork_step,
        },
        Execution {
            echo: Echo::Quiet,
            keyframes: Keyframes::Take,
            limit: TimeLimit::Wall(Duration::from_secs(60)),
            store: RestoreStore::Own,
            handoff: None,
            created: None,
            at_exit: None,
        },
    )
    .expect("execute reseeded fork of determinism_probe");
    let fork_trace = fork_run.trace().expect("read fork trace");
    let mut fork_bytes = Vec::new();
    for ev in &fork_trace.events {
        if let rewind_trace::EventKind::Output { fd: 1 | 2, bytes } = &ev.kind {
            fork_bytes.extend_from_slice(bytes);
        }
    }
    let fork_out = String::from_utf8_lossy(&fork_bytes);
    assert!(
        fork_out.contains("DETERMINISM_PROBE_OK"),
        "reseeded fork probe failed:\n{fork_out}"
    );
    assert!(
        fork_out.contains("POST_FORK_GEN=1"),
        "expected mapped /dev/sysgenid to transition 0 -> 1 on reseed:\n{fork_out}"
    );
    // pr=1, revents=POLLIN(1), rd_n=4, post_rd=1, rd_errno=0, again_n=-1, again_errno=EAGAIN(11)
    assert!(
        fork_out.contains("POST_FORK_WATCH=1,1,4,1,0,-1,11"),
        "expected /dev/sysgenid watcher to signal POLLIN, read gen 1, then return EAGAIN:\n{fork_out}"
    );
    let post_rnd_a = out_a
        .lines()
        .find_map(|l| l.strip_prefix("POST_GETRANDOM="))
        .expect("POST_GETRANDOM in parent");
    let post_rnd_fork = fork_out
        .lines()
        .find_map(|l| l.strip_prefix("POST_GETRANDOM="))
        .expect("POST_GETRANDOM in fork");
    assert_ne!(
        post_rnd_a, post_rnd_fork,
        "post-fork getrandom() must diverge after reseed"
    );
    let fork_replayed = fork_run
        .replay_machine(&tmp_a.home, None, CompareMachine::Every)
        .expect("whole-machine replay of reseeded fork");
    assert!(
        fork_replayed.divergence.is_none() && fork_replayed.machine.first.is_none(),
        "reseeded fork replay diverged: divergence={:?} machine={:?}",
        fork_replayed.divergence,
        fork_replayed.machine
    );
    assert!(
        !fork_replayed.machine.compared.is_empty(),
        "expected reseeded fork replay to compare at least one keyframe"
    );
}
