//! Looking inside a run at a step.
//!
//! A recording holds what the VM reported, not what it held. To show a
//! file as it was at step N, Rewind forks the run there: it restores the
//! nearest keyframe, runs forward to N, and asks the VM's kernel to start
//! `/init --inspect` with the request. That process reads the file and
//! writes it to the Rewind devices, between two marks, and the fork is then
//! thrown away. The recording itself never changes.
//!
//! A shell is the same, with a person attached: the request starts a shell
//! on a pty inside the VM, what it prints comes back through the console
//! device, and what the person types goes in through it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rewind_init::{CONSOLE_FD, InspectRequest, InspectStatus, Mark, TreeReader, TreeSink};
use rewind_trace::{Event, EventKind};
use rewind_vmm::pv::{CONSOLE_HOLDS, GuestExit};
use rewind_vmm::{Ignore, Input, Machine, Observer, Outcome, Stop};

use crate::home::Home;
use crate::run::{Keep, Run};

/// How far a fork runs between checks on whether the inspection has
/// started, in steps. The answer's end mark stops the fork at its own
/// step, wherever in a chunk that is.
const CHUNK_STEPS: u64 = 20_000;

/// How long a fork may run without the inspection starting, in steps. A
/// kernel that never starts it would otherwise run the fork to the end of
/// the job.
const START_WITHIN_STEPS: u64 = 2_000_000;

/// Standard output and error, as the Rewind devices tag them.
const STDOUT_FD: u32 = 1;
const STDERR_FD: u32 = 2;

/// Where a shell's output goes as it arrives: the person's terminal.
pub type Console = Box<dyn FnMut(&[u8])>;

/// What a shell starts with: the process whose view it takes (the job's
/// when None), its terminal's size as (columns, rows), and any extra
/// packages.
#[derive(Debug)]
pub struct Session {
    pub pid: Option<u32>,
    pub size: (u16, u16),
    pub extras: Option<Extras>,
}

/// More Nix packages for a shell: an image of their closure, mapped into the
/// fork's extras slot, and the bin directories to put first on its PATH.
#[derive(Debug)]
pub struct Extras {
    pub image: std::path::PathBuf,
    pub bins: Vec<String>,
}

impl Extras {
    /// The extras for `installables`: built or substituted, their closure
    /// packed into an erofs image kept in the home, named by the closure
    /// so a second shell with the same packages reuses it.
    pub fn build(home: &Home, installables: &[String]) -> Result<Extras> {
        let (outputs, closure) = crate::nix::packages(installables)?;

        // The bin directories, refused before anything is packed when the
        // shell's request has no room for them all.
        let bins: Vec<String> = outputs
            .iter()
            .map(|o| o.join("bin"))
            .filter(|b| b.is_dir())
            .map(|b| b.display().to_string())
            .collect();
        check_bins(&bins)?;

        let key = blake3::hash(
            closure
                .iter()
                .map(|p| p.to_string_lossy())
                .collect::<Vec<_>>()
                .join("\n")
                .as_bytes(),
        )
        .to_hex();
        let image = home.images().join(format!("extras-{}.erofs", &key[..32]));
        if !image.exists() {
            eprintln!("rewind: packing {} store paths for --with", closure.len());
            let tmp = crate::image::temp_beside(&image);
            let store = std::path::Path::new(crate::nix::STORE);
            crate::image::from_store_paths(store, &closure, &tmp)?;
            crate::image::place(&tmp, &image)?;
        }
        Ok(Extras { image, bins })
    }
}

/// How many bin directories a shell's request has room for: the arguments
/// the guest kernel passes on to init, less the ones a shell's request
/// takes before the directories.
fn shell_bins_max() -> usize {
    let before = InspectRequest::Shell {
        pid: None,
        size: (0, 0),
        with: Some(Vec::new()),
    }
    .args()
    .len();
    rewind_vmm::pv::REQUEST_ARGS_MAX.saturating_sub(before)
}

