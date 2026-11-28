//! Step-1 exploration baseline benchmark:
//! 1. Boot-only vs. workload wall time
//! 2. Pages dirtied per node vs. virtual time (`DirtyLog::On`)
//! 3. Throughput with `DirtyLog::On` vs. `DirtyLog::Off`
//! 4. Old `prepare_cluster + record + parallel=true` vs. new
//!    `PreparedClusterTemplate + evaluate_in_memory + parallel=false` across
//!    worker counts (with Linux CPU pinning)
//! 5. `Cluster::restore_in_place` latency profile & pages rewritten

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rewind_core::cluster::{
    ClusterRun, ClusterRunOptions, PreparedClusterTemplate, prepare_cluster,
};
use rewind_core::explore::ExplorePool;
use rewind_core::{Guest, Home, Keyframes};
use rewind_trace::cluster::ClusterSpecFile;
use rewind_vmm::cluster::{BranchConfig, Cluster, ClusterObserver};
use rewind_vmm::snapshot::{Pages, ZERO_PAGE};
use rewind_vmm::{DirtyLog, affinity};

/// Minimal in-memory page store for measuring dirty page counts and
/// `Cluster::restore_in_place` latency without `rewind-store` disk I/O.
#[derive(Default)]
struct MemPages {
    inner: Mutex<HashMap<[u8; 32], Vec<u8>>>,
}

impl Pages for MemPages {
    fn put_all(&mut self, pages: &[&[u8]]) -> Result<Vec<[u8; 32]>> {
        let mut map = self.inner.lock().expect("mem pages lock");
        let mut hashes = Vec::with_capacity(pages.len());
        for page in pages {
            if page.iter().all(|&b| b == 0) {
                hashes.push(ZERO_PAGE);
            } else {
                let h = *blake3::hash(page).as_bytes();
                map.entry(h).or_insert_with(|| page.to_vec());
                hashes.push(h);
            }
        }
        Ok(hashes)
    }

    fn get(&self, hash: &[u8; 32], out: &mut [u8]) -> Result<()> {
        if *hash == ZERO_PAGE {
            out.fill(0);
            return Ok(());
        }
        let map = self.inner.lock().expect("mem pages lock");
        let bytes = map.get(hash).context("page missing from MemPages")?;
        out.copy_from_slice(bytes);
        Ok(())
    }
}

struct TraceCollectObserver {
    records: Vec<Vec<(u64, Vec<u8>)>>,
}

impl TraceCollectObserver {
    fn new(nodes: usize) -> Self {
        Self {
            records: vec![Vec::new(); nodes],
        }
    }
}

impl ClusterObserver for TraceCollectObserver {
    fn node_record(&mut self, node: usize, step: u64, record: &[u8]) {
        self.records[node].push((step, record.to_vec()));
    }
}

struct NoopObserver;
impl ClusterObserver for NoopObserver {}

fn resolve_guest() -> Result<Guest> {
    let kernel = std::env::var("REWIND_KERNEL")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            #[cfg(target_arch = "aarch64")]
            {
                PathBuf::from("target/arm64-guest/Image")
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                PathBuf::from("target/guest/vmlinux")
            }
        });
    let initrd = std::env::var("REWIND_INITRD")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            #[cfg(target_arch = "aarch64")]
            {
                PathBuf::from("target/arm64-guest/initrd")
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                PathBuf::from("target/guest/initrd")
            }
        });
    Ok(Guest {
        kernel,
        initrd,
        kernel_debug: None,
    })
}

fn make_spec(name: &str, commands: Vec<(&str, Vec<&str>, &str)>) -> ClusterSpecFile {
    let nodes: Vec<_> = commands
        .into_iter()
        .map(|(n, cmd, role)| {
            serde_json::json!({
                "name": n,
                "command": cmd,
                "role": role,
            })
        })
        .collect();
    serde_json::from_value(serde_json::json!({
        "name": name,
        "mem_mib": 128,
        "cores": 1,
        "stop_when": "all",
        "max_virtual_ms": 10_000,
        "network": {
            "latency_ms": 2,
            "jitter_us": 200,
        },
        "nodes": nodes,
    }))
    .expect("valid benchmark ClusterSpecFile JSON")
}

