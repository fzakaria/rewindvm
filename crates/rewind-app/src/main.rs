//! `rewind-app`: the desktop scrubber.
//!
//!     rewind-app [<run>] [--compare <run>] [--step <n>] [--source]
//!     rewind-app --license <file | ->
//!
//! A run is a run directory, a .rwd export, an http or https URL of one,
//! or a bare trace file. --source opens the source panel at the step.
//! --license registers the app with the license block in a file, or on
//! standard input, and exits without opening a window.
//!
//! Without a run, the window opens on an empty state with buttons to open
//! a file or a copied link, and the runs recorded here most recently.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use rewind_app::api_daemon::{self, ApiDaemon, BundleInfo};
use rewind_app::cli_install;
use rewind_app::engine::CliEngine;
use rewind_app::run::Session;
use rewind_app::ui::{self, Launch, RightColumn};

const USAGE: &str = "usage: rewind-app [<run>] [--compare <run>] [--step <n>] [--source] [--socket <path>] [--no-api]\n       rewind-app --install-cli [<dir>]\n       rewind-app --uninstall-cli [<dir>]\n       rewind-app --license <file | ->\n\na run is a run directory, a .rwd export, an https URL of one, or a bare trace file;\n--source opens the source panel at the step;\n--socket exposes the cluster gRPC API on a specific Unix domain socket;\n--no-api disables the embedded gRPC Unix domain socket server;\n--install-cli symlinks the bundled rewind CLI into <dir> (default /usr/local/bin);\n--uninstall-cli removes the rewind CLI symlink from <dir> (default /usr/local/bin);\n--license registers with the license block in a file, or - for standard input, and exits";

/// The --license value that means standard input.
const STDIN: &str = "-";

/// The command line, parsed.
struct Args {
    run: Option<PathBuf>,
    compare: Option<PathBuf>,
    step: Option<u64>,
    right: RightColumn,
    socket: Option<PathBuf>,
    no_api: bool,
}

/// What the command line asked for.
enum Parsed {
    Run(Args),
    /// Register with the license block in this file, or on standard input.
    License(PathBuf),
    /// Install the bundled `rewind` CLI into a directory and update PATH.
    InstallCli(Option<PathBuf>),
    /// Uninstall the `rewind` CLI symlink from a directory and clean PATH.
    UninstallCli(Option<PathBuf>),
    Help,
    Version,
}

/// Set to a level (error, warn, info, debug, trace) to print what GPUI and
/// the graphics stack log to standard error, for reporting problems.
const LOG_ENV: &str = "REWIND_APP_LOG";

/// Prints log records at or above a level to standard error.
struct StderrLog(log::LevelFilter);

impl log::Log for StderrLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= self.0
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            eprintln!(
                "rewind-app: {} {}: {}",
                record.level(),
                record.target(),
                record.args()
            );
        }
    }

    fn flush(&self) {}
}

/// Turns on logging when REWIND_APP_LOG names a level.
fn init_log() {
    let Some(level) = std::env::var(LOG_ENV)
        .ok()
        .and_then(|v| v.parse::<log::LevelFilter>().ok())
    else {
        return;
    };
    if log::set_boxed_logger(Box::new(StderrLog(level))).is_ok() {
        log::set_max_level(level);
    }
}

