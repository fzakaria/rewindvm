//! What the app asks of the engine: forking a run at a step, reading a
//! file at a step, finding the line of the program's own code a thread
//! was on at a step, the threads that held the CPU over a window of steps,
//! trying schedules from a step, exporting a run, and the command lines
//! for a shell and for gdb at a step.
//!
//! The app talks to the engine through the `Engine` trait, and `CliEngine`
//! implements the trait by running the `rewind` command. Every call
//! blocks, and the UI runs them on a background thread. The shell and gdb
//! are terminal programs, so the engine only names their command lines and
//! the terminal pane runs them in a pty. The engine's environment,
//! REWIND_HOME among it, is the app's.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
#[cfg(not(target_family = "wasm"))]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use crate::source::{AfterAccess, Located, Thread};
use crate::viewer::{self, FetchedAll};
use rewind_trace::failure::{ERRORS_ENV, ERRORS_JSON, Failure, Kind};
use rewind_trace::manifest::{MANIFEST, RunId};
use rewind_trace::replaying::{PROGRESS_ENV, PROGRESS_JSON};

/// The engine's command, looked up on PATH.
pub const DEFAULT_PROGRAM: &str = "rewind";

/// An environment variable naming a different engine command, for
/// development builds of the engine.
pub const PROGRAM_ENV: &str = "REWIND_BIN";

/// The engine's home, as it reads it (crates/rewind-core/src/home.rs).
pub const HOME_ENV: &str = "REWIND_HOME";

/// Where runs live inside a Rewind home.
const RUNS_DIR: &str = "runs";

/// Where multi-node clusters live inside a Rewind home.
const CLUSTERS_DIR: &str = "clusters";

/// The home the engine uses when REWIND_HOME is not set, under the XDG
/// data directory.
const DEFAULT_HOME_DIR: &str = "rewind";
const XDG_DATA_ENV: &str = "XDG_DATA_HOME";
const HOME_FALLBACK_DATA: &str = ".local/share";
/// The user's home directory, which the data directory falls back under.
const USER_HOME_ENV: &str = "HOME";

/// Why an engine call did not do what was asked, in words for a notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    /// The engine command is not installed.
    Missing { program: String },
    /// The engine ran and refused, with what it printed.
    Failed { command: String, message: String },
    /// Replaying `run` went another way than its recording at `step`, so
    /// this build of the engine cannot bring the run to a step: a later
    /// request that needs it would only find the same again.
    WentAnotherWay {
        command: String,
        run: RunId,
        step: u64,
        message: String,
    },
    /// The engine made a run the app cannot find on disk.
    Lost { id: String },
    /// The request was cancelled, superseded by a newer one, before the
    /// engine answered.
    Cancelled,
    /// The answers an export carries hold none for the request, in words
    /// that say which they hold (see [`crate::packed`]).
    Unanswered { message: String },
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EngineError::Missing { program } => write!(
                f,
                "The rewind command was not found on PATH as {program}. Install it, or set {PROGRAM_ENV} to its path."
            ),
            EngineError::Failed { command, message }
            | EngineError::WentAnotherWay {
                command, message, ..
            } => write!(f, "{command} failed: {message}"),
            EngineError::Lost { id } => write!(
                f,
                "The rewind command made run {id}, but it is not next to its parent or in the Rewind home."
            ),
            EngineError::Cancelled => write!(f, "The request was cancelled."),
            EngineError::Unanswered { message } => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for EngineError {}

/// A way to stop an engine command from another thread. The UI keeps one
/// beside each lookup it waits on and cancels it when a newer request
/// supersedes the lookup or the window closes, so the engine's VM and gdb
/// stop instead of running on for an answer nobody reads.
#[derive(Clone, Default)]
pub struct Cancel(Arc<Mutex<CancelState>>);

#[derive(Default)]
struct CancelState {
    cancelled: bool,
    /// The process group of the engine command while it runs.
    group: Option<u32>,
}

impl Cancel {
    /// Stops the command, now if it runs, or as soon as it starts.
    pub fn cancel(&self) {
        let mut state = self.0.lock().unwrap();
        state.cancelled = true;
        if let Some(group) = state.group.take() {
            stop_group(group);
        }
    }

    /// Whether the command was stopped, or is to be as it starts.
    pub fn is_cancelled(&self) -> bool {
        self.0.lock().unwrap().cancelled
    }

    /// Records the command's process group, the engine's process id, as
    /// it starts. False, with the group stopped, when the request was
    /// cancelled meanwhile.
    fn started(&self, group: u32) -> bool {
        let mut state = self.0.lock().unwrap();
        if state.cancelled {
            stop_group(group);
            return false;
        }
        state.group = Some(group);
        true
    }

    /// Forgets the group once the command has been waited for, so a later
    /// cancel cannot signal a process group whose id was reused.
    fn finished(&self) {
        self.0.lock().unwrap().group = None;
    }
}

/// Puts an engine command in a process group of its own, so cancelling a
/// lookup stops gdb with it. The browser build starts no processes.
trait OwnGroup {
    fn own_group(&mut self) -> &mut Self;
}

impl OwnGroup for Command {
    #[cfg(not(target_family = "wasm"))]
    fn own_group(&mut self) -> &mut Self {
        self.process_group(0)
    }

    #[cfg(target_family = "wasm")]
    fn own_group(&mut self) -> &mut Self {
        self
    }
}

/// Asks every process in the engine command's group to end: the engine,
/// and gdb when it runs one.
#[cfg(not(target_family = "wasm"))]
fn stop_group(group: u32) {
    let Ok(group) = i32::try_from(group) else {
        return;
    };
    // SAFETY: sends a signal to a process group this app started.
    unsafe { libc::kill(-group, libc::SIGTERM) };
}

/// The browser build starts no processes, so it has none to stop.
#[cfg(target_family = "wasm")]
fn stop_group(_group: u32) {}

/// What the app says of a run this build of rewind replays another way than
/// the build that recorded it, in place of files, source, a shell, gdb or
/// a fork, which all need the run brought to a step.
pub const REPLAYS_ANOTHER_WAY: &str = "This build of rewind replays this run differently from the build that recorded it, so it cannot rebuild the machine at a step. Files, source, shells, gdb and forks are off for this run. Record the run again with this build to look inside it.";

/// Whether the engine refused because replaying the run went another way
/// than its recording, which a later request for the same run would only
/// find again.
pub fn goes_another_way(error: &EngineError) -> bool {
    matches!(error, EngineError::WentAnotherWay { .. })
}

/// The engine's refusal of `command`, from what it printed on standard
/// error: the failure its line of JSON names (see
/// [`rewind_trace::failure`]), or, from an engine too old to print one,
/// its last line, else how it exited.
fn refused(command: String, stderr: &str, status: &std::process::ExitStatus) -> EngineError {
    match Failure::last_in(stderr) {
        Some(Failure {
            kind: Kind::WentAnotherWay { run, step },
            message,
        }) => EngineError::WentAnotherWay {
            command,
            run,
            step,
            message,
        },
        Some(Failure {
            kind: Kind::Other,
            message,
        }) => EngineError::Failed { command, message },
        None => EngineError::Failed {
            command,
            message: last_line(stderr)
                .map(str::to_string)
                .unwrap_or_else(|| status.to_string()),
        },
    }
}

pub type EngineResult<T> = Result<T, EngineError>;

/// A run the engine forked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Forked {
    pub id: String,
    pub dir: PathBuf,
    /// How the fork ended, in words: "exited:2, first differs from its
    /// parent at step 3781".
    pub summary: String,
    /// The first step it differs from its parent at, or none when it ran
    /// the same.
    pub first_difference: Option<u64>,
}

/// What `rewind fork --json` prints on standard output.
#[derive(serde::Deserialize)]
struct ForkJson {
    id: String,
    dir: PathBuf,
    status: Option<i32>,
    first_difference: Option<u64>,
}

impl ForkJson {
    fn summary(&self) -> String {
        let status = match self.status {
            None => rewind_trace::ending::Ending::NoStatus.to_string(),
            Some(s) => rewind_trace::ending::ExitStatus::from_wait(s).to_string(),
        };
        match self.first_difference {
            Some(step) => format!("{status}, first differs from its parent at step {step}"),
            None => format!("{status}, the same as its parent"),
        }
    }
}

/// A run the engine imported from an export, as `rewind import --json`
/// prints it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct Imported {
    pub id: String,
    pub dir: PathBuf,
    /// Whether the run has the keyframes and inputs to be brought back to
    /// a step.
    pub replayable: bool,
}

/// Where gdb starts: a thread of a process, and a frame of its stack by
/// the level `rewind where --json` gives it, or its innermost frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GdbAt {
    pub pid: u32,
    pub tid: u32,
    pub frame: Option<u32>,
}

/// What `rewind remove --json` prints on standard output.
#[derive(serde::Deserialize)]
struct RemoveJson {
    removed: Vec<String>,
}

/// The engine's operations on a recorded run.
pub trait Engine: Send + Sync {
    /// Forks `run` at `step`: the same inputs with the schedule perturbed
    /// by seed `schedule` from that step on. Returns the new run.
    fn fork(&self, run: &Path, step: u64, schedule: u64) -> EngineResult<Forked>;

    /// Writes `run` to `out` as a single .rwd file another machine can
    /// replay: its trace, keyframes, pages, inputs and kernel.
    fn export(&self, run: &Path, out: &Path) -> EngineResult<()>;

    /// Reads the .rwd file `file` into the engine's runs, where it can be
    /// forked, and returns the run.
    fn import(&self, file: &Path) -> EngineResult<Imported>;

    /// Removes the forks under `run` whose trace repeats an older fork's,
    /// and returns the ids of the runs removed.
    fn prune_identical(&self, run: &Path) -> EngineResult<Vec<String>>;

    /// Removes `run` and every fork descended from it, and returns the
    /// ids of the runs removed, `run` first.
    fn remove(&self, run: &Path) -> EngineResult<Vec<String>>;

    /// The engine's version, as `rewind --version` prints it.
    fn version(&self) -> EngineResult<EngineVersion>;

    /// Stops every engine command still running, as quitting does: a
    /// fork, import, export, prune or remove would otherwise run on after
    /// the app is gone. Export and import write beside their target and
    /// rename at the end, so stopping them leaves nothing half written
    /// under the target's name.
    fn stop_all(&self) {}

    /// The command that opens an interactive shell inside a fork of `run`
    /// at `step`, in process `pid`'s root and working directory, or the
    /// job's when no process is given.
    fn shell_command(&self, run: &Path, step: u64, pid: Option<u32>) -> CommandLine;

