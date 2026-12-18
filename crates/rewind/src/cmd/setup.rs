//! The `rewind` subcommands about this machine: its performance counters,
//! what rewind needs of it, and the completions and man pages the packages
//! install.

use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::CommandFactory;
use rewind_core::{Guest, Home};

use crate::{Cli, Generate, PmuAction, doctor, exit};

pub(crate) fn doctor(home: &Home) -> Result<ExitCode> {
    println!("rewind {}", rewind_core::VERSION);
    let found = doctor::findings(home);
    for finding in &found {
        println!("{}", finding.line(crate::color::stdout()));
    }
    let failed = found.iter().any(|f| f.level == doctor::Level::Fail);
    Ok(if failed {
        ExitCode::from(exit::DIFFERS)
    } else {
        ExitCode::SUCCESS
    })
}

/// The arguments of `rewind pmu`.
#[derive(clap::Args)]
pub(crate) struct PmuArgs {
    #[command(subcommand)]
    pub(crate) action: PmuAction,
}

pub(crate) fn pmu(home: &Home, args: PmuArgs) -> Result<ExitCode> {
    let PmuArgs { action } = args;
    let vendor = rewind_core::pmu::Vendor::detect()?;
    match action {
        PmuAction::Enable => pmu_enable(),
        PmuAction::Selftest => pmu_selftest(),
        PmuAction::Status => {
            println!("cpu: {vendor}");
            let needs = vendor.needs_workaround();
            let known = needs && rewind_core::pmu::workaround_known();
            if needs {
                let state = match (rewind_core::pmu::workaround_set(), known) {
                    (Some(true), _) => "set",
                    (Some(false), _) => "not set",
                    (None, true) => "set by `rewind pmu enable` this boot",
                    (None, false) => "not known to be set this boot",
                };
                println!("amd workaround (MSR 0xc0011020 bit 54): {state}");
            }
            if let Some(p) = rewind_core::pmu::perf_event_paranoid() {
                println!("perf_event_paranoid: {p}");
            }
            let guest = Guest::from_env()?;
            let t = rewind_core::pmu::selftest(&guest)?;

            // A verdict from only some kinds of core holds for this
            // process, not for the boot, so it is not cached.
            if t.covers_every_kind() {
                rewind_core::pmu::remember(home, known, t.exact)?;
            }
            let usable = rewind_core::pmu::counter_usable(needs, known, t.exact);
            let verdict = if t.exact {
                "exact at every step"
            } else {
                "NOT exact"
            };
            match t.runs.as_slice() {
                [one] if one.kind.is_none() => {
                    for count in &one.probes {
                        println!("probe {}: {}", count.probe.name(), probe_result(count));
                    }
                    println!(
                        "self-test: {} and {} branches, {verdict}",
                        one.counts[0], one.counts[1]
                    );
                }
                runs => {
                    for run in runs {
                        let kind = run.kind.as_deref().unwrap_or("this CPU");
                        for count in &run.probes {
                            println!(
                                "probe {} on {kind}: {}",
                                count.probe.name(),
                                probe_result(count)
                            );
                        }
                        println!(
                            "self-test on {kind}: {} and {} branches",
                            run.counts[0], run.counts[1]
                        );
                    }
                    for kind in &t.untested {
                        println!("self-test on {kind}: not run, this process may not run there");
                    }
                    if !t.covers_every_kind() {
                        println!(
                            "self-test: {verdict} on the kinds of core it ran on; not kept \
                             for this boot, as later runs may use the others"
                        );
                    } else if t.exact {
                        println!("self-test: {verdict}, alike on every kind of core");
                    } else {
                        println!("self-test: {verdict}, or not alike on every kind of core");
                    }
                }
            }
            // On AMD an exact self-test without the workaround is
            // luck, and says so.
            if t.exact && !usable {
                println!(
                    "the self-test agreed this time, but without the workaround this \
                         CPU's counter is not reliably exact; set it with `sudo rewind pmu enable`"
                );
            }
            if usable {
                println!("runs will use counter time");
            } else {
                println!(
                    "runs will use exit time; see {}",
                    rewind_core::pmu::DOCS_URL
                );
            }
            Ok(if usable {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(exit::DIFFERS)
            })
        }
    }
}