fn parse(args: impl Iterator<Item = String>) -> Result<Parsed, String> {
    let mut args = args.peekable();
    let mut parsed = Args {
        run: None,
        compare: None,
        step: None,
        right: RightColumn::AtStep,
        socket: None,
        no_api: false,
    };
    let mut license = None;
    let mut install_cli: Option<Option<PathBuf>> = None;
    let mut uninstall_cli: Option<Option<PathBuf>> = None;
    let mut others = 0;
    while let Some(arg) = args.next() {
        // macOS LaunchServices may pass a `-psn_...` process serial number
        // when opening a `.app` bundle from Finder.
        if arg.starts_with("-psn_") {
            continue;
        }
        if arg == "--license" {
            let value = args
                .next()
                .ok_or("--license needs a file, or - for standard input")?;
            license = Some(PathBuf::from(value));
            continue;
        }
        if arg == "--install-cli" {
            let dir = if args.peek().is_some_and(|next| !next.starts_with('-')) {
                args.next().map(PathBuf::from)
            } else {
                None
            };
            install_cli = Some(dir);
            continue;
        }
        if arg == "--uninstall-cli" {
            let dir = if args.peek().is_some_and(|next| !next.starts_with('-')) {
                args.next().map(PathBuf::from)
            } else {
                None
            };
            uninstall_cli = Some(dir);
            continue;
        }
        others += 1;
        match arg.as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "-V" | "--version" => return Ok(Parsed::Version),
            "--compare" => {
                let value = args.next().ok_or("--compare needs a run")?;
                parsed.compare = Some(PathBuf::from(value));
            }
            "--step" => {
                let value = args.next().ok_or("--step needs a number")?;
                let step = value
                    .replace(',', "")
                    .parse()
                    .map_err(|_| format!("--step: not a step number: {value}"))?;
                parsed.step = Some(step);
            }
            "--source" => parsed.right = RightColumn::Source,
            "--socket" => {
                let value = args.next().ok_or("--socket needs a Unix socket path")?;
                parsed.socket = Some(PathBuf::from(value));
            }
            "--no-api" => parsed.no_api = true,
            flag if flag.starts_with("--") => return Err(format!("unknown option {flag}")),
            path => {
                // The app opens one run; a second is named alongside the
                // first so a stray word, such as a rewind CLI command
                // given to the app, shows up in the error.
                if let Some(first) = &parsed.run {
                    return Err(format!(
                        "two runs given, {} and {path}: give one, and the other with --compare",
                        first.display()
                    ));
                }
                parsed.run = Some(PathBuf::from(path));
            }
        }
    }
    let special_count = usize::from(license.is_some())
        + usize::from(install_cli.is_some())
        + usize::from(uninstall_cli.is_some());
    if special_count > 1 {
        return Err(
            "--license, --install-cli, and --uninstall-cli cannot be combined; give one alone"
                .into(),
        );
    }
    if let Some(file) = license {
        if others > 0 {
            return Err("--license registers and exits; give it alone".into());
        }
        return Ok(Parsed::License(file));
    }
    if let Some(dir) = install_cli {
        if others > 0 {
            return Err("--install-cli takes at most one directory argument".into());
        }
        return Ok(Parsed::InstallCli(dir));
    }
    if let Some(dir) = uninstall_cli {
        if others > 0 {
            return Err("--uninstall-cli takes at most one directory argument".into());
        }
        return Ok(Parsed::UninstallCli(dir));
    }
    if parsed.compare.is_some() && parsed.run.is_none() {
        return Err("--compare needs a run to compare with".into());
    }
    if parsed.right == RightColumn::Source && parsed.run.is_none() {
        return Err("--source needs a run".into());
    }
    Ok(Parsed::Run(parsed))
}