/// Refuses `bins`, the bin directories of a shell's extra packages, when
/// there are more than the shell's request holds. The guest kernel drops
/// the arguments past the ones it passes on, so the directories past them
/// would be missing from the shell's PATH without a word.
fn check_bins(bins: &[String]) -> Result<()> {
    let max = shell_bins_max();
    if bins.len() > max {
        bail!(
            "the packages given with --with have {} bin directories between them, and a \
             shell's PATH takes {max} of them; give fewer packages, or one that joins them",
            bins.len()
        );
    }
    Ok(())
}

/// What an inspection found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Inspection {
    /// The file's bytes.
    Contents(Vec<u8>),
    /// No such file at that step, with the VM's message.
    NotFound(String),
    /// Anything else that went wrong inside the VM, with its message.
    Failed(String),
}

/// A file's contents at `step`, as process `pid` would have opened it: in
/// its root and working directory, or the job's when `pid` is None or the
/// process is gone by then.
pub fn cat(home: &Home, run: &Run, step: u64, pid: Option<u32>, path: &str) -> Result<Inspection> {
    let (mut machine, step) = fork_at(home, run, step)?;
    cat_on_machine(&mut machine, step, pid, path)
}

/// [`cat`] executed directly on a `machine` already positioned at `step`
/// (used for inspecting a node inside a multi-VM cluster run).
pub fn cat_on_machine(
    machine: &mut Machine,
    step: u64,
    pid: Option<u32>,
    path: &str,
) -> Result<Inspection> {
    let path = path.to_string();
    machine.request_inspection(&InspectRequest::Cat { pid, path }.args())?;

    let mut answer = Answer::default();
    let status = finish(machine, step, &mut answer, "the file could be read")?;
    Ok(answer.into_inspection(status))
}

/// The entries below directory `path` at `step`, as process `pid` would
/// have seen the directory: a listing's lines (see
/// [`rewind_init::Listing`]). Not found when nothing had the path, and
/// failed, with the VM's message, when the path named something other
/// than a directory or the run's guest is from before listings.
pub fn list(home: &Home, run: &Run, step: u64, pid: Option<u32>, path: &str) -> Result<Inspection> {
    let (mut machine, step) = fork_at(home, run, step)?;
    list_on_machine(&mut machine, step, pid, path)
}

/// [`list`] executed directly on a `machine` already positioned at `step`.
pub fn list_on_machine(
    machine: &mut Machine,
    step: u64,
    pid: Option<u32>,
    path: &str,
) -> Result<Inspection> {
    let path = path.to_string();
    machine.request_inspection(&InspectRequest::List { pid, path }.args())?;

    let mut answer = Answer::default();
    let status = finish(
        machine,
        step,
        &mut answer,
        "the directory could be listed",
    )?;
    Ok(answer.into_inspection(status))
}

/// How an inspection that hands its answer on as it arrives ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sent {
    /// All of it was handed on.
    Whole,
    /// Nothing had the path at that step, with the VM's message.
    NotFound(String),
    /// Anything else that went wrong inside the VM, with its message.
    Failed(String),
}

/// The file, link or directory `path` names at `step` and everything
/// below it, as process `pid` would have seen the path, handed to `sink`
/// entry by entry as the VM sends the tree (see
/// [`rewind_init::TreeEntry`]), so a tree larger than memory passes
/// through. Not found when nothing had the path, and failed, with the
/// VM's message, when part of the tree could not be read or the run's
/// guest is from before trees. An error when `sink` refuses part of the
/// tree; the fork stops there.
pub fn tree(
    home: &Home,
    run: &Run,
    step: u64,
    pid: Option<u32>,
    path: &str,
    sink: &mut dyn TreeSink,
) -> Result<Sent> {
    let (mut machine, step) = fork_at(home, run, step)?;
    send_tree(&mut machine, step, pid, path, sink)
}