    /// The command that forks `run` at `step` behind a GDB server and runs
    /// gdb attached to it, in the thread and frame `at` names, or where the
    /// engine picks: the thread `rewind where` would look at.
    fn gdb_command(&self, run: &Path, step: u64, at: Option<GdbAt>) -> CommandLine;

    /// Reads `path` inside the VM as it was at `step` of `run`, as process
    /// `pid` saw it when one is given. The engine brings the run back to
    /// the step to read it, which takes seconds, or minutes far from a
    /// keyframe; `progress` is handed each line the engine says while
    /// it works, how far the replay got among them (see
    /// [`crate::waiting`]), and `cancel` stops it early.
    fn cat(
        &self,
        run: &Path,
        step: u64,
        pid: Option<u32>,
        path: &str,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&str),
    ) -> EngineResult<FileAtStep>;

    /// Lists directory `path` inside the VM as it was at `step` of `run`,
    /// as process `pid` saw it when one is given: every entry under the
    /// directory, however deep. The engine brings the run back to the
    /// step as `cat` does, with the same `progress` and `cancel`. A run
    /// recorded by a guest from before listings fails.
    fn list(
        &self,
        run: &Path,
        step: u64,
        pid: Option<u32>,
        path: &str,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&str),
    ) -> EngineResult<DirAtStep>;

    /// The files the jobs of runs `this` and `other` wrote and left
    /// behind whose bytes differ, as each run had them when its job
    /// exited, and how many are the same. The engine brings each run back
    /// to that step once to read them all, which takes seconds, or minutes
    /// far from a keyframe; `progress` is handed each line the
    /// engine says while it works, and `cancel` stops it early.
    fn differing_outputs(
        &self,
        this: &Path,
        other: &Path,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&str),
    ) -> EngineResult<Outputs>;

    /// Where in the program's own code `thread` was at `step` of `run`,
    /// at its start or just after the access `after` names: the thread's
    /// frames, the innermost of them in the program's own code, and its
    /// source. The engine forks the run at the step and
    /// walks the thread's stack in gdb, which takes seconds, or a minute
    /// the first time gdb downloads a library's debug info; `progress` is
    /// handed each line the engine says while it works, and `cancel` stops
    /// it early.
    fn locate(
        &self,
        run: &Path,
        step: u64,
        thread: Thread,
        after: Option<AfterAccess>,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&str),
    ) -> EngineResult<Located>;

    /// Who wrote `target`, a value in a process's memory, before its step
    /// of `run`: its last writes, or with `Ask::Reads` every access since
    /// the process began, each with its thread and source line, and where
    /// the other threads were at the last write. The engine replays the
    /// run back from the step a keyframe window at a time, which takes
    /// under a second near a keyframe and longer far from one; `progress`
    /// is handed each line it says, how far the search got among them
    /// (see [`crate::blame`]), and `cancel` stops it.
    fn blame(
        &self,
        run: &Path,
        target: &crate::blame::Target,
        ask: crate::blame::Ask,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&str),
    ) -> EngineResult<crate::blame::Blamed>;

    /// Tries `schedules` schedules from `step` of `run`, each a fork of
    /// it, under the run's own seed and `seeds - 1` more that reseed it at
    /// the step, and says how each ended against the run. The forks are
    /// kept as runs. `progress` is handed each line the engine says, one
    /// per run as it ends, and `cancel` stops it early.
    fn check_from(
        &self,
        run: &Path,
        step: u64,
        schedules: u64,
        seeds: u64,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&str),
    ) -> EngineResult<crate::sweep::Checked>;

    /// Renders a single framebuffer frame (`.bmp` bytes) from `node` in
    /// `cluster_dir` at virtual timestamp `at_ms` (via `rewind cluster video`).
    fn cluster_frame(
        &self,
        _cluster_dir: &Path,
        _node: &str,
        _at_ms: u64,
        _show_input: bool,
        _show_timestamp: bool,
        _cancel: &Cancel,
    ) -> EngineResult<Vec<u8>> {
        Err(EngineError::Unanswered {
            message: "Screen frame rendering requires the desktop rewind engine.".into(),
        })
    }

    /// Exports a full screencast (`.mp4`/`.webm`/`.gif`) or single screenshot
    /// (`.png`/`.bmp`) of `node` in `cluster_dir` to `out_path`.
    #[allow(clippy::too_many_arguments)]
    fn cluster_video(
        &self,
        _cluster_dir: &Path,
        _node: &str,
        _out_path: &Path,
        _from_ms: Option<u64>,
        _fps: u32,
        _show_input: bool,
        _show_timestamp: bool,
        _cancel: &Cancel,
    ) -> EngineResult<()> {
        Err(EngineError::Unanswered {
            message: "Video export requires the desktop rewind engine.".into(),
        })
    }

    /// Runs a single linear replay pass (`rewind cluster frames`) to build a
    /// low-res, deduplicated WebP scrub strip under `clusters/<id>/frames/<node>/`.
    fn cluster_frame_strip(
        &self,
        _cluster_dir: &Path,
        _node: &str,
        _fps: u32,
        _max_width: u32,
        _show_input: bool,
        _cancel: &Cancel,
    ) -> EngineResult<()> {
        Err(EngineError::Unanswered {
            message: "Frame strip indexing requires the desktop rewind engine.".into(),
        })
    }
}

/// gdb's setting that lets its output scroll the terminal pane rather than
/// stopping each screenful for a key.
const GDB_NO_PAGER: &str = "set pagination off";

/// A program and its arguments, for the terminal pane to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandLine {
    pub program: OsString,
    pub args: Vec<OsString>,
}

impl CommandLine {
    /// The command as one line, for titles and messages.
    pub fn display(&self) -> String {
        std::iter::once(&self.program)
            .chain(&self.args)
            .map(|part| part.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// A file as it was at a step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileAtStep {
    /// The file existed; `bytes` holds all of it unless `complete` says
    /// the engine's answer was cut at `viewer::MAX_SHOWN` bytes.
    Exists {
        bytes: Vec<u8>,
        complete: FetchedAll,
    },
    /// The file did not exist at the step.
    Missing,
    /// The path named a directory at the step.
    Directory,
}

/// A directory as it was at a step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirAtStep {
    /// The entries under the directory.
    Listed(rewind_trace::Listing),
    /// Nothing had the path at the step.
    Missing,
    /// The path named something other than a directory at the step.
    NotADirectory,
}

/// What a path held at a step, as far as the engine could say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Looked {
    /// A file's bytes, or that nothing had the path.
    File(FileAtStep),
    /// A directory's entries.
    Listed(rewind_trace::Listing),
    /// A directory the engine could not list, and why: a run recorded by
    /// a guest from before listings is one.
    Unlisted(String),
}

/// What a path is expected to name, which decides what a look asks the
/// engine first. Each question forks the run, so a right guess halves
/// the wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expect {
    File,
    Directory,
}

/// A path inside the VM at a step of a run, as a process saw the path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathAt {
    pub run: PathBuf,
    pub step: u64,
    /// The process whose root and working directory the path is resolved
    /// in; the job's when None.
    pub pid: Option<u32>,
    pub path: String,
}

/// Looks at the path `at` names: reads a file, lists a directory, and
/// asks for the other when the path turns out not to name what was
/// expected. `progress` and `cancel` are the ones `Engine::cat` takes.
pub fn look(
    engine: &dyn Engine,
    at: &PathAt,
    expect: Expect,
    cancel: &Cancel,
    progress: &mut dyn FnMut(&str),
) -> EngineResult<Looked> {
    let PathAt {
        run,
        step,
        pid,
        path,
    } = at;
    let (step, pid) = (*step, *pid);
    // A failure that says nothing of the path: the look was stopped, or
    // the run does not replay.
    let ends_the_look =
        |e: &EngineError| matches!(e, EngineError::Cancelled) || goes_another_way(e);

    match expect {
        Expect::File => match engine.cat(run, step, pid, path, cancel, progress)? {
            FileAtStep::Directory => match engine.list(run, step, pid, path, cancel, progress) {
                Ok(DirAtStep::Listed(listing)) => Ok(Looked::Listed(listing)),
                Ok(DirAtStep::Missing | DirAtStep::NotADirectory) => {
                    Ok(Looked::File(FileAtStep::Directory))
                }
                Err(e) if ends_the_look(&e) => Err(e),
                Err(e) => Ok(Looked::Unlisted(reason(&e))),
            },
            file => Ok(Looked::File(file)),
        },
        Expect::Directory => match engine.list(run, step, pid, path, cancel, progress) {
            Ok(DirAtStep::Listed(listing)) => Ok(Looked::Listed(listing)),
            Ok(DirAtStep::Missing) => Ok(Looked::File(FileAtStep::Missing)),
            Ok(DirAtStep::NotADirectory) => engine
                .cat(run, step, pid, path, cancel, progress)
                .map(Looked::File),
            Err(e) if ends_the_look(&e) => Err(e),

            // The listing failed. Whether the path names a directory is
            // still the engine's to say.
            Err(e) => match engine.cat(run, step, pid, path, cancel, progress)? {
                FileAtStep::Directory => Ok(Looked::Unlisted(reason(&e))),
                file => Ok(Looked::File(file)),
            },
        },
    }
}

/// Why the engine failed, without the name the engine starts its
/// messages with.
fn reason(error: &EngineError) -> String {
    match error {
        EngineError::Failed { message, .. } => {
            message.trim_start_matches(ENGINE_PREFIX).to_string()
        }
        _ => error.to_string(),
    }
}

/// How the rewind command starts its messages.
pub const ENGINE_PREFIX: &str = "rewind: ";

/// What `rewind diff --outputs --json` prints: the files two runs' jobs
/// left behind whose bytes differ, and how many are the same.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub struct Outputs {
    pub same: usize,
    pub differ: Vec<DifferingOutput>,
}

/// One file the jobs left behind whose bytes differ: this run's is the
/// left run's, the other's the right run's.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct DifferingOutput {
    pub path: String,
    /// The file's size in each run, or None where it was not there.
    pub left_size: Option<usize>,
    pub right_size: Option<usize>,
    pub differing_bytes: usize,
    pub first_byte: Option<usize>,
}

/// The engine as the `rewind` command line.
pub struct CliEngine {
    program: OsString,
    /// The process groups of the commands run to completion that are
    /// still running, which `stop_all` stops when the app quits.
    running: Mutex<HashSet<u32>>,
}

impl CliEngine {
    /// The `rewind` named by `REWIND_BIN`, or a sibling `rewind` bundled
    /// beside `rewind-app` (e.g. inside `Rewind.app/Contents/MacOS`), else
    /// `rewind` on `PATH`.
    pub fn from_env() -> CliEngine {
        let program = crate::api_daemon::BundleInfo::discover().rewind_bin;
        CliEngine::new(program)
    }