fn main() -> ExitCode {
    init_log();
    let args = match parse(std::env::args().skip(1)) {
        Ok(Parsed::Run(args)) => args,
        Ok(Parsed::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(Parsed::Version) => {
            println!("rewind-app {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(Parsed::InstallCli(dir)) => {
            let bundle = BundleInfo::discover();
            let dest = dir.unwrap_or_else(|| cli_install::InstallPreset::SystemLocal.dir());
            return match cli_install::install_cli(&dest, std::path::Path::new(&bundle.rewind_bin)) {
                Ok(out) => {
                    println!(
                        "rewind-app: installed {} -> {}",
                        out.link_path.display(),
                        out.target.display()
                    );
                    match out.path_status {
                        cli_install::PathStatus::OnPath => {}
                        cli_install::PathStatus::AddSnippet(snippet) => {
                            println!(
                                "rewind-app: {} is not on PATH; add it with:\n  {snippet}",
                                out.dir.display()
                            );
                        }
                        cli_install::PathStatus::Unrepresentable(reason) => {
                            eprintln!("rewind-app: warning: {reason}");
                        }
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("rewind-app: {e}");
                    ExitCode::FAILURE
                }
            };
        }
        Ok(Parsed::UninstallCli(dir)) => {
            let bundle = BundleInfo::discover();
            let bundled_cli = std::path::Path::new(&bundle.rewind_bin);
            let dest = dir.unwrap_or_else(|| cli_install::InstallPreset::SystemLocal.dir());
            return match cli_install::uninstall_cli(&dest, bundled_cli) {
                Ok(out) => {
                    if let Some(link) = out.removed_link {
                        println!("rewind-app: removed {}", link.display());
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("rewind-app: {e}");
                    ExitCode::FAILURE
                }
            };
        }
        Ok(Parsed::License(file)) => {
            return match register(&file) {
                Ok(said) => {
                    println!("{said}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("rewind-app: {e}");
                    ExitCode::FAILURE
                }
            };
        }
        Err(e) => {
            eprintln!("rewind-app: {e}\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };

    // Runs named on the command line are read before the window opens, so
    // a bad path fails here with a message rather than in an empty window.
    for url in [&args.run, &args.compare]
        .into_iter()
        .flatten()
        .filter(|p| rewind_app::archive::is_url(p))
    {
        eprintln!("rewind-app: downloading {}", url.display());
    }
    let session = match &args.run {
        None => None,
        Some(run) => match Session::open(run, args.compare.as_deref()) {
            Ok(session) => Some(session),
            Err(e) => {
                eprintln!("rewind-app: {e:#}");
                return ExitCode::FAILURE;
            }
        },
    };

    let bundle = BundleInfo::discover();
    let api_daemon = if args.no_api || api_daemon::disabled_by_env() {
        ApiDaemon::disabled(bundle.clone(), api_daemon::resolve_socket_path(args.socket))
    } else {
        ApiDaemon::start(bundle.clone(), args.socket)
    };

    ui::run(Launch {
        session,
        step: args.step,
        right: args.right,
        engine: Arc::new(CliEngine::new(bundle.rewind_bin)),
        api_daemon: Some(Arc::clone(&api_daemon)),
    });
    api_daemon.stop();
    ExitCode::SUCCESS
}

/// Checks and stores the license block in `file`, or on standard input,
/// and says what it registered. A license whose updates end before the
/// installed one's is refused, as pasting one into the app is: the
/// installed license stays, and the error says how to replace it anyway.
fn register(file: &std::path::Path) -> Result<String, String> {
    use rewind_app::license::{self, Coverage};

    let text = if file.as_os_str() == STDIN {
        std::io::read_to_string(std::io::stdin()).map_err(|e| format!("standard input: {e}"))?
    } else {
        std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?
    };
    let license = license::verify(&text).map_err(|e| e.to_string())?;
    if let Some(current) = license::load().kept_over(&license) {
        return Err(format!(
            "the license given, for {} with updates until {}, ends its updates before the one installed, for {} with updates until {}; the installed license stays. To register with the given one anyway, delete {} first",
            license.name,
            license.updates_until,
            current.name,
            current.updates_until,
            license::license_path().map_or_else(
                || "the license file".to_string(),
                |p| p.display().to_string()
            )
        ));
    }
    let path = license::save(&text).map_err(|e| e.to_string())?;
    let seats = if license.seats == 1 { "seat" } else { "seats" };
    let mut said = format!(
        "rewind-app: registered to {} ({}, {} {seats}), updates until {}; the license is kept in {}",
        license.name,
        license.edition.as_str(),
        license.seats,
        license.updates_until,
        path.display()
    );
    if let Coverage::EndedBefore(until) = license.coverage() {
        said.push_str(&format!(
            "\nrewind-app: its updates ended {until}, before this version was released {}; this version runs as an evaluation",
            license::RELEASE_DATE
        ));
    }
    Ok(said)
}

#[cfg(test)]
mod tests {
    // Command line parsing: each test hands `parse` an argument list and
    // checks what the app would open, or that the list is refused.
    use super::*;

    fn parse_list(list: &[&str]) -> Result<Parsed, String> {
        parse(list.iter().map(|s| s.to_string()))
    }

    #[test]
    fn a_run_a_comparison_and_a_step() {
        // All three together, the step written with thousands separators.
        let Ok(Parsed::Run(args)) =
            parse_list(&["runs/fail", "--compare", "runs/pass", "--step", "1,204"])
        else {
            panic!("refused");
        };
        assert_eq!(args.run, Some(PathBuf::from("runs/fail")));
        assert_eq!(args.compare, Some(PathBuf::from("runs/pass")));
        assert_eq!(args.step, Some(1_204));
    }

    #[test]
    fn two_runs_point_at_compare() {
        // Two run paths: the error names both and says how to compare.
        let Err(message) = parse_list(&["runs/fail", "runs/pass"]) else {
            panic!("accepted");
        };
        assert!(message.contains("runs/fail"), "{message}");
        assert!(message.contains("runs/pass"), "{message}");
        assert!(message.contains("--compare"), "{message}");
    }

    #[test]
    fn a_license_file_registers_without_a_window() {
        // --license takes a file, or - for standard input, and is the only
        // thing on its command line: it registers and exits.
        let Ok(Parsed::License(file)) = parse_list(&["--license", "license.txt"]) else {
            panic!("refused");
        };
        assert_eq!(file, PathBuf::from("license.txt"));
        assert!(matches!(
            parse_list(&["--license", "-"]),
            Ok(Parsed::License(_))
        ));
        assert!(parse_list(&["--license"]).is_err());
        assert!(parse_list(&["runs/fail", "--license", "license.txt"]).is_err());
        assert!(parse_list(&["--license", "license.txt", "--step", "3"]).is_err());
    }

    /// --source opens the source panel with the run, and is refused
    /// without one.
    #[test]
    fn the_source_panel_opens_with_a_run() {
        let Ok(Parsed::Run(args)) = parse_list(&["runs/fail", "--step", "5060", "--source"]) else {
            panic!("refused");
        };
        assert_eq!(args.right, RightColumn::Source);
        let Ok(Parsed::Run(args)) = parse_list(&["runs/fail"]) else {
            panic!("refused");
        };
        assert_eq!(args.right, RightColumn::AtStep);
        assert!(parse_list(&["--source"]).is_err());
    }

    #[test]
    fn no_arguments_opens_the_empty_state() {
        // Nothing to open, which the window shows as its empty state.
        let Ok(Parsed::Run(args)) = parse_list(&[]) else {
            panic!("refused");
        };
        assert_eq!(args.run, None);
    }

    #[test]
    fn mistakes_are_refused() {
        // A comparison without a run, two runs, a step that is not a
        // number, and an option the app does not have.
        assert!(parse_list(&["--compare", "b"]).is_err());
        assert!(parse_list(&["a", "b"]).is_err());
        assert!(parse_list(&["a", "--step", "soon"]).is_err());
        assert!(parse_list(&["a", "--fast"]).is_err());
        assert!(matches!(parse_list(&["--help"]), Ok(Parsed::Help)));
    }

    #[test]
    fn install_cli_options() {
        assert!(matches!(
            parse_list(&["--install-cli"]),
            Ok(Parsed::InstallCli(None))
        ));
        assert!(matches!(
            parse_list(&["--install-cli", "/tmp/bin"]),
            Ok(Parsed::InstallCli(Some(ref p))) if p == std::path::Path::new("/tmp/bin")
        ));
        assert!(matches!(
            parse_list(&["--uninstall-cli"]),
            Ok(Parsed::UninstallCli(None))
        ));
        assert!(matches!(
            parse_list(&["--uninstall-cli", "/tmp/bin"]),
            Ok(Parsed::UninstallCli(Some(ref p))) if p == std::path::Path::new("/tmp/bin")
        ));
        // --help after --install-cli / --uninstall-cli prints help instead of
        // treating "--help" as a destination directory.
        assert!(matches!(
            parse_list(&["--install-cli", "--help"]),
            Ok(Parsed::Help)
        ));
        assert!(matches!(
            parse_list(&["--uninstall-cli", "--help"]),
            Ok(Parsed::Help)
        ));
        // Combining exclusive commands or passing extra flags/args fails.
        assert!(parse_list(&["--license", "lic.txt", "--install-cli"]).is_err());
        assert!(parse_list(&["--install-cli", "--uninstall-cli"]).is_err());
        assert!(parse_list(&["--install-cli", "/tmp/a", "/tmp/b"]).is_err());
        assert!(parse_list(&["--install-cli", "--no-api"]).is_err());
    }
}