/// What [`tree`] sends, read on `machine`, already at `step` of a run,
/// instead of on a fork of its own: the machine is kept as it is, the
/// inspection runs on it, and the machine is put back, as for
/// [`running_on`]. A caller can therefore send several trees from one
/// machine, as a build with several outputs does, and go on with the
/// machine after. Pages the machine was restored with come from `home`'s
/// page store.
pub fn tree_on(
    home: &Home,
    machine: &mut Machine,
    step: u64,
    pid: Option<u32>,
    path: &str,
    sink: &mut dyn TreeSink,
) -> Result<Sent> {
    let kept = machine.checkpoint()?;
    let sent = send_tree(machine, step, pid, path, sink);
    let pages = crate::debug::StorePages(rewind_store::Store::open(&home.store())?);
    machine.rewind(kept, &pages)?;
    sent
}

/// Asks `machine`, at `step` of a run, for the tree at `path` and hands
/// the tree to `sink`. The inspection leaves the machine where the
/// inspection ended, with the inspecting process still in the VM, so the
/// machine takes no second inspection until a caller has put it back.
fn send_tree(
    machine: &mut Machine,
    step: u64,
    pid: Option<u32>,
    path: &str,
    sink: &mut dyn TreeSink,
) -> Result<Sent> {
    let path = path.to_string();
    machine.request_inspection(&InspectRequest::Tree { pid, path }.args())?;

    let mut answer = Answer {
        tree: Some(TreeAnswer {
            reader: TreeReader::default(),
            sink,
            refused: None,
        }),
        ..Answer::default()
    };
    let status = finish(machine, step, &mut answer, "the tree could be read")?;
    let message = String::from_utf8_lossy(&answer.stderr).trim().to_string();
    match status {
        InspectStatus::NotFound => return Ok(Sent::NotFound(message)),
        InspectStatus::Failed => return Ok(Sent::Failed(message)),
        InspectStatus::Done => {}
    }

    // The VM says the tree is sent: the reader must have all of it.
    if let Some(tree) = &answer.tree {
        tree.reader
            .finish()
            .context("the VM's answer is not a whole tree")?;
    }
    Ok(Sent::Whole)
}

/// Process `pid` at `step`, or when None the process that was running
/// there, and its memory map: its pid on a line, then its /proc/<pid>/maps
/// as the VM's root sees it (see [`crate::maps`]). Not found when the
/// kernel was running, or when there is no process `pid`.
pub fn running(home: &Home, run: &Run, step: u64, pid: Option<u32>) -> Result<Inspection> {
    let (mut machine, step) = fork_at(home, run, step)?;
    machine.request_inspection(&InspectRequest::Running { pid }.args())?;

    let mut answer = Answer::default();
    let status = finish(
        &mut machine,
        step,
        &mut answer,
        "the memory map could be read",
    )?;
    Ok(answer.into_inspection(status))
}

/// What [`running`] answers, read on `machine`, already at `step` of a
/// run, instead of on a fork of its own: the machine is kept as it is,
/// the inspection runs on it, and the machine is put back, so a caller
/// that has a machine at the step for something else saves bringing a
/// second one there. Pages the machine was restored with come from
/// `home`'s page store.
pub fn running_on(
    home: &Home,
    machine: &mut Machine,
    step: u64,
    pid: Option<u32>,
) -> Result<Inspection> {
    let kept = machine.checkpoint()?;
    let asked = machine.request_inspection(&InspectRequest::Running { pid }.args());
    let mut answer = Answer::default();
    let status =
        asked.and_then(|()| finish(machine, step, &mut answer, "the memory map could be read"));
    let pages = crate::debug::StorePages(rewind_store::Store::open(&home.store())?);
    machine.rewind(kept, &pages)?;
    Ok(answer.into_inspection(status?))
}