    pub fn new(program: impl Into<OsString>) -> CliEngine {
        CliEngine {
            program: program.into(),
            running: Mutex::new(HashSet::new()),
        }
    }

    /// Runs the engine with `args` to completion, in a process group of
    /// its own that `stop_all` stops while the command runs, and gives
    /// back what the command printed and how it exited. `command` is the
    /// command line in words, for the error when the command did not
    /// start.
    fn run(&self, args: &[OsString], command: &str) -> EngineResult<std::process::Output> {
        // The command starts and its group is noted under one lock, so a
        // `stop_all` that comes once the command runs finds its group.
        let mut running = self.running.lock().unwrap();
        let child = self
            .command()
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .own_group()
            .spawn()
            .map_err(|e| self.spawn_error(e, command))?;
        let group = child.id();
        running.insert(group);
        drop(running);
        let output = child.wait_with_output();
        self.running.lock().unwrap().remove(&group);
        output.map_err(|e| self.spawn_error(e, command))
    }

    /// The error for a command that did not start.
    fn spawn_error(&self, e: std::io::Error, command: &str) -> EngineError {
        match e.kind() {
            std::io::ErrorKind::NotFound => EngineError::Missing {
                program: self.program.to_string_lossy().into_owned(),
            },
            _ => EngineError::Failed {
                command: command.to_string(),
                message: e.to_string(),
            },
        }
    }

    /// The engine command, asked to say why it fails as a line of JSON.
    /// Shells and gdb sessions run in the terminal pane instead, where a
    /// person reads the words.
    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.env(ERRORS_ENV, ERRORS_JSON);
        command
    }

    fn command_line(&self, args: &[OsString]) -> String {
        let mut parts = vec![self.program.to_string_lossy().into_owned()];
        parts.extend(args.iter().map(|a| a.to_string_lossy().into_owned()));
        parts.join(" ")
    }
}

impl Engine for CliEngine {
    fn fork(&self, run: &Path, step: u64, schedule: u64) -> EngineResult<Forked> {
        let args: [OsString; 6] = [
            "fork".into(),
            run.into(),
            step.to_string().into(),
            "--schedule".into(),
            schedule.to_string().into(),
            "--json".into(),
        ];
        let command = self.command_line(&args);
        let output = self.run(&args, &command)?;

        // The fork's exit code is the forked job's, so a fork of a failing
        // build exits nonzero; the JSON on standard output is what says a
        // run was made.
        let stdout = String::from_utf8_lossy(&output.stdout);
        let Some(result) = stdout
            .lines()
            .rev()
            .find_map(|line| serde_json::from_str::<ForkJson>(line).ok())
        else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(refused(command, &stderr, &output.status));
        };
        let summary = result.summary();
        let dir = if result.dir.join(MANIFEST).is_file() {
            result.dir
        } else {
            locate_run(&result.id, run).ok_or(EngineError::Lost {
                id: result.id.clone(),
            })?
        };
        Ok(Forked {
            id: result.id,
            dir,
            summary,
            first_difference: result.first_difference,
        })
    }

    fn import(&self, file: &Path) -> EngineResult<Imported> {
        // rewind import <file> --json
        let args: [OsString; 3] = ["import".into(), file.into(), "--json".into()];
        let command = self.command_line(&args);
        let output = self.run(&args, &command)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let imported = stdout
            .lines()
            .rev()
            .find_map(|line| serde_json::from_str::<Imported>(line).ok());
        match imported {
            Some(imported) if output.status.success() => Ok(imported),
            _ => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                Err(refused(command, &stderr, &output.status))
            }
        }
    }

    fn prune_identical(&self, run: &Path) -> EngineResult<Vec<String>> {
        // rewind prune <run> --identical --json
        let args: [OsString; 4] = [
            "prune".into(),
            run.into(),
            "--identical".into(),
            "--json".into(),
        ];
        let command = self.command_line(&args);
        let output = self.run(&args, &command)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let removed = stdout
            .lines()
            .rev()
            .find_map(|line| serde_json::from_str::<Vec<String>>(line).ok());
        match removed {
            Some(removed) if output.status.success() => Ok(removed),
            _ => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                Err(refused(command, &stderr, &output.status))
            }
        }
    }

    fn remove(&self, run: &Path) -> EngineResult<Vec<String>> {
        // rewind remove <run> --json
        let args: [OsString; 3] = ["remove".into(), run.into(), "--json".into()];
        let command = self.command_line(&args);
        let output = self.run(&args, &command)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let removed = stdout
            .lines()
            .rev()
            .find_map(|line| serde_json::from_str::<RemoveJson>(line).ok());
        match removed {
            Some(removed) if output.status.success() => Ok(removed.removed),
            _ => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                Err(refused(command, &stderr, &output.status))
            }
        }
    }

    fn export(&self, run: &Path, out: &Path) -> EngineResult<()> {
        // rewind export <run> --replayable -o <out>
        let args: [OsString; 5] = [
            "export".into(),
            run.into(),
            "--replayable".into(),
            "-o".into(),
            out.into(),
        ];
        let command = self.command_line(&args);
        let output = self.run(&args, &command)?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(refused(command, &stderr, &output.status))
    }

    fn version(&self) -> EngineResult<EngineVersion> {
        let args: [OsString; 1] = ["--version".into()];
        let command = self.command_line(&args);
        let output = self.run(&args, &command)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        match EngineVersion::parse(&stdout) {
            Some(version) if output.status.success() => Ok(version),
            _ => Err(EngineError::Failed {
                command,
                message: last_line(&stdout)
                    .or_else(|| last_line(&stderr))
                    .map(str::to_string)
                    .unwrap_or_else(|| output.status.to_string()),
            }),
        }
    }

    fn stop_all(&self) {
        let groups: Vec<u32> = self.running.lock().unwrap().drain().collect();
        for group in groups {
            stop_group(group);
        }
    }

    fn shell_command(&self, run: &Path, step: u64, pid: Option<u32>) -> CommandLine {
        // rewind shell <run> <step> [--pid P]
        let mut args: Vec<OsString> = vec!["shell".into(), run.into(), step.to_string().into()];
        if let Some(pid) = pid {
            args.push("--pid".into());
            args.push(pid.to_string().into());
        }
        CommandLine {
            program: self.program.clone(),
            args,
        }
    }

    fn gdb_command(&self, run: &Path, step: u64, at: Option<GdbAt>) -> CommandLine {
        // rewind gdb <run> <step> [--pid P --tid T [--frame N]] -- -iex 'set pagination off'
        let mut args: Vec<OsString> = vec!["gdb".into(), run.into(), step.to_string().into()];
        if let Some(at) = at {
            args.extend([
                "--pid".into(),
                at.pid.to_string().into(),
                "--tid".into(),
                at.tid.to_string().into(),
            ]);
            if let Some(frame) = at.frame {
                args.extend(["--frame".into(), frame.to_string().into()]);
            }
        }

        // The pane is a few rows tall, so gdb would stop at "Type <RET>
        // for more" on the attach alone, and the first command typed
        // would answer the pager rather than gdb. The pane scrolls instead.
        args.extend(["--".into(), "-iex".into(), GDB_NO_PAGER.into()]);
        CommandLine {
            program: self.program.clone(),
            args,
        }
    }

    fn cat(
        &self,
        run: &Path,
        step: u64,
        pid: Option<u32>,
        path: &str,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&str),
    ) -> EngineResult<FileAtStep> {
        // `rewind cat` exits 3 for a file that did not exist at the step,
        // and 4 for a path that named a directory.
        const MISSING_STATUS: i32 = 3;
        const DIRECTORY_STATUS: i32 = 4;

        // rewind cat <run> <step> <path> [--pid P]
        let mut args: Vec<OsString> = vec![
            "cat".into(),
            run.into(),
            step.to_string().into(),
            path.into(),
        ];
        if let Some(pid) = pid {
            args.push("--pid".into());
            args.push(pid.to_string().into());
        }
        let command = self.command_line(&args);
        let failed = |message: String| EngineError::Failed {
            command: command.clone(),
            message,
        };

        // In a process group of its own, which cancelling stops whole.
        if cancel.is_cancelled() {
            return Err(EngineError::Cancelled);
        }
        let mut child = self
            .command()
            .args(&args)
            .env(PROGRESS_ENV, PROGRESS_JSON)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .own_group()
            .spawn()
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => EngineError::Missing {
                    program: self.program.to_string_lossy().into_owned(),
                },
                _ => failed(e.to_string()),
            })?;
        if !cancel.started(child.id()) {
            let _ = child.wait();
            return Err(EngineError::Cancelled);
        }

        // The file, on a thread of its own: no more than the viewer shows,
        // and one byte more to know whether there was more, when the
        // engine is stopped.
        let limit = viewer::MAX_SHOWN as u64 + 1;
        let group = child.id();
        let stdout = child.stdout.take().expect("stdout is piped");
        let answer = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let read = stdout.take(limit).read_to_end(&mut bytes);
            if bytes.len() > viewer::MAX_SHOWN {
                stop_group(group);
            }
            read.map(|_| bytes)
        });

        // The engine's lines, each handed on as it says it.
        let mut stderr = String::new();
        if let Some(pipe) = child.stderr.take() {
            for line in BufReader::new(pipe).lines() {
                let Ok(line) = line else {
                    break;
                };
                progress(&line);
                stderr.push_str(&line);
                stderr.push('\n');
            }
        }
        let status = child.wait().map_err(|e| failed(e.to_string()))?;
        cancel.finished();
        let mut bytes = answer
            .join()
            .unwrap_or_else(|_| Ok(Vec::new()))
            .map_err(|e| failed(e.to_string()))?;
        if cancel.is_cancelled() {
            return Err(EngineError::Cancelled);
        }
        if bytes.len() > viewer::MAX_SHOWN {
            bytes.truncate(viewer::MAX_SHOWN);
            return Ok(FileAtStep::Exists {
                bytes,
                complete: FetchedAll::No,
            });
        }
        match status.code() {
            Some(0) => Ok(FileAtStep::Exists {
                bytes,
                complete: FetchedAll::Yes,
            }),
            Some(MISSING_STATUS) => Ok(FileAtStep::Missing),
            Some(DIRECTORY_STATUS) => Ok(FileAtStep::Directory),
            _ => Err(refused(command, &stderr, &status)),
        }
    }

    fn list(
        &self,
        run: &Path,
        step: u64,
        pid: Option<u32>,
        path: &str,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&str),
    ) -> EngineResult<DirAtStep> {
        // `rewind files` exits 3 for a directory that did not exist at the
        // step, and 4 for a path that named something else.
        const MISSING_STATUS: i32 = 3;
        const NOT_A_DIRECTORY_STATUS: i32 = 4;

        // rewind files <run> <step> <path> --json [--pid P]
        let mut args: Vec<OsString> = vec![
            "files".into(),
            run.into(),
            step.to_string().into(),
            path.into(),
            "--json".into(),
        ];
        if let Some(pid) = pid {
            args.push("--pid".into());
            args.push(pid.to_string().into());
        }
        let out = self.streamed(&args, cancel, progress)?;
        match out.status.code() {
            Some(0) => rewind_trace::Listing::parse(out.stdout.as_bytes())
                .map(DirAtStep::Listed)
                .ok_or_else(|| out.refusal()),
            Some(MISSING_STATUS) => Ok(DirAtStep::Missing),
            Some(NOT_A_DIRECTORY_STATUS) => Ok(DirAtStep::NotADirectory),
            _ => Err(out.refusal()),
        }
    }

    fn differing_outputs(
        &self,
        this: &Path,
        other: &Path,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&str),
    ) -> EngineResult<Outputs> {
        // rewind diff <this> <other> --outputs --json, which exits 1 when
        // some differ: the JSON is what says it read them.
        let args: Vec<OsString> = vec![
            "diff".into(),
            this.into(),
            other.into(),
            "--outputs".into(),
            "--json".into(),
        ];
        let out = self.streamed(&args, cancel, progress)?;
        out.stdout
            .lines()
            .rev()
            .find_map(|line| serde_json::from_str(line).ok())
            .ok_or_else(|| out.refusal())
    }

    fn locate(
        &self,
        run: &Path,
        step: u64,
        thread: Thread,
        after: Option<AfterAccess>,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&str),
    ) -> EngineResult<Located> {
        self.where_json(run, step, (thread, after), cancel, progress)
    }

    fn blame(
        &self,
        run: &Path,
        target: &crate::blame::Target,
        ask: crate::blame::Ask,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&str),
    ) -> EngineResult<crate::blame::Blamed> {
        // rewind blame <run> --at S --address A --size N --class C --pid P
        // --tid T [--writes N | --reads] --json
        let class = serde_json::to_value(target.class)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "bytes".to_string());
        let mut args: Vec<OsString> = vec![
            "blame".into(),
            run.into(),
            "--at".into(),
            target.step.to_string().into(),
            "--address".into(),
            format!("{:#x}", target.address).into(),
            "--size".into(),
            target.size.to_string().into(),
            "--class".into(),
            class.into(),
            "--pid".into(),
            target.pid.to_string().into(),
            "--tid".into(),
            target.tid.to_string().into(),
        ];
        match ask {
            crate::blame::Ask::Writes(n) => {
                args.extend(["--writes".into(), n.to_string().into()]);
            }
            crate::blame::Ask::Reads => args.push("--reads".into()),
        }
        args.push("--json".into());
        let out = self.streamed(&args, cancel, progress)?;
        let blamed = out
            .stdout
            .lines()
            .rev()
            .find_map(|line| serde_json::from_str::<crate::blame::Blamed>(line).ok());
        match blamed {
            Some(blamed) if out.status.success() => Ok(blamed),
            _ => Err(out.refusal()),
        }
    }

    fn check_from(
        &self,
        run: &Path,
        step: u64,
        schedules: u64,
        seeds: u64,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&str),
    ) -> EngineResult<crate::sweep::Checked> {
        // rewind check --run <run> --schedule-from S --schedules N --seeds
        // K --all --no-narrow --json, which exits 1 when a run ended
        // differently: the JSON is what says the check finished.
        let args: Vec<OsString> = vec![
            "check".into(),
            "--run".into(),
            run.into(),
            "--schedule-from".into(),
            step.to_string().into(),
            "--schedules".into(),
            schedules.to_string().into(),
            "--seeds".into(),
            seeds.to_string().into(),
            "--all".into(),
            "--no-narrow".into(),
            "--json".into(),
        ];
        let out = self.streamed(&args, cancel, progress)?;
        out.stdout
            .lines()
            .rev()
            .find_map(|line| serde_json::from_str(line).ok())
            .ok_or_else(|| out.refusal())
    }

    fn cluster_frame(
        &self,
        cluster_dir: &Path,
        node: &str,
        at_ms: u64,
        show_input: bool,
        show_timestamp: bool,
        cancel: &Cancel,
    ) -> EngineResult<Vec<u8>> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = cluster_dir
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| EngineError::Failed {
                command: "rewind cluster video".into(),
                message: format!("invalid cluster path {}", cluster_dir.display()),
            })?;
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir().join(format!(
            "rewind-app-frame-{}-{seq}-{at_ms}.bmp",
            std::process::id()
        ));
        let mut args: Vec<OsString> = vec![
            "cluster".into(),
            "video".into(),
            id.into(),
            "--node".into(),
            node.into(),
            "--from-ms".into(),
            at_ms.to_string().into(),
            "--output".into(),
            tmp.clone().into(),
        ];
        if show_input {
            args.push("--show-input".into());
        }
        if show_timestamp {
            args.push("--timestamp".into());
        }
        let mut noop = |_: &str| {};
        let res = self.streamed(&args, cancel, &mut noop);
        let out = match res {
            Ok(o) => o,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        };
        if !out.status.success() {
            let _ = std::fs::remove_file(&tmp);
            return Err(out.refusal());
        }
        let bytes = std::fs::read(&tmp).map_err(|e| EngineError::Failed {
            command: self.command_line(&args),
            message: format!("reading rendered frame {}: {e}", tmp.display()),
        });
        let _ = std::fs::remove_file(&tmp);
        bytes
    }

    fn cluster_video(
        &self,
        cluster_dir: &Path,
        node: &str,
        out_path: &Path,
        from_ms: Option<u64>,
        fps: u32,
        show_input: bool,
        show_timestamp: bool,
        cancel: &Cancel,
    ) -> EngineResult<()> {
        let id = cluster_dir
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| EngineError::Failed {
                command: "rewind cluster video".into(),
                message: format!("invalid cluster path {}", cluster_dir.display()),
            })?;
        let mut args: Vec<OsString> = vec![
            "cluster".into(),
            "video".into(),
            id.into(),
            "--node".into(),
            node.into(),
            "--fps".into(),
            fps.to_string().into(),
            "--output".into(),
            out_path.into(),
        ];
        if let Some(ms) = from_ms {
            args.push("--from-ms".into());
            args.push(ms.to_string().into());
        }
        if show_input {
            args.push("--show-input".into());
        }
        if show_timestamp {
            args.push("--timestamp".into());
        }
        let mut noop = |_: &str| {};
        let out = self.streamed(&args, cancel, &mut noop)?;
        if out.status.success() {
            Ok(())
        } else {
            Err(out.refusal())
        }
    }

    fn cluster_frame_strip(
        &self,
        cluster_dir: &Path,
        node: &str,
        fps: u32,
        max_width: u32,
        show_input: bool,
        cancel: &Cancel,
    ) -> EngineResult<()> {
        let id = cluster_dir
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| EngineError::Failed {
                command: "rewind cluster frames".into(),
                message: format!("invalid cluster path {}", cluster_dir.display()),
            })?;
        let mut args: Vec<OsString> = vec![
            "cluster".into(),
            "frames".into(),
            id.into(),
            "--node".into(),
            node.into(),
            "--fps".into(),
            fps.to_string().into(),
            "--max-width".into(),
            max_width.to_string().into(),
        ];
        if !show_input {
            args.push("--no-input".into());
        }
        let mut noop = |_: &str| {};
        let out = self.streamed(&args, cancel, &mut noop)?;
        if out.status.success() {
            Ok(())
        } else {
            Err(out.refusal())
        }
    }
}