/// What the counter made of a probe's known answer.
fn probe_result(count: &rewind_core::pmu::ProbeCount) -> String {
    match count.counted {
        Some(counted) if count.matches() => format!("{counted} branches, as built"),
        Some(counted) => format!("{counted} branches, built with {}", count.expected),
        None => format!("no count, built with {} branches", count.expected),
    }
}

/// The arguments of `rewind generate`.
#[derive(clap::Args)]
pub(crate) struct GenerateArgs {
    #[command(subcommand)]
    pub(crate) what: Generate,
}

pub(crate) fn generate(args: GenerateArgs) -> Result<ExitCode> {
    let GenerateArgs { what } = args;
    write_generated(what)
}

/// `rewind generate`: completions on standard output, or man pages in a
/// directory.
fn write_generated(what: Generate) -> Result<ExitCode> {
    match what {
        Generate::Completions { shell } => completions(shell, &mut std::io::stdout()),
        Generate::Man { dir } => {
            std::fs::create_dir_all(&dir)?;
            clap_mangen::generate_to(Cli::command(), &dir)
                .with_context(|| format!("writing man pages to {}", dir.display()))?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `shell`'s completions for every command and option, written to `out`.
fn completions(shell: clap_complete::Shell, out: &mut dyn std::io::Write) {
    clap_complete::generate(shell, &mut Cli::command(), "rewind", out);
}

/// `rewind pmu enable`: sets the AMD branch counter workaround on every
/// CPU, until reboot, where the CPU needs it.
pub(crate) fn pmu_enable() -> Result<ExitCode> {
    let vendor = rewind_core::pmu::Vendor::detect()?;
    if !vendor.needs_workaround() {
        println!("{vendor}: no workaround needed");
        return Ok(ExitCode::SUCCESS);
    }
    let n = rewind_core::pmu::enable_workaround()?;
    println!("set the branch counter workaround on {n} CPUs, until reboot");
    Ok(ExitCode::SUCCESS)
}

/// `rewind pmu selftest`: runs the self-test and keeps its verdict for
/// every user of the host this boot, so that runs with a home of their own,
/// as Nix builds have, need not run it again.
pub(crate) fn pmu_selftest() -> Result<ExitCode> {
    let vendor = rewind_core::pmu::Vendor::detect()?;
    let needs = vendor.needs_workaround();
    let known = needs && rewind_core::pmu::workaround_known();
    if needs && !known {
        // Runs use exit time without a self-test here.
        println!("{vendor}: the workaround is not set; no self-test");
        return Ok(ExitCode::SUCCESS);
    }
    let t = rewind_core::pmu::selftest(&Guest::from_env()?)?;
    if !t.covers_every_kind() {
        println!("self-test: did not run on every kind of core; not kept");
        return Ok(ExitCode::SUCCESS);
    }
    rewind_core::pmu::remember_for_host(known, t.exact)?;
    let verdict = if t.exact { "exact" } else { "NOT exact" };
    println!(
        "self-test: {verdict}; kept in {} until reboot",
        rewind_core::pmu::HOST_SELFTEST
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    // The completions and man pages the packages install.
    use super::*;

    #[test]
    fn completions_and_man_pages_cover_every_command() {
        // The man pages are one for rewind and one for each command it
        // shows; bash's completions name a command.
        let dir = std::env::temp_dir().join(format!("rewind-man-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = write_generated(Generate::Man { dir: dir.clone() }).unwrap();
        for page in ["rewind.1", "rewind-fork.1", "rewind-show.1"] {
            assert!(dir.join(page).exists(), "{page}");
        }
        assert!(!dir.join("rewind-generate.1").exists());
        std::fs::remove_dir_all(&dir).unwrap();

        let mut bash = Vec::new();
        completions(clap_complete::Shell::Bash, &mut bash);
        assert!(String::from_utf8(bash).unwrap().contains("fork"));
    }
}