/// Several files' contents at `step`, as process `pid` would have opened
/// them, in sections named by their paths (see
/// [`rewind_init::sections`]). Files that are not there are left out.
pub fn files(
    home: &Home,
    run: &Run,
    step: u64,
    pid: Option<u32>,
    paths: &[String],
) -> Result<Inspection> {
    let (mut machine, step) = fork_at(home, run, step)?;
    let pages = crate::debug::StorePages(rewind_store::Store::open(&home.store())?);

    // The list goes in as typing, in parts the VM's console holds whole:
    // typing can arrive before the inspection reads any, and the console
    // drops what does not fit. Each part is an inspection of its own on
    // the fork, put back to the step for the next.
    let parts = list_parts(paths);
    let last = parts.len() - 1;
    let mut contents = Vec::new();
    for (i, part) in parts.into_iter().enumerate() {
        let kept = if i < last {
            Some(machine.checkpoint()?)
        } else {
            None
        };
        machine.request_inspection(&InspectRequest::Files { pid }.args())?;
        machine.set_input(Box::new(Typed(Some(part.into_bytes()))));
        let mut answer = Answer::default();
        let status = finish(&mut machine, step, &mut answer, "the files could be read")?;
        match answer.into_inspection(status) {
            Inspection::Contents(bytes) => contents.extend(bytes),
            other => return Ok(other),
        }
        if let Some(kept) = kept {
            machine.rewind(kept, &pages)?;
        }
    }
    Ok(Inspection::Contents(contents))
}

/// A files inspection's list, `paths` one a line, in parts of at most
/// CONSOLE_HOLDS bytes, each ending with the empty line that ends a list.
/// A path too long for any part is left out, as a file the VM does not
/// have would be.
fn list_parts(paths: &[String]) -> Vec<String> {
    // The empty line that ends each part.
    const END: usize = 1;

    let mut parts = Vec::new();
    let mut part = String::new();
    for path in paths {
        let line = path.len() + 1;
        if line + END > CONSOLE_HOLDS {
            continue;
        }
        if !part.is_empty() && part.len() + line + END > CONSOLE_HOLDS {
            part.push('\n');
            parts.push(std::mem::take(&mut part));
        }
        part.push_str(path);
        part.push('\n');
    }

    // With no paths the part is two newlines, which the inspection reads
    // as the end of an empty list.
    if part.is_empty() {
        part.push('\n');
    }
    part.push('\n');
    parts.push(part);
    parts
}

/// Input typed all at once.
struct Typed(Option<Vec<u8>>);

impl Input for Typed {
    fn wait(&mut self, _timeout: Option<Duration>) -> Vec<u8> {
        self.0.take().unwrap_or_default()
    }
}

/// An interactive shell inside a fork of `run` at `step`, as `session`
/// describes: in a process's root and working directory, with its
/// environment, on a terminal of the session's size, with any extra
/// packages mounted. What the person types comes from `input`, and what
/// the shell prints goes to `console`. The rest of the VM is stopped where
/// it was. Returns when the shell exits.
pub fn shell(
    home: &Home,
    run: &Run,
    step: u64,
    session: Session,
    input: Box<dyn Input>,
    console: Console,
) -> Result<()> {
    let (mut machine, step) = fork_at(home, run, step)?;
    shell_on_machine(&mut machine, step, session, input, console)
}

/// [`shell`] executed directly on a `machine` already positioned at `step`.
pub fn shell_on_machine(
    machine: &mut Machine,
    step: u64,
    session: Session,
    input: Box<dyn Input>,
    console: Console,
) -> Result<()> {
    let Session {
        pid,
        size: (cols, rows),
        extras,
    } = session;
    if let Some(extras) = &extras {
        machine.attach_extras(&extras.image)?;
    }
    let request = InspectRequest::Shell {
        pid,
        size: (cols, rows),
        with: extras.map(|e| e.bins),
    };
    machine.request_inspection(&request.args())?;

    let mut answer = Answer {
        console: Some(console),
        ..Answer::default()
    };
    machine.set_input(Box::new(UntilDone {
        input,
        done: answer.done.clone(),
    }));
    match finish(machine, step, &mut answer, "the shell started")? {
        InspectStatus::Done => Ok(()),
        _ => bail!("{}", String::from_utf8_lossy(&answer.stderr).trim()),
    }
}