/// What an engine command printed, and how it exited.
struct Streamed {
    command: String,
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

impl Streamed {
    /// The engine's refusal, as [`refused`] reads it.
    fn refusal(&self) -> EngineError {
        refused(self.command.clone(), &self.stderr, &self.status)
    }
}

impl CliEngine {
    /// `rewind where`, as Engine::locate describes it.
    fn where_json(
        &self,
        run: &Path,
        step: u64,
        (thread, after): (Thread, Option<AfterAccess>),
        cancel: &Cancel,
        progress: &mut dyn FnMut(&str),
    ) -> EngineResult<Located> {
        // rewind where <run> <step> [--pid P --tid T] [--after-write A
        // --size N --hit K] --json; with no thread named, the engine takes
        // the one on the CPU.
        let mut args: Vec<OsString> = vec!["where".into(), run.into(), step.to_string().into()];
        if let Thread::Of { pid, tid } = thread {
            args.extend([
                "--pid".into(),
                pid.to_string().into(),
                "--tid".into(),
                tid.to_string().into(),
            ]);
        }
        if let Some(after) = after {
            let flag = match after.kind {
                crate::blame::AccessKind::Write => "--after-write",
                crate::blame::AccessKind::Read => "--after-access",
            };
            args.extend([
                flag.into(),
                format!("{:#x}", after.address).into(),
                "--size".into(),
                after.size.to_string().into(),
                "--hit".into(),
                after.hit.to_string().into(),
            ]);
        }
        args.push("--json".into());
        let out = self.streamed(&args, cancel, progress)?;
        let located = out
            .stdout
            .lines()
            .rev()
            .find_map(|line| serde_json::from_str::<rewind_trace::located::Located>(line).ok())
            .map(Located::from);
        match located {
            Some(located) if out.status.success() => Ok(located),
            _ => Err(out.refusal()),
        }
    }

    /// Runs the engine with `args` in a process group of its own, with
    /// any gdb it starts, which cancelling stops whole, asked to say how
    /// far its replays get as JSON (see [`crate::waiting`]). Each line it says
    /// on standard error is handed to `progress` as it comes; standard
    /// output is read beside them, so a full pipe cannot stop the engine.
    fn streamed(
        &self,
        args: &[OsString],
        cancel: &Cancel,
        progress: &mut dyn FnMut(&str),
    ) -> EngineResult<Streamed> {
        let command = self.command_line(args);
        if cancel.is_cancelled() {
            return Err(EngineError::Cancelled);
        }
        let mut child = self
            .command()
            .args(args)
            .env(PROGRESS_ENV, PROGRESS_JSON)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .own_group()
            .spawn()
            .map_err(|e| self.spawn_error(e, &command))?;
        if !cancel.started(child.id()) {
            let _ = child.wait();
            return Err(EngineError::Cancelled);
        }

        // The answer, on a thread of its own.
        let mut stdout_pipe = child.stdout.take().expect("stdout is piped");
        let answer = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stdout_pipe.read_to_end(&mut bytes);
            bytes
        });

