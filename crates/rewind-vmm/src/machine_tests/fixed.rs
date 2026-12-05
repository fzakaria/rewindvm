//! Test an interrupt immediately after a chosen conditional branch.
//! Decode control transfers from the stopped vCPU.
use super::*;
use crate::debug::DebugStop;
use crate::snapshot::{Keyframe, Pages, ZERO_PAGE};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

const CMDLINE: &str =
    "nolapic_timer lpj=1000000 panic=-1 rdinit=/init loglevel=7 mitigations=off rewind.cpus=1";
const MEMORY: u64 = 256 << 20;
const QUANTUM_NS: u64 = 5000;
const SMALL: u64 = 256;
const LARGE: u64 = 1024;
const LATE: u64 = 0;
const MAX_MARGIN: u64 = 131_072;
const SKID_FACTOR: u64 = 2;
const NO_STEPPING_MARGIN: u64 = 0;

const LEAK: &[u8] = b"TF leaked";

#[derive(Default)]
struct Trial {
    records: Vec<(u64, Vec<u8>)>,
    points: Vec<(u64, u64, u64)>,
    retries: usize,
    iretraps: usize,
    pages: PagesInMemory,
    frames: Vec<Keyframe>,
}

impl Trial {
    // A missing page in a full snapshot is all zeroes.
    fn read(&self, memory: &BTreeMap<u32, [u8; 32]>, page: u32) -> Result<[u8; PAGE_SIZE]> {
        let mut bytes = [0; PAGE_SIZE];
        if let Some(hash) = memory.get(&page)
            && *hash != ZERO_PAGE
        {
            self.pages.get(hash, &mut bytes)?;
        }
        Ok(bytes)
    }
}

impl Observer for Trial {
    fn record(&mut self, step: u64, bytes: &[u8]) {
        self.records.push((step, bytes.to_vec()));
    }
}