/// A machine at `step` of `run`, ready for an inspection. After init
/// reports the job's exit, it only syncs and powers off, so nothing
/// changes, and once power off has begun nothing more can run in the VM:
/// a later step is moved back to that report.
fn fork_at(home: &Home, run: &Run, step: u64) -> Result<(Machine, u64)> {
    let exited_at = run.trace()?.job_exit().map(|exit| exit.step);
    let step = exited_at.map_or(step, |exited| step.min(exited));
    Ok((
        run.machine_at(home, step, Keep::Keyframe, &mut Ignore)?,
        step,
    ))
}

/// Runs the machine in chunks until the inspection's end mark arrives,
/// where `answer` stops the machine. `what` finishes the sentence for
/// when the VM stops first.
fn finish(
    machine: &mut Machine,
    step: u64,
    answer: &mut Answer<'_>,
    what: &str,
) -> Result<InspectStatus> {
    loop {
        let until = machine.step() + CHUNK_STEPS;
        let outcome = machine.run(Some(until), answer)?;
        if let Some(refused) = answer.tree.as_mut().and_then(|tree| tree.refused.take()) {
            return Err(refused).context("writing the tree");
        }
        if let Some(status) = answer.status {
            return Ok(status);
        }
        if let Outcome::Stopped(stop) = outcome {
            bail!("the VM {} before {what}", stopped(stop));
        }
        if let Outcome::Interrupted = outcome {
            bail!("the inspection was interrupted before {what}");
        }
        if answer.pid.is_none() && machine.step() >= step + START_WITHIN_STEPS {
            bail!("the VM did not start the inspection within {START_WITHIN_STEPS} steps");
        }
    }
}

/// A person's input that stops being waited for once the shell has exited,
/// so the machine can stop instead of waiting for keys nobody will press.
struct UntilDone {
    input: Box<dyn Input>,
    done: Arc<AtomicBool>,
}

impl Input for UntilDone {
    fn wait(&mut self, timeout: Option<Duration>) -> Vec<u8> {
        if self.done.load(Ordering::Relaxed) {
            return Vec::new();
        }
        self.input.wait(timeout)
    }
}

/// How a machine stopped, in words.
fn stopped(stop: Stop) -> &'static str {
    match stop {
        Stop::Guest(GuestExit::PowerOff) => "powered off",
        Stop::Guest(GuestExit::Restart) => "restarted",
        Stop::Guest(GuestExit::Halt) => "halted",
        Stop::TripleFault => "crashed",
        Stop::Stalled => "went idle for good",
        Stop::TimedOut(_) => "timed out",
    }
}

/// The inspection's records, picked out of everything else the fork does.
#[derive(Default)]
struct Answer<'a> {
    /// The inspecting process, once its begin mark arrives.
    pid: Option<u32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    status: Option<InspectStatus>,
    /// Where a shell's output goes, as it arrives.
    console: Option<Console>,
    /// Where a tree goes, as it arrives, in place of `stdout`.
    tree: Option<TreeAnswer<'a>>,
    /// Set with the status, for the input to stop waiting.
    done: Arc<AtomicBool>,
}

/// A tree being read out of the inspecting process's output and handed
/// on.
struct TreeAnswer<'a> {
    reader: TreeReader,
    sink: &'a mut dyn TreeSink,
    /// Why the reader or the sink refused part of the tree; nothing more
    /// is handed on after.
    refused: Option<std::io::Error>,
}

impl TreeAnswer<'_> {
    /// Hands on the next part of the tree, unless an earlier part was
    /// refused.
    fn feed(&mut self, bytes: &[u8]) {
        if self.refused.is_some() {
            return;
        }
        self.refused = self.reader.feed(bytes, self.sink).err();
    }
}

impl Answer<'_> {
    fn into_inspection(self, status: InspectStatus) -> Inspection {
        let message = String::from_utf8_lossy(&self.stderr).trim().to_string();
        match status {
            InspectStatus::Done => Inspection::Contents(self.stdout),
            InspectStatus::NotFound => Inspection::NotFound(message),
            InspectStatus::Failed => Inspection::Failed(message),
        }
    }
}