        // The engine's lines, each handed on as it says it.
        let mut stderr = String::new();
        if let Some(pipe) = child.stderr.take() {
            for line in BufReader::new(pipe).lines() {
                let Ok(line) = line else {
                    break;
                };
                progress(&line);
                stderr.push_str(&line);
                stderr.push('\n');
            }
        }
        let status = child.wait().map_err(|e| self.spawn_error(e, &command))?;
        cancel.finished();
        let stdout = answer.join().unwrap_or_default();
        if cancel.is_cancelled() {
            return Err(EngineError::Cancelled);
        }
        Ok(Streamed {
            command,
            status,
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr,
        })
    }
}

/// Where the run with `id` is: next to its parent, else in the Rewind home
/// REWIND_HOME names, else in the default home.
fn locate_run(id: &str, parent: &Path) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(runs) = parent.parent() {
        candidates.push(runs.join(id));
    }
    let set = |name: &str| set_var(|n| std::env::var_os(n), name);
    if let Some(home) = set(HOME_ENV) {
        candidates.push(PathBuf::from(home).join(RUNS_DIR).join(id));
    }
    if let Some(data) = default_home_from(|n| std::env::var_os(n)) {
        candidates.push(data.join(RUNS_DIR).join(id));
    }
    candidates
        .into_iter()
        .find(|dir| dir.join(MANIFEST).is_file())
}

/// The directory the engine keeps its runs in: under REWIND_HOME when it
/// is set, else under the default home.
pub fn runs_dir() -> Option<PathBuf> {
    Some(home_from(|n| std::env::var_os(n))?.join(RUNS_DIR))
}

/// The directory the engine keeps its multi-node clusters in: under
/// REWIND_HOME when it is set, else under the default home.
pub fn clusters_dir() -> Option<PathBuf> {
    Some(home_from(|n| std::env::var_os(n))?.join(CLUSTERS_DIR))
}

/// The engine's home directory (`REWIND_HOME`, or `$XDG_DATA_HOME/rewind`).
pub fn home_dir() -> Option<PathBuf> {
    home_from(|n| std::env::var_os(n))
}

/// The variable `name` through `var`, when it names something: one set to
/// nothing counts as unset, as the engine and the XDG spec read it, since
/// an empty path would name the working directory.
fn set_var(var: impl Fn(&str) -> Option<OsString>, name: &str) -> Option<OsString> {
    var(name).filter(|value| !value.is_empty())
}

/// The engine's home, from the variables `var` gives: REWIND_HOME when it
/// is set, else the default home.
fn home_from(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    set_var(&var, HOME_ENV)
        .map(PathBuf::from)
        .or_else(|| default_home_from(&var))
}

/// The engine's home when REWIND_HOME is not set: rewind under the XDG
/// data directory, else under ~/.local/share.
fn default_home_from(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let data = set_var(&var, XDG_DATA_ENV).map(PathBuf::from).or_else(|| {
        set_var(&var, USER_HOME_ENV).map(|h| PathBuf::from(h).join(HOME_FALLBACK_DATA))
    })?;
    Some(data.join(DEFAULT_HOME_DIR))
}

/// The last line of what the engine said, which is its reason for a
/// refusal. Clap's usage and its pointer at --help, which follow its error
/// for a command or option the engine does not have, are skipped.
fn last_line(text: &str) -> Option<&str> {
    const CLAP_TRAILERS: [&str; 2] = ["For more information, try", "Usage:"];
    text.lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty() && !CLAP_TRAILERS.iter().any(|t| l.starts_with(t)))
}

/// The engine's version, as `rewind --version` prints it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineVersion {
    pub version: String,
    /// The commit the engine was built from, when its build knew it.
    pub commit: Option<String>,
}

impl EngineVersion {
    /// Reads `rewind <version>`, or `rewind <version> (<commit>)`.
    pub fn parse(output: &str) -> Option<EngineVersion> {
        const PREFIX: &str = "rewind ";
        let rest = output.trim().strip_prefix(PREFIX)?;
        let (version, commit) = match rest.split_once(' ') {
            Some((version, commit)) => (version, Some(commit)),
            None => (rest, None),
        };
        if !version.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        let commit = match commit {
            Some(c) => Some(c.strip_prefix('(')?.strip_suffix(')')?.to_string()),
            None => None,
        };
        Some(EngineVersion {
            version: version.to_string(),
            commit,
        })
    }

    /// What to tell the user when this engine is not of `app_version`.
    pub fn mismatch(&self, app_version: &str) -> Option<String> {
        if self.version == app_version {
            return None;
        }
        let commit = self
            .commit
            .as_ref()
            .map_or_else(String::new, |c| format!(" ({c})"));
        Some(format!(
            "This app is version {app_version} and the rewind command is version {}{commit}. A command rewind {} does not have, or answers another way, fails or shows the wrong thing; install rewind {app_version}, or set {PROGRAM_ENV} to it.",
            self.version, self.version
        ))
    }
}

#[cfg(test)]
mod tests {
    // The command line engine against stand-in programs: shell scripts
    // written to a temporary directory play `rewind`, and a name that does
    // not exist plays a machine without it.
    use super::*;

    #[test]
    fn an_empty_home_variable_counts_as_unset() {
        // REWIND_HOME and XDG_DATA_HOME set to nothing, through a lookup
        // the test gives: the home is the default under HOME, as the
        // engine finds it, not the working directory.
        let lookup = |name: &str| match name {
            HOME_ENV | XDG_DATA_ENV => Some(std::ffi::OsString::new()),
            USER_HOME_ENV => Some("/h".into()),
            _ => None,
        };
        assert_eq!(
            home_from(lookup),
            Some(PathBuf::from("/h/.local/share/rewind"))
        );
    }

    #[test]
    fn the_engine_s_version_line_is_read_with_or_without_a_commit() {
        // `rewind --version` names the version and, for a build that knew
        // it, the commit, dirty or not; anything else is not a version.
        assert_eq!(
            EngineVersion::parse("rewind 0.4.1 (0bcd0207385d)\n"),
            Some(EngineVersion {
                version: "0.4.1".into(),
                commit: Some("0bcd0207385d".into()),
            })
        );
        assert_eq!(
            EngineVersion::parse("rewind 0.4.1 (0bcd0207385d-dirty)")
                .unwrap()
                .commit
                .as_deref(),
            Some("0bcd0207385d-dirty")
        );
        assert_eq!(
            EngineVersion::parse("rewind 0.4.1"),
            Some(EngineVersion {
                version: "0.4.1".into(),
                commit: None,
            })
        );
        assert_eq!(EngineVersion::parse("gdb 15.1"), None);
        assert_eq!(EngineVersion::parse(""), None);
    }

    #[test]
    fn an_engine_of_another_version_is_named_in_the_warning() {
        // The same version is fine whatever its commit; another version
        // is named, with its commit, beside the app's.
        let engine = |version: &str| EngineVersion {
            version: version.into(),
            commit: Some("abc123".into()),
        };
        assert_eq!(engine("0.4.1").mismatch("0.4.1"), None);
        let warning = engine("0.4.0").mismatch("0.4.1").unwrap();
        assert!(warning.contains("0.4.0 (abc123)") && warning.contains("0.4.1"));
    }

    #[test]
    fn clap_s_usage_trailer_is_not_the_reason_given() {
        // An engine too old for a command answers with clap's error, then
        // a line pointing at --help; the error is the reason shown.
        let stderr = "error: unrecognized subcommand 'where'\n\nUsage: rewind <COMMAND>\n\nFor more information, try '--help'.\n";
        assert_eq!(
            last_line(stderr),
            Some("error: unrecognized subcommand 'where'")
        );
        assert_eq!(last_line("rewind: no run\n"), Some("rewind: no run"));
    }