#[test]
#[ignore = "needs tests/fixed-preempt.sh, KVM and an exact branch counter"]
fn fixed_preemption() -> Result<()> {
    // Compare independent boots with different overflow margins, including
    // a forced late interrupt. No boot can read an earlier list of points.
    let mut cfg = config(CpuModel::V3Compat);
    cfg.kernel = std::env::var("REWIND_KERNEL")?.into();
    cfg.initrd = std::fs::read(std::env::var("FIXED_INITRD")?)?;
    cfg.cmdline = CMDLINE.into();
    cfg.mem_bytes = MEMORY;
    cfg.quantum = QUANTUM_NS;
    cfg.clock = ClockSource::Branches(match std::env::var("FIXED_VENDOR")?.as_str() {
        "AuthenticAMD" => CounterEvent::AmdRetiredConditionalBranches,
        "GenuineIntel" => CounterEvent::IntelRetiredConditionalBranches,
        other => bail!("unsupported CPU {other}"),
    });

    if let Ok(seed) = std::env::var("FIXED_SCHEDULE") {
        cfg.schedule.seed = seed.parse()?;
        cfg.schedule.window = 0..u64::MAX;
    }

    let reference = trial(&cfg, None)?;
    assert!(!reference.points.is_empty());

    // Stop on an earlier visit to the same instruction in the spin
    // loop. Resume mid-step, miss the timer, and compare the entire VM.
    if std::env::var_os("FIXED_HANDOFF").is_some() {
        use crate::debug::{Stepping, Trap};
        let (step, _, ip) = reference.points[0];
        let mut live = cfg.clone();
        live.preemption = Preemption::FixedV1;
        let mut m = Machine::boot(&live, DirtyLog::On)?;
        let mut resumed = Trial::default();
        m.run(Some(step - 1), &mut resumed)?;
        m.set_debug(Stepping::No, &[Trap::Execute(ip)])?;
        assert_eq!(
            m.run(Some(step), &mut resumed)?,
            Outcome::Debug(DebugStop::Breakpoint(ip))
        );
        assert!(m.branch_count()?.unwrap() > m.branches());
        m.clear_debug()?;
        m.set_preemption_margin(LATE);
        assert_eq!(m.run(Some(step), &mut resumed)?, Outcome::Paused);
        let frame = m.keyframe(&mut resumed.pages, None)?;
        let expected = &reference.frames[0];
        let diff = expected.state_differences(&frame)?;
        assert!(diff.is_empty(), "{diff:?}");
        assert_eq!(expected.pages, frame.pages);
    }

    // Measure the cost of a wider margin against the same reference.
    let mut margins = vec![SMALL, LARGE, LATE];
    // Cross at least one first write to an unmapped page during the walk.
    const FAULT_MARGIN: u64 = 16_384;
    let faults = std::env::var_os("FIXED_FAULT").is_some();
    if faults {
        margins.push(FAULT_MARGIN);
    }
    if let Ok(value) = std::env::var("FIXED_MARGIN") {
        let margin = value.parse()?;
        assert!((LARGE..=MAX_MARGIN).contains(&margin));
        margins.push(margin);
    }

    for margin in margins {
        let other = trial(&cfg, Some(margin))?;
        if faults && margin == FAULT_MARGIN {
            assert!(other.iretraps > 0, "missed the page fault return");
        }
        if margin == LATE {
            assert!(other.retries >= other.points.len());
        }

        assert_eq!(reference.points, other.points);
        compare(&reference, &other)?;
    }

    // A finite guest can continue past T without the timer. Check that
    // merely observing the boundary leaves its next exit unchanged.
    if std::env::var_os("FIXED_CONTROL").is_some() {
        let (step, count, ip) = reference.points[0];
        let (plain, end) = control(&cfg, step, Control::Uninterrupted)?;
        let (observed, _) = control(&cfg, step, Control::Suppress { count, ip })?;
        compare(&plain, &observed)?;

        // Force the ordinary exit to win during the final approach.
        let (early, _) = control(&cfg, step, Control::ExitFirst(end + 1))?;
        compare(&plain, &early)?;
        eprintln!("both controls matched at step {step}");
    }

    // Go exits successfully when a filter matches nothing. Require the
    // original HTTP/2 reproducer to run and pass before testing progress.
    if std::env::var_os("FIXED_HTTP").is_some() {
        const PASS: &str = "--- PASS: TestServerKeepAlivesEnabled/h2 ";
        let lines = rewind_trace::Trace::decode(&reference.records)?.lines_until(u64::MAX);
        assert!(
            lines.iter().any(|line| line.text.contains(PASS)),
            "{lines:?}"
        );

        // Without preemption, bound the wait for the first missing exit
        // by guest work. Wall time would depend on the host load.
        const EXTRA_BRANCHES: u64 = 100_000_000;
        let (step, count, _) = reference.points[0];
        let mut m = Machine::boot(&cfg, DirtyLog::On)?;
        m.set_branch_stop(Some(count + EXTRA_BRANCHES), NO_STEPPING_MARGIN)?;
        let stop = m.run(Some(step), &mut Trial::default())?;
        eprintln!(
            "exit-only control: {stop:?} step {}, branch {}, pc {:#x}",
            m.step(),
            m.branch_count()?.unwrap(),
            m.registers()?.rip
        );
        assert!(matches!(
            stop,
            Outcome::Debug(DebugStop::PassedBranches | DebugStop::Branches)
        ));
        assert_eq!(m.step(), step - 1);
    }
    Ok(())
}

enum Control {
    Uninterrupted,
    Suppress { count: u64, ip: u64 },
    ExitFirst(u64),
}

fn control(cfg: &Config, step: u64, mode: Control) -> Result<(Trial, u64)> {
    // Suppress the timer so each path reaches the same ordinary exit.
    let mut m = Machine::boot(cfg, DirtyLog::On)?;
    let mut result = Trial::default();
    if let Control::Suppress { count, .. } | Control::ExitFirst(count) = mode {
        const CONTROL_MARGIN: u64 = 16_384;
        assert_eq!(m.run(Some(step - 1), &mut result)?, Outcome::Paused);
        m.config.preemption = Preemption::FixedV1;
        m.preempt.observe = Some(count);
        m.set_preemption_margin(CONTROL_MARGIN);
        let outcome = m.run(Some(step), &mut result)?;
        m.config.preemption = Preemption::AtExits;
        if let Control::Suppress { ip, .. } = mode {
            assert_eq!(outcome, Outcome::Debug(DebugStop::Branches));
            assert_eq!(m.registers()?.rip, ip);
        } else {
            assert_eq!(outcome, Outcome::Paused);
            assert_eq!(m.step(), step);
        }
    }
    assert_eq!(m.run(Some(step), &mut result)?, Outcome::Paused);
    result.frames.push(m.keyframe(&mut result.pages, None)?);
    Ok((result, m.branch_count()?.unwrap()))
}