fn bench_parallel_inmem(
    template: &PreparedClusterTemplate,
    trials: usize,
    workers: usize,
    parallel_inside: bool,
    pin: bool,
) -> Result<(Duration, usize)> {
    let cpus = if pin { affinity::allowed_cpus() } else { Vec::new() };
    let next = AtomicUsize::new(0);
    let passed = AtomicUsize::new(0);
    let started = Instant::now();
    std::thread::scope(|s| -> Result<()> {
        let mut handles = Vec::with_capacity(workers);
        for wid in 0..workers {
            let next_ref = &next;
            let passed_ref = &passed;
            let cpus_ref = &cpus;
            handles.push(s.spawn(move || -> Result<()> {
                if !cpus_ref.is_empty() {
                    affinity::pin_current_thread(cpus_ref[wid % cpus_ref.len()]);
                }
                loop {
                    let i = next_ref.fetch_add(1, Ordering::Relaxed);
                    if i >= trials {
                        break;
                    }
                    let cfg = template.materialize_config(
                        i as u64,
                        (i as u64) + 1,
                        0..u64::MAX,
                        false,
                        false,
                        parallel_inside,
                    );
                    let eval = ClusterRun::evaluate_in_memory(cfg, None)?;
                    if eval.passed {
                        passed_ref.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Ok(())
            }));
        }
        for h in handles {
            h.join().expect("bench worker panicked")?;
        }
        Ok(())
    })?;
    Ok((started.elapsed(), passed.load(Ordering::Relaxed)))
}

#[allow(clippy::too_many_arguments, reason = "benchmark helper")]
fn bench_old_record(
    home: &Home,
    guest: &Guest,
    spec: &ClusterSpecFile,
    spec_dir: &std::path::Path,
    spec_src: &str,
    base_opts: &ClusterRunOptions,
    trials: usize,
    workers: usize,
) -> Result<Duration> {
    let next = AtomicUsize::new(0);
    let started = Instant::now();
    std::thread::scope(|s| -> Result<()> {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let next_ref = &next;
            handles.push(s.spawn(move || -> Result<()> {
                loop {
                    let i = next_ref.fetch_add(1, Ordering::Relaxed);
                    if i >= trials {
                        break;
                    }
                    let mut opts = base_opts.clone();
                    opts.seed = i as u64;
                    opts.schedule = (i as u64) + 1;
                    opts.keyframes = Keyframes::Skip;
                    let prep = prepare_cluster(home, guest, spec, spec_dir, spec_src, &opts)?;
                    let _ = ClusterRun::record(home, &prep, Keyframes::Skip, false, None)?;
                }
                Ok(())
            }));
        }
        for h in handles {
            h.join().expect("old bench worker panicked")?;
        }
        Ok(())
    })?;
    Ok(started.elapsed())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("cluster") {
        match args.get(2).map(String::as_str) {
            Some("_worker") => return rewind_vmm::cluster::run_process_worker_stdio(),
            Some("_explore-worker") => return rewind_core::explore::run_explore_worker_stdio(),
            _ => {}
        }
    }
    let warm_only = args.iter().any(|a| a == "--warm-only");
    let guest = resolve_guest()?;
    let tmp_dir = std::env::temp_dir().join(format!("rewind-bench-explore-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir)?;
    let home = Home::at(tmp_dir.join("home"))?;
    let base_opts = ClusterRunOptions {
        epoch: Some(1_700_000_000),
        ..ClusterRunOptions::default()
    };

    let ncpus = std::thread::available_parallelism().map_or(1, usize::from);
    let allowed = affinity::allowed_cpus();
    println!(
        "=== Rewind Exploration Baseline (arch={}, cpus={}, allowed_cpuset={:?}) ===",
        std::env::consts::ARCH,
        ncpus,
        allowed
    );

    let mut counts: Vec<usize> = vec![1, 2, 4, 8, ncpus]
        .into_iter()
        .filter(|&w| w <= ncpus)
        .collect();
    counts.sort_unstable();
    counts.dedup();

    if !warm_only {
    // 1. Boot-only vs. workload wall time
    let boot_spec = make_spec(
        "boot-only-2n",
        vec![
            ("n1", vec!["/bin/true"], "driver"),
            ("n2", vec!["/bin/true"], "driver"),
        ],
    );
    let work_spec = make_spec(
        "work-2n",
        vec![
            (
                "n1",
                vec![
                    "/bin/sh",
                    "-c",
                    "i=0; while [ $i -lt 300 ]; do i=$((i+1)); done; sleep 0.05",
                ],
                "driver",
            ),
            (
                "n2",
                vec![
                    "/bin/sh",
                    "-c",
                    "i=0; while [ $i -lt 300 ]; do i=$((i+1)); done; sleep 0.05",
                ],
                "driver",
            ),
        ],
    );
    let boot_src = serde_json::to_string(&boot_spec)?;
    let work_src = serde_json::to_string(&work_spec)?;
    let boot_tpl =
        PreparedClusterTemplate::prepare(&home, &guest, &boot_spec, &tmp_dir, &boot_src, &base_opts)?;
    let work_tpl =
        PreparedClusterTemplate::prepare(&home, &guest, &work_spec, &tmp_dir, &work_src, &base_opts)?;

    // Warm up once
    let _ = ClusterRun::evaluate_in_memory(
        boot_tpl.materialize_config(0, 0, 0..u64::MAX, false, false, false),
        None,
    )?;

    let mut boot_ms = Vec::new();
    let mut work_ms = Vec::new();
    for i in 0..5u64 {
        let r = ClusterRun::evaluate_in_memory(
            boot_tpl.materialize_config(i, 0, 0..u64::MAX, false, false, false),
            None,
        )?;
        boot_ms.push(r.wall_ms);
        let r2 = ClusterRun::evaluate_in_memory(
            work_tpl.materialize_config(i, 0, 0..u64::MAX, false, false, false),
            None,
        )?;
        work_ms.push(r2.wall_ms);
    }
    let avg_boot = boot_ms.iter().sum::<u64>() as f64 / boot_ms.len() as f64;
    let avg_work = work_ms.iter().sum::<u64>() as f64 / work_ms.len() as f64;
    println!("\n[1] Boot-only vs. workload (2-node, sequential, DirtyLog::Off, 5 runs):");
    println!("    boot-only: {avg_boot:.1} ms/run  ({boot_ms:?})");
    println!(
        "    workload : {avg_work:.1} ms/run  ({work_ms:?}, delta={:.1} ms)",
        avg_work - avg_boot
    );

    // 2. Pages dirtied per node vs. virtual time + 5. restore_in_place profile
    let dirty_spec = make_spec(
        "dirty-2n",
        vec![
            (
                "n1",
                vec![
                    "/bin/sh",
                    "-c",
                    "i=0; while [ $i -lt 5000 ]; do i=$((i+1)); echo $i >/tmp/f; done",
                ],
                "driver",
            ),
            (
                "n2",
                vec![
                    "/bin/sh",
                    "-c",
                    "i=0; while [ $i -lt 5000 ]; do i=$((i+1)); echo $i >/tmp/f; done",
                ],
                "driver",
            ),
        ],
    );
    let dirty_src = serde_json::to_string(&dirty_spec)?;
    let dirty_tpl = PreparedClusterTemplate::prepare(
        &home, &guest, &dirty_spec, &tmp_dir, &dirty_src, &base_opts,
    )?;
    let mut mem_pages = MemPages::default();
    let mut c = Cluster::boot(
        dirty_tpl.materialize_config(0, 0, 0..u64::MAX, false, false, false),
        DirtyLog::On,
    )?;
    let mut collector = TraceCollectObserver::new(2);
    let marks_ms = [50u64, 150, 300, 600];
    let mut chain = Vec::new();
    let mut last_step: Option<u64> = None;
    let mut node_parents: Vec<Option<u64>> = vec![None, None];
    println!("\n[2] Dirty pages per node vs. virtual time (DirtyLog::On, 2-node 128 MiB each):");
    for &ms in &marks_ms {
        let _ = c.run(&mut collector, Some(ms * 1_000_000), None)?;
        let ckf = c.keyframe(&mut mem_pages, last_step, &node_parents)?;
        let p0 = ckf.nodes[0].keyframe.as_ref().map_or(0, |k| k.pages.len());
        let p1 = ckf.nodes[1].keyframe.as_ref().map_or(0, |k| k.pages.len());
        println!(
            "    at {:>4}ms VT (step {:>6}): node0={:>5} pages ({:>5.1} MiB)  node1={:>5} pages ({:>5.1} MiB)",
            ckf.cluster_ns / 1_000_000,
            ckf.cluster_step,
            p0,
            (p0 as f64 * 4.0) / 1024.0,
            p1,
            (p1 as f64 * 4.0) / 1024.0,
        );
        last_step = Some(ckf.cluster_step);
        for (i, nk) in ckf.nodes.iter().enumerate() {
            if let Some(kf) = &nk.keyframe {
                node_parents[i] = Some(kf.step);
            }
        }
        chain.push(ckf);
    }

    // 5. restore_in_place profile (rewind back to chain[0] after advancing 100ms VT)
    println!("\n[5] Cluster::restore_in_place profile (advance +100ms VT, rewind to 50ms root, 5 cycles):");
    let root_chain = &chain[..1];
    let root_ns = root_chain[0].cluster_ns;
    let mut restore_times_ms = Vec::new();
    let mut total_rewritten = 0usize;
    let mut advance_times_ms = Vec::new();
    for _ in 0..5 {
        let t_r = Instant::now();
        let stats = c.restore_in_place(root_chain, &mem_pages, &collector.records)?;
        restore_times_ms.push(t_r.elapsed().as_secs_f64() * 1000.0);
        total_rewritten += stats.pages_rewritten;
        let t_a = Instant::now();
        let mut noop = NoopObserver;
        let _ = c.run(&mut noop, Some(root_ns + 100_000_000), None)?;
        advance_times_ms.push(t_a.elapsed().as_secs_f64() * 1000.0);
    }
    let avg_restore = restore_times_ms.iter().sum::<f64>() / restore_times_ms.len() as f64;
    let avg_adv = advance_times_ms.iter().sum::<f64>() / advance_times_ms.len() as f64;
    println!(
        "    avg restore_in_place: {avg_restore:.2} ms  (avg pages_rewritten={:.0}, avg +100ms VT run={avg_adv:.2} ms)",
        total_rewritten as f64 / restore_times_ms.len() as f64
    );

    // 3. DirtyLog::On vs DirtyLog::Off throughput
    println!("\n[3] DirtyLog::Off vs DirtyLog::On (10 sequential runs of work-2n):");
    let t_off = Instant::now();
    for i in 0..10u64 {
        let mut cl = Cluster::boot(
            work_tpl.materialize_config(i, 1, 0..u64::MAX, false, false, false),
            DirtyLog::Off,
        )?;
        let mut noop = NoopObserver;
        let _ = cl.run(&mut noop, None, None)?;
    }
    let d_off = t_off.elapsed().as_secs_f64() * 1000.0 / 10.0;

    let t_on = Instant::now();
    for i in 0..10u64 {
        let mut cl = Cluster::boot(
            work_tpl.materialize_config(i, 1, 0..u64::MAX, false, false, false),
            DirtyLog::On,
        )?;
        let mut noop = NoopObserver;
        let _ = cl.run(&mut noop, None, None)?;
    }
    let d_on = t_on.elapsed().as_secs_f64() * 1000.0 / 10.0;
    println!(
        "    DirtyLog::Off: {d_off:.1} ms/run | DirtyLog::On: {d_on:.1} ms/run | overhead: {:+.1}%",
        ((d_on - d_off) / d_off) * 100.0
    );

    // 4. Scaling benchmark: old record+prepare+parallel=true vs new inmem+template+parallel=false
    let trials = (ncpus * 2).max(16);
    println!("\n[4] Parallel scaling on work-2n ({trials} trials per point):");

    let (base_dur, _) = bench_parallel_inmem(&work_tpl, trials, 1, false, true)?;
    let base_rate = trials as f64 / base_dur.as_secs_f64();
    println!(
        "    NEW (in-mem, tpl, seq, pinned) j={:>2}: {:>6.2}s  ({:>6.1} runs/s, 1.00x)",
        1,
        base_dur.as_secs_f64(),
        base_rate
    );
    for &w in counts.iter().skip(1) {
        let (dur, ok) = bench_parallel_inmem(&work_tpl, trials, w, false, true)?;
        let rate = trials as f64 / dur.as_secs_f64();
        println!(
            "    NEW (in-mem, tpl, seq, pinned) j={:>2}: {:>6.2}s  ({:>6.1} runs/s, {:.2}x, ok={ok}/{trials})",
            w,
            dur.as_secs_f64(),
            rate,
            rate / base_rate
        );
    }
    let old_home = Home::at(tmp_dir.join("old-home"))?;
    let old_w = counts.last().copied().unwrap_or(1);
    let old_dur = bench_old_record(
        &old_home,
        &guest,
        &work_spec,
        &tmp_dir,
        &work_src,
        &base_opts,
        trials,
        old_w,
    )?;
    let old_rate = trials as f64 / old_dur.as_secs_f64();
    println!(
        "    OLD (record, prep, par=true)   j={:>2}: {:>6.2}s  ({:>6.1} runs/s, {:.2}x vs 1-core new)",
        old_w,
        old_dur.as_secs_f64(),
        old_rate,
        old_rate / base_rate
    );
    }

    // 6. Step 2: In-RAM Cluster::checkpoint() / Cluster::rewind() proof & latency
    println!("\n[6] In-RAM Cluster::checkpoint / rewind proof & latency (work-2n + guest RNG reseed):");
    let rng_spec = make_spec(
        "rng-branch-2n",
        vec![
            (
                "n1",
                vec![
                    "/bin/sh",
                    "-c",
                    "sleep 0.05; od -An -N8 -tx8 /dev/urandom; i=0; while [ $i -lt 300 ]; do i=$((i+1)); done",
                ],
                "driver",
            ),
            (
                "n2",
                vec![
                    "/bin/sh",
                    "-c",
                    "sleep 0.05; od -An -N8 -tx8 /dev/urandom; i=0; while [ $i -lt 300 ]; do i=$((i+1)); done",
                ],
                "driver",
            ),
        ],
    );
    let rng_src = serde_json::to_string(&rng_spec)?;
    let rng_tpl =
        PreparedClusterTemplate::prepare(&home, &guest, &rng_spec, &tmp_dir, &rng_src, &base_opts)?;
    let mut warm_c = Cluster::boot(
        rng_tpl.materialize_config(0, 0, 0..u64::MAX, false, false, false),
        DirtyLog::On,
    )?;
    let mut noop = NoopObserver;
    let _ = warm_c.run(&mut noop, Some(40_000_000), None)?;
    let cp = warm_c.checkpoint()?;
    let ram_before = warm_c.ram_hashes()?;

    let run_and_hash = |cl: &mut Cluster, branch: Option<&BranchConfig>| -> Result<(f64, usize, [u8; 32])> {
        let t0 = Instant::now();
        let st = match branch {
            Some(b) => cl.rewind_with_branch(cp, b)?,
            None => cl.rewind(cp)?,
        };
        let rewind_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let mut obs = TraceCollectObserver::new(2);
        let _ = cl.run(&mut obs, None, None)?;
        let mut h = blake3::Hasher::new();
        for node_recs in &obs.records {
            for (step, rec) in node_recs {
                h.update(&step.to_le_bytes());
                h.update(rec);
            }
        }
        Ok((rewind_ms, st.pages_rewritten, *h.finalize().as_bytes()))
    };

    let (r1_ms, p1, hash_same_1) = run_and_hash(&mut warm_c, None)?;
    // Verify rewind restores full guest physical RAM bit-for-bit!
    let t_first_real_rw = Instant::now();
    let first_real_st = warm_c.rewind(cp)?;
    let first_real_rw_ms = t_first_real_rw.elapsed().as_secs_f64() * 1000.0;
    let ram_after_1 = warm_c.ram_hashes()?;
    assert_eq!(ram_before, ram_after_1, "full RAM hash mismatch after rewind!");

    // Also test crash-parked VM preservation on node 0!
    warm_c.apply_fault_now(&rewind_vmm::net::FaultKind::Crash { node: 0 }, &mut noop)?;
    let t_crash_rw = Instant::now();
    let crash_st = warm_c.rewind(cp)?;
    let crash_rw_ms = t_crash_rw.elapsed().as_secs_f64() * 1000.0;
    let ram_after_crash = warm_c.ram_hashes()?;
    assert_eq!(
        ram_before, ram_after_crash,
        "full RAM hash mismatch after crash + rewind!"
    );

    let (r2_ms, p2, hash_same_2) = run_and_hash(&mut warm_c, None)?;
    assert_eq!(
        hash_same_1, hash_same_2,
        "trace hash diverged across identical rewinds!"
    );

    let b1 = BranchConfig {
        seed: 101,
        schedule: 1,
        fault_window: 0..u64::MAX,
        ..BranchConfig::default()
    };
    let b2 = BranchConfig {
        seed: 202,
        schedule: 1,
        fault_window: 0..u64::MAX,
        ..BranchConfig::default()
    };
    let (rb1_ms, pb1, hash_b1_a) = run_and_hash(&mut warm_c, Some(&b1))?;
    let (rb2_ms, pb2, hash_b2) = run_and_hash(&mut warm_c, Some(&b2))?;
    let (rb3_ms, pb3, hash_b1_b) = run_and_hash(&mut warm_c, Some(&b1))?;
    assert_ne!(
        hash_b1_a, hash_b2,
        "different branch seeds must diverge guest RNG / trace!"
    );
    assert_eq!(
        hash_b1_a, hash_b1_b,
        "re-running same branch seed from checkpoint must be bit-for-bit identical!"
    );
    println!(
        "    PASS: full-RAM bit-exact after rewind & crash+rewind; trace bit-exact; guest RNG reseed diverges & replays identically"
    );
    println!(
        "    rewind latency: first_real={first_real_rw_ms:.2} ms ({}p), rb1={rb1_ms:.2} ms ({pb1}p), rb2={rb2_ms:.2} ms ({pb2}p), rb3={rb3_ms:.2} ms ({pb3}p), empty={r1_ms:.2}/{r2_ms:.2} ms ({p1}/{p2}p), after-crash={crash_rw_ms:.2} ms ({}p)",
        first_real_st.pages_rewritten, crash_st.pages_rewritten
    );

    // 7. Multi-process warm ExplorePool scaling (first-wave vs steady-state)
    let warm_trials = (ncpus * 16).max(64);
    let branches: Vec<BranchConfig> = (0..warm_trials as u64)
        .map(|i| BranchConfig {
            seed: i + 1,
            schedule: i + 1,
            fault_window: 0..u64::MAX,
            ..BranchConfig::default()
        })
        .collect();
    let pool_cfg = rng_tpl.materialize_config(0, 0, 0..u64::MAX, false, false, false);
    println!("\n[7] Multi-process warm ExplorePool scaling ({warm_trials} branches from 40ms root):");
    let mut pool_base_rate = 0.0;
    for &w in &counts {
        let mut pool = ExplorePool::spawn(&pool_cfg, 40_000_000, w)?;
        let boot_ms = pool.avg_boot_ms();
        // Wave 1 (cold first rewind per worker — triggers lazy origin scratch if needed)
        let t_w1 = Instant::now();
        let w1 = pool.run_branches(&branches[..w], None, None, |_| {})?;
        let w1_dur = t_w1.elapsed();
        let w1_rw_ms = w1.iter().map(|o| o.rewind_us).sum::<u64>() as f64
            / w1.len().max(1) as f64
            / 1000.0;
        let w1_run_ms = w1.iter().map(|o| o.wall_ms).sum::<u64>() as f64 / w1.len().max(1) as f64;

        // Wave 2 (steady-state warm branches)
        let t_run = Instant::now();
        let outcomes = pool.run_branches(&branches, None, None, |_| {})?;
        let dur = t_run.elapsed();
        let rate = outcomes.len() as f64 / dur.as_secs_f64();
        if pool_base_rate == 0.0 {
            pool_base_rate = rate;
        }
        let ok = outcomes.iter().filter(|o| o.passed).count();
        let mut rw_us: Vec<u64> = outcomes.iter().map(|o| o.rewind_us).collect();
        rw_us.sort_unstable();
        let p50_rw_ms = rw_us[rw_us.len() / 2] as f64 / 1000.0;
        let max_rw_ms = *rw_us.last().unwrap_or(&0) as f64 / 1000.0;
        let avg_rw_ms = rw_us.iter().sum::<u64>() as f64 / rw_us.len().max(1) as f64 / 1000.0;
        let avg_run_ms = outcomes.iter().map(|o| o.wall_ms).sum::<u64>() as f64
            / outcomes.len().max(1) as f64;
        let avg_pages = outcomes.iter().map(|o| o.pages_rewritten).sum::<usize>() as f64
            / outcomes.len().max(1) as f64;
        let avg_step = outcomes.iter().map(|o| o.cluster_step).sum::<u64>() as f64
            / outcomes.len().max(1) as f64;
        println!(
            "    WARM POOL j={:>2}: {:>5.2}s ({:>6.1} br/s, {:.2}x) | rw avg={avg_rw_ms:.2}ms p50={p50_rw_ms:.2}ms max={max_rw_ms:.2}ms ({avg_pages:.0}p) | run={avg_run_ms:.2}ms (step={avg_step:.0}) | wave1={:.0}ms (rw={w1_rw_ms:.1}ms, run={w1_run_ms:.1}ms) | boot={boot_ms:.0}ms ok={ok}/{warm_trials}",
            w,
            dur.as_secs_f64(),
            rate,
            rate / pool_base_rate,
            w1_dur.as_secs_f64() * 1000.0,
        );
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
    Ok(())
}