    /// How the engine exits when it refuses.
    fn exit_1() -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(1 << 8)
    }

    #[test]
    fn a_replay_that_went_another_way_is_told_apart_by_its_kind() {
        // The engine's line of JSON for a replay that went another way,
        // after its progress, names the run and step; another kind is a
        // plain refusal with its words, and so is any refusal from an
        // engine too old to print the line, whatever its words say.
        let run = RunId::parse("9d540a70aa11bb22").unwrap();
        let stderr = format!(
            "{}\n{}\n",
            r#"{"replaying":{"run":"9d540a70aa11bb22","from":0,"at":10,"to":20,"elapsed_ms":9}}"#,
            Failure {
                kind: Kind::WentAnotherWay {
                    run: run.clone(),
                    step: 506
                },
                message: "replaying run 9d540a70aa11bb22 went another way at step 506".into(),
            }
            .line()
        );
        let refusal = refused("rewind cat".into(), &stderr, &exit_1());
        assert!(goes_another_way(&refusal));
        assert_eq!(
            refusal,
            EngineError::WentAnotherWay {
                command: "rewind cat".into(),
                run,
                step: 506,
                message: "replaying run 9d540a70aa11bb22 went another way at step 506".into(),
            }
        );

        let other = r#"{"error":{"kind":"other","message":"no process 7"}}"#;
        let refusal = refused("rewind cat".into(), other, &exit_1());
        assert!(!goes_another_way(&refusal));
        assert_eq!(
            refusal,
            EngineError::Failed {
                command: "rewind cat".into(),
                message: "no process 7".into(),
            }
        );

        let words = format!(
            "rewind: replaying run 9d540a70 {} 506\n",
            rewind_trace::WENT_ANOTHER_WAY
        );
        assert!(!goes_another_way(&refused(
            "rewind cat".into(),
            &words,
            &exit_1()
        )));
        assert!(!goes_another_way(&EngineError::Missing {
            program: "rewind".into()
        }));
    }
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rewind-app-engine-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Writes `text` to `script`, executable, for a stand-in engine. `cp`
    /// writes the script, and this process never opens it for writing: a
    /// test running in parallel that forks while this process holds a
    /// file open for writing hands its child that file until the child
    /// execs, and an exec of the file fails with ETXTBSY meanwhile.
    fn write_stand_in(script: &Path, text: &str) {
        let draft = script.with_extension("draft");
        std::fs::write(&draft, text).unwrap();
        std::fs::set_permissions(&draft, std::fs::Permissions::from_mode(0o755)).unwrap();
        let copied = std::process::Command::new("cp")
            .arg(&draft)
            .arg(script)
            .status()
            .unwrap();
        assert!(
            copied.success(),
            "cp {} {}",
            draft.display(),
            script.display()
        );
        std::fs::remove_file(&draft).unwrap();
    }

    /// A stand-in engine: a script that writes its arguments to `args`,
    /// how it was asked to say its progress to `progress` and how it was
    /// asked to say its failures to `errors`, prints `stdout` and `stderr`
    /// and exits `code`.
    fn fake_engine(dir: &Path, stdout: &str, stderr: &str, code: i32) -> CliEngine {
        let script = dir.join("rewind");
        write_stand_in(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > \"{dir}/args\"\nprintf '%s' \"${PROGRESS_ENV}\" > \"{dir}/progress\"\nprintf '%s' \"${ERRORS_ENV}\" > \"{dir}/errors\"\nprintf '{stdout}'\nprintf '{stderr}' >&2\nexit {code}\n",
                dir = dir.display()
            ),
        );
        CliEngine::new(script)
    }

    /// The first `Some` that `attempt` gives, trying again a moment later
    /// while it gives None; `what` names the wait when it never ends.
    fn wait_for<T>(what: &str, mut attempt: impl FnMut() -> Option<T>) -> T {
        const TRIES: u32 = 500;
        const PAUSE: std::time::Duration = std::time::Duration::from_millis(10);
        for _ in 0..TRIES {
            if let Some(found) = attempt() {
                return found;
            }
            std::thread::sleep(PAUSE);
        }
        panic!("gave up waiting for {what}");
    }

    /// A stand-in engine that writes its process id to `pid` in `dir` and
    /// then waits half a minute, as a lookup on a long run does.
    fn slow_engine(dir: &Path) -> CliEngine {
        let script = dir.join("rewind");
        write_stand_in(
            &script,
            &format!(
                "#!/bin/sh\necho $$ > \"{}/pid\"\nexec sleep 30\n",
                dir.display()
            ),
        );
        CliEngine::new(script)
    }

    #[test]
    fn a_cancelled_lookup_stops_the_engine() {
        // A `rewind cat` that would take half a minute, cancelled once the
        // engine has started: the call returns as cancelled within a few
        // seconds, and the engine's process is gone.
        const GIVE_UP: std::time::Duration = std::time::Duration::from_secs(5);
        let dir = temp_dir("cancel");
        let engine = slow_engine(&dir);
        let cancel = Cancel::default();
        let call = {
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                engine.cat(
                    Path::new("/run"),
                    5,
                    None,
                    "/etc/hosts",
                    &cancel,
                    &mut |_| {},
                )
            })
        };
        let pid_file = dir.join("pid");
        let pid: i32 = wait_for("the engine to start", || {
            std::fs::read_to_string(&pid_file).ok()?.trim().parse().ok()
        });

        let asked = std::time::Instant::now();
        cancel.cancel();
        let result = call.join().unwrap();
        assert!(asked.elapsed() < GIVE_UP);
        assert!(matches!(result, Err(EngineError::Cancelled)), "{result:?}");
        // SAFETY: signal 0 only asks whether the process exists.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn quitting_stops_the_engine_commands_it_started() {
        // A `rewind fork` that would take half a minute is still running
        // when every command is stopped, as quitting stops them: the call
        // returns within a few seconds and the engine's process is gone.
        const GIVE_UP: std::time::Duration = std::time::Duration::from_secs(5);
        let dir = temp_dir("stop-all");
        let engine = Arc::new(slow_engine(&dir));
        let call = {
            let engine = engine.clone();
            std::thread::spawn(move || engine.fork(Path::new("/run"), 5, 1))
        };
        let pid_file = dir.join("pid");
        let pid: i32 = wait_for("the engine to start", || {
            std::fs::read_to_string(&pid_file).ok()?.trim().parse().ok()
        });

        let asked = std::time::Instant::now();
        engine.stop_all();
        let result = call.join().unwrap();
        assert!(
            asked.elapsed() < GIVE_UP,
            "the fork ran on for {:?}",
            asked.elapsed()
        );
        assert!(result.is_err(), "{result:?}");
        // SAFETY: signal 0 only asks whether the process exists.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_lookup_cancelled_before_it_starts_runs_nothing() {
        // A request superseded before its engine call begins returns as
        // cancelled without starting the engine.
        let dir = temp_dir("cancel-early");
        let engine = slow_engine(&dir);
        let cancel = Cancel::default();
        cancel.cancel();
        let result = engine.cat(
            Path::new("/run"),
            5,
            None,
            "/etc/hosts",
            &cancel,
            &mut |_| {},
        );
        assert!(matches!(result, Err(EngineError::Cancelled)));
        assert!(!dir.join("pid").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_engine_says_so() {
        // A program that does not exist reads as a missing engine.
        let engine = CliEngine::new("rewind-engine-that-does-not-exist");
        let err = engine.fork(Path::new("/run"), 5, 1).unwrap_err();
        assert!(matches!(err, EngineError::Missing { .. }));
        assert!(err.to_string().contains("not found on PATH"));
    }

    #[test]
    fn a_fork_of_a_failing_run_is_found_next_to_its_parent() {
        // The engine exits 2, as the forked build did, and names the new
        // run; the app finds it next to the parent and passes the schedule.
        let dir = temp_dir("fork");
        let runs = dir.join("runs");
        std::fs::create_dir_all(runs.join("parent")).unwrap();
        std::fs::create_dir_all(runs.join("abc123")).unwrap();
        std::fs::write(runs.join("abc123").join(MANIFEST), "{}").unwrap();
        let json = format!(
            r#"{{"id":"abc123","dir":"{}","status":512,"first_difference":3492}}\n"#,
            runs.join("abc123").display()
        );
        let engine = fake_engine(&dir, &json, "", 2);
        let forked = engine.fork(&runs.join("parent"), 3480, 3).unwrap();
        assert_eq!(forked.id, "abc123");
        assert_eq!(forked.dir, runs.join("abc123"));
        assert_eq!(
            forked.summary,
            "exited:2, first differs from its parent at step 3492"
        );
        let args = std::fs::read_to_string(dir.join("args")).unwrap();
        assert!(args.contains("fork") && args.contains("3480 --schedule 3 --json"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_refused_fork_reports_the_engines_last_words() {
        // No finished line: the last thing on standard error is the reason.
        let dir = temp_dir("refused");
        let engine = fake_engine(&dir, "", "rewind: schedule 0 is the unperturbed run\\n", 1);
        let err = engine.fork(&dir, 1, 0).unwrap_err();
        let EngineError::Failed { message, .. } = err else {
            panic!("{err:?}");
        };
        assert_eq!(message, "rewind: schedule 0 is the unperturbed run");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_import_returns_the_run_the_engine_names() {
        // The stand-in prints what `rewind import --json` does; the app
        // takes the run's directory from it.
        let dir = temp_dir("import");
        let file = dir.join("run.rwd");
        let json =
            r#"{"id":"e8e7","dir":"/home/me/.local/share/rewind/runs/e8e7","replayable":true}\n"#;
        let engine = fake_engine(&dir, json, "", 0);
        let imported = engine.import(&file).unwrap();
        assert_eq!(
            imported,
            Imported {
                id: "e8e7".into(),
                dir: PathBuf::from("/home/me/.local/share/rewind/runs/e8e7"),
                replayable: true,
            }
        );
        let args = std::fs::read_to_string(dir.join("args")).unwrap();
        assert_eq!(args.trim(), format!("import {} --json", file.display()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_refused_import_reports_the_engines_last_words() {
        // A failed import prints no run, and its reason on standard error.
        let dir = temp_dir("import-refused");
        let engine = fake_engine(&dir, "", "rewind: run.rwd: not a zstd stream\n", 1);
        let err = engine.import(&dir.join("run.rwd")).unwrap_err();
        let EngineError::Failed { message, .. } = err else {
            panic!("{err:?}");
        };
        assert_eq!(message, "rewind: run.rwd: not a zstd stream");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pruning_returns_the_runs_the_engine_removed() {
        // The stand-in prints the removed ids as `rewind prune --json`
        // does; the arguments name the run and ask for identical forks.
        let dir = temp_dir("prune");
        let run = dir.join("base");
        let engine = fake_engine(&dir, r#"["dup1","dup2"]\n"#, "", 0);
        let removed = engine.prune_identical(&run).unwrap();
        assert_eq!(removed, vec!["dup1".to_string(), "dup2".to_string()]);
        let args = std::fs::read_to_string(dir.join("args")).unwrap();
        assert_eq!(
            args.trim(),
            format!("prune {} --identical --json", run.display())
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn removing_returns_the_run_and_its_forks() {
        // The stand-in prints what `rewind remove --json` does; a refusal
        // reports the engine's reason.
        let dir = temp_dir("remove");
        let run = dir.join("fork");
        let engine = fake_engine(&dir, r#"{"removed":["fork","grandfork"]}\n"#, "", 0);
        let removed = engine.remove(&run).unwrap();
        assert_eq!(removed, vec!["fork".to_string(), "grandfork".to_string()]);
        let args = std::fs::read_to_string(dir.join("args")).unwrap();
        assert_eq!(args.trim(), format!("remove {} --json", run.display()));

        let refusing = fake_engine(&dir, "", "rewind: run y reads its keyframes from fork\n", 1);
        let err = refusing.remove(&run).unwrap_err();
        assert!(err.to_string().contains("reads its keyframes"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn export_asks_for_a_replayable_file_at_the_path() {
        // The stand-in exits 0 for a written export, and 1 with a reason
        // for a refused one; the arguments name the run and the output.
        let dir = temp_dir("export");
        let (run, out) = (dir.join("run"), dir.join("out.rwd"));
        let engine = fake_engine(&dir, "", "rewind: wrote out.rwd (3.1 MB)\\n", 0);
        engine.export(&run, &out).unwrap();
        let args = std::fs::read_to_string(dir.join("args")).unwrap();
        assert_eq!(
            args.trim(),
            format!("export {} --replayable -o {}", run.display(), out.display())
        );

        let engine = fake_engine(&dir, "", "rewind: no keyframes for this run\\n", 1);
        let err = engine.export(&run, &out).unwrap_err();
        let EngineError::Failed { message, .. } = err else {
            panic!("{err:?}");
        };
        assert_eq!(message, "rewind: no keyframes for this run");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn shell_and_gdb_name_the_run_the_step_and_the_process() {
        // The command lines the terminal pane runs, built without running
        // anything.
        let engine = CliEngine::new("rewind");
        let run = Path::new("/runs/abc");
        assert_eq!(
            engine.shell_command(run, 4_392, Some(165)).display(),
            "rewind shell /runs/abc 4392 --pid 165"
        );
        assert_eq!(
            engine.shell_command(run, 10, None).display(),
            "rewind shell /runs/abc 10"
        );
        assert_eq!(
            engine.gdb_command(run, 4_392, None).display(),
            "rewind gdb /runs/abc 4392 -- -iex set pagination off"
        );
        let at = GdbAt {
            pid: 166,
            tid: 174,
            frame: Some(3),
        };
        assert_eq!(
            engine.gdb_command(run, 4_392, Some(at)).display(),
            "rewind gdb /runs/abc 4392 --pid 166 --tid 174 --frame 3 -- -iex set pagination off"
        );
    }

    /// A look just after an access names it to the engine: a write by
    /// --after-write, any other access by --after-access, each with its
    /// size and which of the step's it is.
    #[test]
    fn locate_after_an_access_names_the_access() {
        let dir = temp_dir("where-after");
        let run = dir.join("run");
        let json = r#"{"run":"r","step":4768,"pid":166,"tid":166,"process":"test_pool_shutdown","frames":[],"chosen":null,"files":{}}\n"#;
        let engine = fake_engine(&dir, json, "", 0);
        let thread = Thread::Of { pid: 166, tid: 166 };
        let after = |kind, hit| AfterAccess {
            address: 0x5556f833c068,
            size: 8,
            kind,
            hit,
        };
        for (kind, hit, flag) in [
            (crate::blame::AccessKind::Write, 1, "--after-write"),
            (crate::blame::AccessKind::Read, 3, "--after-access"),
        ] {
            engine
                .locate(
                    &run,
                    4_768,
                    thread,
                    Some(after(kind, hit)),
                    &Cancel::default(),
                    &mut |_| {},
                )
                .unwrap();
            let args = std::fs::read_to_string(dir.join("args")).unwrap();
            assert_eq!(
                args.trim(),
                format!(
                    "where {} 4768 --pid 166 --tid 166 {flag} 0x5556f833c068 --size 8 --hit {hit} \
                     --json",
                    run.display()
                )
            );
        }
    }

    /// The stand-in prints what `rewind where --json` does; the app reads
    /// the chosen frame from it, and the arguments name the step, the
    /// process and the thread. A refusal reports the engine's reason.
    #[test]
    fn locate_returns_the_chosen_frame_or_the_engines_reason() {
        let dir = temp_dir("where");
        let run = dir.join("run");
        let json = r#"{"run":"r","step":5060,"pid":166,"tid":174,"process":"test_pool_shutdown","frames":[{"level":0,"function":"worker","file":"src/pool.c","fullname":null,"line":77,"pc":"0x55bfaf437437","object":"/build/mylib/tests/test_pool_shutdown","arguments":[],"locals":[],"expressions":[],"evaluated":[]}],"chosen":0,"files":{}}\n"#;
        let engine = fake_engine(&dir, json, "rewind: walking the stack in gdb\n", 0);
        let thread = Thread::Of { pid: 166, tid: 174 };
        let located = engine
            .locate(&run, 5_060, thread, None, &Cancel::default(), &mut |_| {})
            .unwrap();
        assert_eq!(
            located.chosen_frame().unwrap().place_label(),
            "src/pool.c:77"
        );
        let args = std::fs::read_to_string(dir.join("args")).unwrap();
        assert_eq!(
            args.trim(),
            format!("where {} 5060 --pid 166 --tid 174 --json", run.display())
        );

        // At a step of the kernel's own, the engine picks the thread on
        // the CPU, so the arguments name none.
        engine
            .locate(
                &run,
                5_061,
                Thread::OnTheCpu,
                None,
                &Cancel::default(),
                &mut |_| {},
            )
            .unwrap();
        let args = std::fs::read_to_string(dir.join("args")).unwrap();
        assert_eq!(args.trim(), format!("where {} 5061 --json", run.display()));

        let refusing = fake_engine(&dir, "", "rewind: no process 166 at this step\n", 1);
        let thread = Thread::Of { pid: 166, tid: 166 };
        let err = refusing
            .locate(&run, 10, thread, None, &Cancel::default(), &mut |_| {})
            .unwrap_err();
        let EngineError::Failed { message, .. } = err else {
            panic!("{err:?}");
        };
        assert_eq!(message, "rewind: no process 166 at this step");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The engine's lines reach the caller while it runs. The stand-in
    /// says a line, then waits up to five seconds for a file the caller
    /// makes when the line reaches it, and answers only once the file is
    /// there; a caller that read the lines after the engine exited gets
    /// no answer.
    #[test]
    fn locate_hands_on_the_engine_s_lines_as_they_come() {
        let dir = temp_dir("where-progress");
        let run = dir.join("run");
        let go = dir.join("go");
        let script = dir.join("rewind");
        write_stand_in(
            &script,
            &format!(
                "#!/bin/sh\nprintf 'rewind: downloading debug info for libc.so.6; first time only\\n' >&2\n\
                 i=0; while [ ! -e '{go}' ] && [ $i -lt 500 ]; do sleep 0.01; i=$((i + 1)); done\n\
                 [ -e '{go}' ] || exit 1\n\
                 printf '%s\\n' '{{\"run\":\"r\",\"step\":1,\"pid\":2,\"tid\":2,\"process\":\"p\",\"frames\":[],\"chosen\":null,\"files\":{{}}}}'\n",
                go = go.display()
            ),
        );
        let engine = CliEngine::new(script);

        let said = std::cell::RefCell::new(Vec::new());
        let located = {
            let thread = Thread::Of { pid: 2, tid: 2 };
            engine.locate(&run, 1, thread, None, &Cancel::default(), &mut |line| {
                said.borrow_mut().push(line.to_string());
                std::fs::write(&go, "").unwrap();
            })
        }
        .unwrap();
        assert_eq!(located.process, "p");
        assert_eq!(
            said.into_inner(),
            vec!["rewind: downloading debug info for libc.so.6; first time only".to_string()]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The stand-in prints what `rewind check --run --json` does, and exits
    /// 1 as check does when a schedule ended differently; the app reads
    /// the schedules all the same, hands on check's lines as progress, and
    /// the arguments name the run, the step and the counts.
    #[test]
    fn check_from_reads_the_schedules_whatever_check_exits() {
        let dir = temp_dir("check-from");
        let run = dir.join("run");
        let json = r#"{"schedules":[{"id":"base","dir":"/runs/base","seed":0,"schedule":0,"ending":"exited:2","differs":false,"violations":[]},{"id":"a","dir":"/runs/a","seed":0,"schedule":1,"ending":"exited:0","differs":true,"violations":[]}],"tried":1,"differing":1,"sometimes_never":[],"schedule_0_failed":true,"narrowed":null}\n"#;
        let engine = fake_engine(&dir, json, "schedule   1: exited:0\n", 1);
        let said = std::cell::RefCell::new(Vec::new());
        let checked = engine
            .check_from(&run, 4_200, 1, 4, &Cancel::default(), &mut |line| {
                said.borrow_mut().push(line.to_string())
            })
            .unwrap();
        assert_eq!(checked.differing, 1);
        assert_eq!(checked.forks()[0].id, "a");
        assert!(said.borrow().iter().any(|l| l == "schedule   1: exited:0"));
        let args = std::fs::read_to_string(dir.join("args")).unwrap();
        assert_eq!(
            args.trim(),
            format!(
                "check --run {} --schedule-from 4200 --schedules 1 --seeds 4 --all --no-narrow --json",
                run.display()
            )
        );

        let refusing = fake_engine(&dir, "", "rewind: run abc has not finished\n", 1);
        let err = refusing
            .check_from(&run, 1, 1, 1, &Cancel::default(), &mut |_| {})
            .unwrap_err();
        let EngineError::Failed { message, .. } = err else {
            panic!("{err:?}");
        };
        assert_eq!(message, "rewind: run abc has not finished");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn differing_outputs_are_read_from_the_engine_s_json() {
        // The stand-in prints what `rewind diff --outputs --json` prints
        // when a file differs, and exits 1 as it does then; the arguments
        // name both runs. Then one that refuses, with its reason.
        let dir = temp_dir("outputs");
        let json = r#"{"differ":[{"differing_bytes":16,"first_byte":216,"left_size":407,"path":"/out/neatvnc.pc","right_size":407}],"left":"a","right":"b","same":4}\n"#;
        let engine = fake_engine(&dir, json, "", 1);
        let (this, other) = (dir.join("a"), dir.join("b"));
        let outputs = engine
            .differing_outputs(&this, &other, &Cancel::default(), &mut |_| {})
            .unwrap();
        assert_eq!(outputs.same, 4);
        assert_eq!(
            outputs.differ,
            vec![DifferingOutput {
                path: "/out/neatvnc.pc".into(),
                left_size: Some(407),
                right_size: Some(407),
                differing_bytes: 16,
                first_byte: Some(216),
            }]
        );
        let args = std::fs::read_to_string(dir.join("args")).unwrap();
        assert!(args.starts_with("diff ") && args.contains("--outputs --json"));
        let asked = std::fs::read_to_string(dir.join("progress")).unwrap();
        assert_eq!(asked, rewind_trace::replaying::PROGRESS_JSON);

        let engine = fake_engine(&dir, "", "rewind: no run a\n", 1);
        let err = engine
            .differing_outputs(&this, &other, &Cancel::default(), &mut |_| {})
            .unwrap_err();
        assert!(matches!(err, EngineError::Failed { .. }), "{err:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A replay's progress reaches the caller while `rewind cat` runs, and
    /// the engine is asked for it as JSON. The stand-in says a progress
    /// line, then waits up to five seconds for a file the caller makes
    /// when the line reaches it, and prints the file only once that file
    /// is there.
    #[test]
    fn cat_hands_on_the_replay_s_progress_as_it_comes() {
        let dir = temp_dir("cat-progress");
        let go = dir.join("go");
        let line = r#"{"replaying":{"run":"r","from":0,"at":10,"to":20,"elapsed_ms":900}}"#;
        let script = dir.join("rewind");
        write_stand_in(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s' \"${PROGRESS_ENV}\" > '{dir}/progress'\n\
                 printf '%s\\n' '{line}' >&2\n\
                 i=0; while [ ! -e '{go}' ] && [ $i -lt 500 ]; do sleep 0.01; i=$((i + 1)); done\n\
                 [ -e '{go}' ] || exit 1\n\
                 printf 'contents'\n",
                dir = dir.display(),
                go = go.display()
            ),
        );
        let engine = CliEngine::new(script);

        let said = std::cell::RefCell::new(Vec::new());
        let read = engine
            .cat(
                &dir.join("run"),
                20,
                None,
                "/x",
                &Cancel::default(),
                &mut |l| {
                    said.borrow_mut().push(l.to_string());
                    std::fs::write(&go, "").unwrap();
                },
            )
            .unwrap();
        assert_eq!(
            read,
            FileAtStep::Exists {
                bytes: b"contents".to_vec(),
                complete: FetchedAll::Yes
            }
        );
        assert_eq!(said.into_inner(), vec![line.to_string()]);
        let asked = std::fs::read_to_string(dir.join("progress")).unwrap();
        assert_eq!(asked, rewind_trace::replaying::PROGRESS_JSON);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A file longer than the viewer shows is cut there, and the engine
    /// stopped: the stand-in prints more than that and then waits half a
    /// minute with its standard error open, and the call returns within a
    /// few seconds with the first MAX_SHOWN bytes.
    #[test]
    fn cat_stops_the_engine_past_what_the_viewer_shows() {
        const GIVE_UP: std::time::Duration = std::time::Duration::from_secs(5);
        let dir = temp_dir("cat-long");
        let script = dir.join("rewind");
        write_stand_in(
            &script,
            &format!(
                "#!/bin/sh\nhead -c {} /dev/zero\nexec sleep 30\n",
                viewer::MAX_SHOWN + 10
            ),
        );
        let engine = CliEngine::new(script);
        let asked = std::time::Instant::now();
        let read = engine
            .cat(
                &dir.join("run"),
                1,
                None,
                "/x",
                &Cancel::default(),
                &mut |_| {},
            )
            .unwrap();
        assert!(asked.elapsed() < GIVE_UP);
        assert_eq!(
            read,
            FileAtStep::Exists {
                bytes: vec![0; viewer::MAX_SHOWN],
                complete: FetchedAll::No
            }
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn list_returns_the_directory_s_entries_or_says_why_not() {
        // The stand-in prints two entries and a cut and exits 0, exits 3
        // for a directory nothing had, exits 4 for a path that named a
        // file, or exits 1 with a reason; the arguments name the step, the
        // process and the path.
        let dir = temp_dir("list");
        let run = dir.join("run");
        let lines = concat!(
            r#"{"path":"bin","kind":"directory","mode":493,"size":0}\n"#,
            r#"{"path":"bin/sh","kind":"symlink","mode":511,"size":0,"target":"shuffle"}\n"#,
            r#"{"cut":true}\n"#
        );
        let engine = fake_engine(&dir, lines, "", 0);
        let list = |engine: &CliEngine, pid| {
            engine.list(&run, 66_651, pid, "/out", &Cancel::default(), &mut |_| {})
        };
        let DirAtStep::Listed(listing) = list(&engine, Some(40)).unwrap() else {
            panic!("no listing");
        };
        assert_eq!(listing.complete, rewind_trace::ListedAll::No);
        let seen: Vec<(&str, Option<&str>)> = listing
            .entries
            .iter()
            .map(|e| (e.path.as_str(), e.target.as_deref()))
            .collect();
        assert_eq!(seen, vec![("bin", None), ("bin/sh", Some("shuffle"))]);
        let args = std::fs::read_to_string(dir.join("args")).unwrap();
        assert!(args.contains("files") && args.contains("66651 /out --json --pid 40"));

        let engine = fake_engine(&dir, "", "rewind: /out: no such directory\\n", 3);
        assert_eq!(list(&engine, None).unwrap(), DirAtStep::Missing);
        let engine = fake_engine(&dir, "", "rewind: /out is not a directory\\n", 4);
        assert_eq!(list(&engine, None).unwrap(), DirAtStep::NotADirectory);

        let engine = fake_engine(&dir, "", "rewind: recorded with a guest from before\\n", 1);
        let EngineError::Failed { message, .. } = list(&engine, None).unwrap_err() else {
            panic!("not a failure");
        };
        assert_eq!(message, "rewind: recorded with a guest from before");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A stand-in engine whose `files` and `cat` each print and exit as
    /// told, and that appends the command asked to `asked` in `dir`.
    fn looking_engine(dir: &Path, files: (&str, i32), cat: (&str, i32)) -> CliEngine {
        let script = dir.join("rewind");
        write_stand_in(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"{dir}/asked\"\n\
                 case \"$1\" in\n\
                 files) printf '{}'; [ {} = 1 ] && echo 'rewind: no listing' >&2; exit {};;\n\
                 cat) printf '{}'; exit {};;\n\
                 esac\n",
                files.0,
                files.1,
                files.1,
                cat.0,
                cat.1,
                dir = dir.display()
            ),
        );
        CliEngine::new(script)
    }

    #[test]
    fn a_look_asks_for_what_the_path_is_expected_to_name() {
        // Stand-ins that answer `files` and `cat` in every way that
        // matters: a look that expects a file reads it and lists only a
        // path that turned out a directory; a look that expects a
        // directory lists it, reads a path that turned out a file, and
        // when the listing fails says the path is a directory it could
        // not list. `asked` holds the commands in the order asked.
        const ENTRY: &str = r#"{"path":"a","kind":"file","mode":420,"size":1}\n"#;
        let dir = temp_dir("look");
        let run = dir.join("run");
        let look_at = |engine: &CliEngine, expect: Expect| {
            let _ = std::fs::remove_file(dir.join("asked"));
            let at = PathAt {
                run: run.clone(),
                step: 5,
                pid: None,
                path: "/out".to_string(),
            };
            let looked = look(engine, &at, expect, &Cancel::default(), &mut |_| {});
            let asked = std::fs::read_to_string(dir.join("asked")).unwrap_or_default();
            (
                looked,
                asked
                    .split_whitespace()
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
            )
        };
        let contents = FileAtStep::Exists {
            bytes: b"hi".to_vec(),
            complete: FetchedAll::Yes,
        };

        // A file where a file was expected: one command.
        let engine = looking_engine(&dir, (ENTRY, 0), ("hi", 0));
        let (looked, asked) = look_at(&engine, Expect::File);
        assert_eq!(looked.unwrap(), Looked::File(contents.clone()));
        assert_eq!(asked, vec!["cat"]);

        // A directory where a directory was expected: one command.
        let (looked, asked) = look_at(&engine, Expect::Directory);
        let Looked::Listed(listing) = looked.unwrap() else {
            panic!("no listing");
        };
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(asked, vec!["files"]);

        // A directory where a file was expected: read, then listed.
        let engine = looking_engine(&dir, (ENTRY, 0), ("", 4));
        let (looked, asked) = look_at(&engine, Expect::File);
        assert!(matches!(looked.unwrap(), Looked::Listed(_)));
        assert_eq!(asked, vec!["cat", "files"]);

        // A file where a directory was expected: listed, then read.
        let engine = looking_engine(&dir, ("", 4), ("hi", 0));
        let (looked, asked) = look_at(&engine, Expect::Directory);
        assert_eq!(looked.unwrap(), Looked::File(contents));
        assert_eq!(asked, vec!["files", "cat"]);

        // Nothing where a directory was expected: missing, one command.
        let engine = looking_engine(&dir, ("", 3), ("", 3));
        let (looked, asked) = look_at(&engine, Expect::Directory);
        assert_eq!(looked.unwrap(), Looked::File(FileAtStep::Missing));
        assert_eq!(asked, vec!["files"]);

        // A directory the engine cannot list, as in a run recorded by a
        // guest from before listings: still known for a directory.
        let engine = looking_engine(&dir, ("", 1), ("", 4));
        let (looked, asked) = look_at(&engine, Expect::Directory);
        assert_eq!(looked.unwrap(), Looked::Unlisted("no listing".to_string()));
        assert_eq!(asked, vec!["files", "cat"]);
        let (looked, asked) = look_at(&engine, Expect::File);
        assert_eq!(looked.unwrap(), Looked::Unlisted("no listing".to_string()));
        assert_eq!(asked, vec!["cat", "files"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cat_returns_the_file_or_says_it_was_missing() {
        // The stand-in prints a file and exits 0, exits 3 for a file that
        // did not exist, exits 4 for a directory, or exits 1 with a reason;
        // the arguments name the step, the process and the path.
        let dir = temp_dir("cat");
        let run = dir.join("run");
        let engine = fake_engine(&dir, "CFLAGS = -O1\\n", "", 0);
        let read = engine
            .cat(
                &run,
                3_795,
                Some(174),
                "/build/Makefile",
                &Cancel::default(),
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(
            read,
            FileAtStep::Exists {
                bytes: b"CFLAGS = -O1\n".to_vec(),
                complete: FetchedAll::Yes
            }
        );
        let args = std::fs::read_to_string(dir.join("args")).unwrap();
        assert!(args.contains("cat") && args.contains("3795 /build/Makefile --pid 174"));

        let engine = fake_engine(&dir, "", "rewind: no such file then\\n", 3);
        let read = engine
            .cat(
                &run,
                10,
                None,
                "/build/core",
                &Cancel::default(),
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(read, FileAtStep::Missing);

        // Exit status 4 is a path that named a directory.
        let engine = fake_engine(&dir, "", "rewind: /out is a directory at step 10\\n", 4);
        let read = engine
            .cat(&run, 10, None, "/out", &Cancel::default(), &mut |_| {})
            .unwrap();
        assert_eq!(read, FileAtStep::Directory);

        let engine = fake_engine(&dir, "", "rewind: no keyframes for this run\\n", 1);
        let err = engine
            .cat(&run, 10, None, "/x", &Cancel::default(), &mut |_| {})
            .unwrap_err();
        let EngineError::Failed { message, .. } = err else {
            panic!("{err:?}");
        };
        assert_eq!(message, "rewind: no keyframes for this run");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cat_asks_for_failures_as_json_and_reads_their_kind() {
        // The engine is asked to say its failures as JSON; the stand-in
        // refuses with the line for a replay that went another way.
        let dir = temp_dir("cat-went-another-way");
        let line = r#"{"error":{"kind":"went_another_way","run":"9d540a70aa11bb22","step":506,"message":"replaying run 9d540a70aa11bb22 went another way at step 506"}}"#;
        let engine = fake_engine(&dir, "", &format!("{line}\\n"), 1);
        let err = engine
            .cat(
                &dir.join("run"),
                900,
                None,
                "/x",
                &Cancel::default(),
                &mut |_| {},
            )
            .unwrap_err();
        assert!(goes_another_way(&err), "{err:?}");
        let EngineError::WentAnotherWay { step, .. } = err else {
            panic!("{err:?}");
        };
        assert_eq!(step, 506);
        let asked = std::fs::read_to_string(dir.join("errors")).unwrap();
        assert_eq!(asked, ERRORS_JSON);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