fn compare(reference: &Trial, other: &Trial) -> Result<()> {
    assert_eq!(reference.frames.len(), other.frames.len());

    // A rollback can change which pages KVM marks dirty. Compare the
    // bytes of both machines after applying each delta to its parent.
    let mut expected = BTreeMap::new();
    let mut actual = BTreeMap::new();
    for (left, right) in reference.frames.iter().zip(&other.frames) {
        let diff = left.state_differences(right)?;
        assert!(diff.is_empty(), "step {}: {diff:?}", left.step);
        let mut changed = BTreeSet::new();
        for (frame, memory) in [(left, &mut expected), (right, &mut actual)] {
            for &(page, hash) in &frame.pages {
                memory.insert(page, hash);
                changed.insert(page);
            }
        }
        if left.pages.len() != right.pages.len() {
            eprintln!(
                "step {}: {} vs {} dirty pages",
                left.step,
                left.pages.len(),
                right.pages.len()
            );
        }
        for page in changed {
            let a = reference.read(&expected, page)?;
            let b = other.read(&actual, page)?;
            if a == b {
                continue;
            }
            if let Some(i) = a.iter().zip(&b).position(|(x, y)| x != y) {
                bail!(
                    "step {}, RAM at {:#x}: {:#x} vs {:#x}",
                    left.step,
                    page as usize * PAGE_SIZE + i,
                    a[i],
                    b[i]
                );
            }
        }
    }

    // Compare every guest record, including the printed spin counts.
    assert_eq!(reference.records.len(), other.records.len());
    for (left, right) in reference.records.iter().zip(&other.records) {
        assert_eq!(left, right);
    }
    Ok(())
}

fn trial(cfg: &Config, first: Option<u64>) -> Result<Trial> {
    // Roll back to the preceding interrupt or boot. The checkpoint
    // includes the guest's pending writes and unflushed context switches.
    let start = Instant::now();
    let mut cfg = cfg.clone();
    cfg.preemption = Preemption::FixedV1;
    let mut m = Machine::boot(&cfg, DirtyLog::On)?;
    let mut saved = m.checkpoint()?;
    let mut prefix = 0;
    let mut margin = first;
    let mut result = Trial::default();
    loop {
        m.preempt.forced_margin = margin;
        match m.run_once(Some(m.step() + 1), &mut result) {
            Ok(Outcome::Paused) => {}
            Ok(Outcome::Stopped(Stop::Guest(GuestExit::PowerOff))) => break,
            Ok(other) => bail!("unexpected stop {other:?}"),
            Err(error) => {
                let Some(skid) = error.downcast_ref::<Skid>() else {
                    return Err(error);
                };
                let previous = margin.unwrap_or(LARGE);
                if previous >= MAX_MARGIN {
                    return Err(error);
                }
                eprintln!("margin {previous}, {skid}");
                let measured = skid.past.saturating_add(previous);
                margin = Some(
                    measured
                        .saturating_mul(SKID_FACTOR)
                        .clamp(LARGE, MAX_MARGIN),
                );
                m.rewind(saved, &NoPages)?;
                result.records.truncate(prefix);
                result.retries += 1;
                continue;
            }
        }
        let Some(point) = m.preempt.delivered.take() else {
            continue;
        };
        result.points.push(point);

        // Capture CPU, devices and memory for comparison. A wider retry
        // margin applies only to the interval that missed.
        let parent = result.frames.last().map(|k| k.step);
        result.frames.push(m.keyframe(&mut result.pages, parent)?);
        saved = m.checkpoint()?;
        prefix = result.records.len();
        margin = first;
    }

    result.iretraps = m.preempt.iretraps;
    // A guest that noticed TF or died before reporting success must fail.
    eprintln!(
        "margin {first:?}, {:?}, {:?}",
        start.elapsed(),
        result.points
    );
    for (_, bytes) in &result.records {
        assert!(!bytes.windows(LEAK.len()).any(|w| w == LEAK), "TF leaked");
    }
    assert_eq!(
        rewind_trace::Trace::decode(&result.records)?
            .job_exit()
            .unwrap()
            .status,
        0
    );
    Ok(result)
}