impl Observer for Answer<'_> {
    /// The end mark stops the fork at its step: the inspecting process
    /// writes the mark after the last of its answer, so the steps after
    /// the mark would only run the job on. A tree nothing more can be
    /// handed on of stops the fork too, which would otherwise send the
    /// rest of the tree to nobody.
    fn stop(&self) -> bool {
        let refused = self
            .tree
            .as_ref()
            .is_some_and(|tree| tree.refused.is_some());
        self.status.is_some() || refused
    }

    fn record(&mut self, step: u64, record: &[u8]) {
        let Ok(event) = Event::decode(step, record) else {
            return;
        };

        // The begin mark names the process; nothing before it is ours.
        if let EventKind::Mark { text } = &event.kind {
            match Mark::parse(text) {
                Some(Mark::InspectBegin) => {
                    self.pid = Some(event.pid);
                    return;
                }
                Some(Mark::InspectEnd(status)) => {
                    if self.pid == Some(event.pid) {
                        self.status = Some(status);
                        self.done.store(true, Ordering::Relaxed);
                    }
                    return;
                }
                _ => {}
            }
        }
        // Its output is the answer; its errors explain a failure.
        // Device-emitted `virtio-console` output arrives with `pid == 0` while
        // the inspection is active (`self.pid.is_some()`).
        if let EventKind::Output { fd, bytes } = &event.kind {
            if *fd == CONSOLE_FD
                && self.pid.is_some()
                && (event.pid == 0 || Some(event.pid) == self.pid)
            {
                if let Some(console) = &mut self.console {
                    console(bytes);
                }
                return;
            }
            if self.pid != Some(event.pid) {
                return;
            }
            match (*fd, &mut self.tree) {
                (STDOUT_FD, Some(tree)) => tree.feed(bytes),
                (STDOUT_FD, None) => self.stdout.extend_from_slice(bytes),
                (STDERR_FD, _) => self.stderr.extend_from_slice(bytes),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    // The answer collector on hand-built records: only the inspecting
    // process's output between its marks counts, and the end mark's code
    // decides the result.
    use super::*;

    #[test]
    fn a_shell_takes_as_many_bin_directories_as_its_request_holds() {
        // The guest kernel passes eight request arguments on, and a shell
        // with extras uses five before its bin directories, so three fit.
        // Three are taken; four are refused, with how many a shell takes.
        const ROOM: usize = 3;
        let bins = |n: usize| -> Vec<String> {
            (0..n)
                .map(|i| format!("/nix/store/package-{i}/bin"))
                .collect()
        };
        assert_eq!(shell_bins_max(), ROOM);
        check_bins(&bins(ROOM)).unwrap();
        check_bins(&[]).unwrap();
        let refused = check_bins(&bins(ROOM + 1)).unwrap_err().to_string();
        assert!(refused.contains("have 4 bin directories"), "{refused}");
        assert!(refused.contains("takes 3 of them"), "{refused}");

        // A request with that many directories is one the kernel passes
        // on whole.
        let request = InspectRequest::Shell {
            pid: None,
            size: (80, 24),
            with: Some(bins(ROOM)),
        };
        assert_eq!(request.args().len(), rewind_vmm::pv::REQUEST_ARGS_MAX);
    }

    const HEADER: usize = 20;
    const KIND_OUTPUT: u16 = 2;
    const KIND_MARK: u16 = 10;

    /// The clock the records of these tests are stamped with: no answer
    /// depends on when a record was made.
    const NS: u64 = 0;

    /// A record as a trace holds one: laid out as the guest writes it,
    /// then stamped with the clock.
    fn record(kind: u16, pid: u32, aux: u32, payload: &[u8]) -> Vec<u8> {
        let mut r = Vec::new();
        r.extend_from_slice(&((HEADER + payload.len()) as u32).to_le_bytes());
        r.extend_from_slice(&kind.to_le_bytes());
        r.extend_from_slice(&0u16.to_le_bytes());
        r.extend_from_slice(&pid.to_le_bytes());
        r.extend_from_slice(&pid.to_le_bytes());
        r.extend_from_slice(&aux.to_le_bytes());
        r.extend_from_slice(payload);
        rewind_trace::stamped(&r, NS)
    }

    fn mark(pid: u32, mark: Mark) -> Vec<u8> {
        record(KIND_MARK, pid, 0, mark.to_string().as_bytes())
    }

    #[test]
    fn collects_only_the_inspecting_process() {
        // A job keeps printing while pid 40 answers; the job's bytes stay out.
        let mut a = Answer::default();
        a.record(1, &record(KIND_OUTPUT, 7, 1, b"job before\n"));
        a.record(2, &mark(40, Mark::InspectBegin));
        a.record(3, &record(KIND_OUTPUT, 40, 1, b"hello "));
        a.record(4, &record(KIND_OUTPUT, 7, 1, b"job during\n"));
        a.record(5, &record(KIND_OUTPUT, 40, 1, b"world\n"));
        a.record(6, &mark(40, Mark::InspectEnd(InspectStatus::Done)));
        let status = a.status.unwrap();
        assert_eq!(
            a.into_inspection(status),
            Inspection::Contents(b"hello world\n".to_vec())
        );
    }

    #[test]
    fn collects_device_emitted_virtio_console_output_only_while_inspecting() {
        let received = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = received.clone();
        let mut a = Answer {
            console: Some(Box::new(move |bytes: &[u8]| {
                sink.lock().unwrap().extend_from_slice(bytes);
            })),
            ..Answer::default()
        };
        // Console bytes before InspectBegin are ignored.
        a.record(1, &record(KIND_OUTPUT, 0, CONSOLE_FD, b"before"));
        a.record(2, &mark(40, Mark::InspectBegin));
        // Device-emitted virtio-console bytes (pid 0) and inspecting-process bytes are delivered.
        a.record(3, &record(KIND_OUTPUT, 0, CONSOLE_FD, b"prompt$ "));
        // Another process's non-zero pid is still filtered out.
        a.record(4, &record(KIND_OUTPUT, 7, CONSOLE_FD, b"noise"));
        a.record(5, &record(KIND_OUTPUT, 40, CONSOLE_FD, b"ok\n"));
        a.record(6, &mark(40, Mark::InspectEnd(InspectStatus::Done)));
        drop(a);
        assert_eq!(*received.lock().unwrap(), b"prompt$ ok\n");
    }

    #[test]
    fn a_tree_is_handed_on_as_it_arrives() {
        // The inspecting process writes a tree of one file in two records,
        // the second cut inside the file's contents, while the job prints:
        // the sink gets the file's entry and its bytes, none of the job's,
        // and nothing is kept as the answer's output. A sink that refuses
        // an entry stops the fork and gets nothing more.
        use rewind_init::{ListedKind, TreeEntry};

        /// Keeps a tree's paths and bytes, or refuses every entry.
        #[derive(Default)]
        struct Kept {
            refuses: bool,
            paths: Vec<Vec<u8>>,
            bytes: Vec<u8>,
        }

        impl TreeSink for Kept {
            fn entry(&mut self, entry: &TreeEntry) -> std::io::Result<()> {
                if self.refuses {
                    return Err(std::io::Error::other("the disk is full"));
                }
                self.paths.push(entry.path.clone());
                Ok(())
            }

            fn contents(&mut self, bytes: &[u8]) -> std::io::Result<()> {
                self.bytes.extend_from_slice(bytes);
                Ok(())
            }

            fn end_of_file(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let file = TreeEntry {
            path: b"notes.txt".to_vec(),
            kind: ListedKind::File,
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime: 1,
            size: 11,
            target: Vec::new(),
        };
        let mut sent = file.header();
        sent.extend_from_slice(b"hello ");
        let records = [
            mark(40, Mark::InspectBegin),
            record(KIND_OUTPUT, 40, 1, &sent),
            record(KIND_OUTPUT, 7, 1, b"job during\n"),
            record(KIND_OUTPUT, 40, 1, b"world"),
            mark(40, Mark::InspectEnd(InspectStatus::Done)),
        ];

        for refuses in [false, true] {
            let mut kept = Kept {
                refuses,
                ..Kept::default()
            };
            let mut a = Answer {
                tree: Some(TreeAnswer {
                    reader: TreeReader::default(),
                    sink: &mut kept,
                    refused: None,
                }),
                ..Answer::default()
            };
            let (end_mark, before) = records.split_last().unwrap();
            for (step, record) in before.iter().enumerate() {
                a.record(step as u64, record);
            }
            assert_eq!(a.stop(), refuses);
            a.record(before.len() as u64, end_mark);
            assert!(a.stdout.is_empty());
            let tree = a.tree.take().unwrap();
            assert_eq!(tree.refused.is_some(), refuses);
            if refuses {
                assert!(kept.paths.is_empty() && kept.bytes.is_empty());
                continue;
            }
            tree.reader.finish().unwrap();
            assert_eq!(kept.paths, vec![b"notes.txt".to_vec()]);
            assert_eq!(kept.bytes, b"hello world");
        }
    }

    #[test]
    fn the_end_mark_stops_the_fork() {
        // The inspecting process, pid 40, writes its answer and then its
        // end mark. The fork runs on through the answer and through
        // another process's end mark, and stops at pid 40's: all of the
        // answer is in by then, and steps after it would only run the
        // job on.
        let mut a = Answer::default();
        a.record(1, &mark(40, Mark::InspectBegin));
        a.record(2, &record(KIND_OUTPUT, 40, 1, b"hello\n"));
        assert!(!a.stop());
        a.record(3, &mark(7, Mark::InspectEnd(InspectStatus::Done)));
        assert!(!a.stop());
        a.record(4, &mark(40, Mark::InspectEnd(InspectStatus::Done)));
        assert!(a.stop());
        assert_eq!(a.stdout, b"hello\n");
    }

    #[test]
    fn a_short_list_goes_in_whole() {
        // Two paths are one part, one a line and then the empty line.
        let paths = vec!["/src/a.c".to_string(), "/src/b.c".to_string()];
        assert_eq!(list_parts(&paths), vec!["/src/a.c\n/src/b.c\n\n"]);
    }

    #[test]
    fn an_empty_list_is_the_empty_line() {
        // No paths still ends the list, or the inspection waits for one.
        assert_eq!(list_parts(&[]), vec!["\n\n"]);
    }

    #[test]
    fn a_long_list_goes_in_parts_the_console_holds() {
        // 200 paths of 70 bytes, 14 KiB: every part fits the console and
        // ends the list, and the parts hold every path in order.
        let paths: Vec<String> = (0..200)
            .map(|i| format!("/src/{}{i:03}.c", "x".repeat(58)))
            .collect();
        let parts = list_parts(&paths);
        assert!(parts.len() > 1);
        for part in &parts {
            assert!(
                part.len() <= CONSOLE_HOLDS,
                "a part of {} bytes",
                part.len()
            );
            assert!(part.ends_with("\n\n"));
        }
        let lines: Vec<&str> = parts
            .iter()
            .flat_map(|p| p.lines())
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(lines, paths.iter().map(String::as_str).collect::<Vec<_>>());
    }

    #[test]
    fn a_path_longer_than_the_console_holds_is_left_out() {
        // As a file the VM does not have would be.
        let paths = vec!["/".repeat(CONSOLE_HOLDS), "/src/a.c".to_string()];
        assert_eq!(list_parts(&paths), vec!["/src/a.c\n\n"]);
    }

    #[test]
    fn a_missing_file_reports_the_message() {
        // Code 2 is a missing file, with the VM's message from stderr.
        let mut a = Answer::default();
        a.record(1, &mark(40, Mark::InspectBegin));
        a.record(
            2,
            &record(KIND_OUTPUT, 40, 2, b"/x: no such file at this step\n"),
        );
        a.record(3, &mark(40, Mark::InspectEnd(InspectStatus::NotFound)));
        let status = a.status.unwrap();
        assert_eq!(
            a.into_inspection(status),
            Inspection::NotFound("/x: no such file at this step".into())
        );
    }
}
