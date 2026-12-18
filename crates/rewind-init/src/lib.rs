//! What the guest is asked to run.
//!
//! The monitor appends a small cpio archive to the initramfs holding
//! `/rewind/job.json`, and the guest's init reads it back. This crate is
//! both sides of that: the host builds a [`Job`] and serializes it, and the
//! `rewind-init` binary deserializes and runs it.

use serde::{Deserialize, Serialize};

/// Where the job file lands in the guest.
pub const JOB_PATH: &str = "/rewind/job.json";

/// Where a job with a root filesystem has its root, as init sees it: init
/// chroots the job into it, so the paths init reports for the job's files,
/// such as those in its memory map, start with it.
pub const IMAGE_ROOT: &str = "/newroot";

/// Init's process id. Any process can write to /dev/rewind, so only marks
/// from this pid are init's: a job that writes `rewind-exit 0` there
/// reports nothing. When the job boots a system, this pid runs a program
/// that the job selects, so the host accepts init's marks only from the
/// helper after the boot. The builder is then root of the VM, so it can
/// still write marks as the helper, for example with ptrace.
pub const INIT_PID: u32 = 1;

/// A mark init writes to /dev/rewind, one write each: around the job, and
/// around an inspection's answer. The kernel stops every other process
/// while an inspection runs, so the inspection's marks come from the
/// inspecting process alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mark {
    /// Right before the job starts, so everything before is boot and
    /// setup, the same for every job.
    Start,
    /// The job's main process exited, with this wait status.
    Exit { status: i32 },
    /// After a successful job, for each output: its path, and its tree
    /// hash as [`nar_hash`] gives it.
    Output { path: String, hash: String },
    /// The inspecting process is about to answer: everything it writes
    /// until [`Mark::InspectEnd`] is the answer.
    InspectBegin,
    /// The inspection is over, and how it ended.
    InspectEnd(InspectStatus),
    /// Around each run of a counter self-test probe's loop.
    Probe(Probe),
    /// Init boots a system: the process with this pid runs the job and
    /// writes init's marks after this one, because the system takes PID 1.
    /// Only PID 1 can name it, and only once.
    Helper { pid: u32 },
}

/// How each mark starts. A mark with more to say has it after a space.
const START_MARK: &str = "rewind-start";
const EXIT_MARK: &str = "rewind-exit";
const OUTPUT_MARK: &str = "rewind-output";
const INSPECT_BEGIN_MARK: &str = "rewind-inspect-begin";
const INSPECT_END_MARK: &str = "rewind-inspect-end";
const PROBE_MARK: &str = "rewind-probe";
const HELPER_MARK: &str = "rewind-helper";

impl Mark {
    /// The mark a write to /dev/rewind holds, if it is one of these.
    pub fn parse(text: &str) -> Option<Mark> {
        let (word, rest) = match text.split_once(' ') {
            Some((word, rest)) => (word, Some(rest)),
            None => (text, None),
        };
        match (word, rest) {
            (START_MARK, None) => Some(Mark::Start),
            (EXIT_MARK, Some(status)) => Some(Mark::Exit {
                status: status.parse().ok()?,
            }),
            (OUTPUT_MARK, Some(rest)) => {
                let (path, hash) = rest.rsplit_once(' ')?;
                Some(Mark::Output {
                    path: path.to_string(),
                    hash: hash.to_string(),
                })
            }
            (INSPECT_BEGIN_MARK, None) => Some(Mark::InspectBegin),
            (INSPECT_END_MARK, Some(code)) => Some(Mark::InspectEnd(InspectStatus::from_code(
                code.parse().ok()?,
            ))),
            (PROBE_MARK, Some(name)) => Some(Mark::Probe(Probe::from_name(name)?)),
            (HELPER_MARK, Some(pid)) => Some(Mark::Helper {
                pid: pid.parse().ok()?,
            }),
            _ => None,
        }
    }
}

impl std::fmt::Display for Mark {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Mark::Start => write!(f, "{START_MARK}"),
            Mark::Exit { status } => write!(f, "{EXIT_MARK} {status}"),
            Mark::Output { path, hash } => write!(f, "{OUTPUT_MARK} {path} {hash}"),
            Mark::InspectBegin => write!(f, "{INSPECT_BEGIN_MARK}"),
            Mark::InspectEnd(status) => write!(f, "{INSPECT_END_MARK} {}", status.code()),
            Mark::Probe(probe) => write!(f, "{PROBE_MARK} {}", probe.name()),
            Mark::Helper { pid } => write!(f, "{HELPER_MARK} {pid}"),
        }
    }
}

/// The argument that turns this binary into the counter self-test's
/// workload instead of PID 1.
pub const SELFTEST_ARG: &str = "--selftest";

/// A loop in the counter self-test with a known count of conditional
/// branches, each one built around a way counters have miscounted. The
/// self-test runs each for [`Probe::iterations`] and twice that, with a
/// [`Mark::Probe`] before and after each run: the branches around the loop
/// are the same both times, so the difference of the two runs' counts is
/// the loop's alone. The loops themselves are in init's `probe_loop`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    /// Taken and not-taken branches, forward and backward: a counter of
    /// only some kinds of conditional branch reads short.
    Branches,
    /// A branch after a lock-prefixed add. Alone in one thread it counts
    /// exactly on AMD Zen even without rr's workaround; the overcount needs
    /// the threads of the self-test's workload.
    Locked,
    /// Instructions that start with 0x0F, as conditional jumps do, but do
    /// not branch, which Nehalem counted as branches (Weaver et al.,
    /// ISPASS 2013).
    NotBranches,
    /// A branch after a VM exit, a system call and a page fault, which
    /// return to the loop through the kernel.
    Exits,
}

impl Probe {
    pub const ALL: [Probe; 4] = [
        Probe::Branches,
        Probe::Locked,
        Probe::NotBranches,
        Probe::Exits,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Probe::Branches => "branches",
            Probe::Locked => "locked",
            Probe::NotBranches => "not-branches",
            Probe::Exits => "exits",
        }
    }

    pub fn from_name(name: &str) -> Option<Probe> {
        Probe::ALL.into_iter().find(|p| p.name() == name)
    }

    /// The conditional branches one iteration of the loop retires, its
    /// own backward jump included.
    pub fn branches_per_iteration(self) -> u64 {
        match self {
            Probe::Branches => 3,
            Probe::Locked => 2,
            Probe::NotBranches => 1,
            Probe::Exits => 2,
        }
    }

    /// Iterations in the shorter run of the loop. Each iteration of the
    /// exits loop takes an exit and touches a page no iteration touched
    /// before, so it runs fewer.
    pub fn iterations(self) -> u64 {
        match self {
            Probe::Exits => 4_096,
            _ => 1_000_000,
        }
    }
}

/// The argument the kernel starts this binary with when Rewind asks what a
/// forked run looks like inside at some step, followed by the request's
/// [`InspectRequest::args`].
pub const INSPECT_ARG: &str = "--inspect";

/// What Rewind asks a forked run at some step. A `pid` of None means the
/// job's view for every request but `Running`; a process that is gone by
/// the step means the job's view too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InspectRequest {
    /// The file's bytes on standard output, with the path resolved in the
    /// root and working directory of process `pid`.
    Cat { pid: Option<u32>, path: String },
    /// The process that was running at the step, which the kernel names
    /// in [`RUNNING_ENV`], or process `pid` when given. The answer is in
    /// [sections](section_header): the pid as [`SECTION_PID`], its
    /// /proc/<pid>/maps as [`SECTION_MAPS`], and then each ELF file it had
    /// mapped that did not come from the input image's store, named by its
    /// path as init sees it. Those are the files only the VM has, such as a
    /// program the job compiled. Not found when the kernel or the idle task
    /// was running, or when there is no process `pid`.
    Running { pid: Option<u32> },
    /// Files' bytes in sections named by their paths, resolved as process
    /// `pid` sees them. A request has room for few arguments, so the paths
    /// come as input on the console instead, one per line, ending with an
    /// empty line. Files that are missing, are not regular files or are
    /// too large are left out.
    Files { pid: Option<u32> },
    /// The entries below directory `path`, resolved as process `pid` sees
    /// the path, as a [`Listing`]'s lines on standard output: every file,
    /// link and directory under it, however deep, up to [`MAX_LISTED`].
    /// A directory of /proc or /sys under it is listed and not read.
    /// Not found when nothing has the path; failed when it names
    /// something other than a directory.
    List { pid: Option<u32>, path: String },
    /// The file, link or directory `path` names, resolved as process `pid`
    /// sees the path, whole on standard output: a [`TreeEntry`] for the
    /// path itself and for everything below it, however deep, each file's
    /// bytes after the file's entry, in the order [`TreeReader`] reads.
    /// A link is sent, not followed, and a directory of /proc or /sys
    /// below the path is sent without what the kernel makes up in it, as
    /// a listing lists one. Not found when nothing has the path.
    Tree { pid: Option<u32>, path: String },
    /// An interactive shell in the root and working directory of process
    /// `pid`, with the job's environment, on a pty of `size` (columns,
    /// rows). Its terminal is /dev/rewind-console: what the shell prints
    /// arrives as output on [`CONSOLE_FD`], and what Rewind sends is typed
    /// into it. With `with`, the extras slot holds more Nix packages, whose
    /// store paths the shell sees, and those bin directories go first on
    /// its PATH (`rewind shell --with`).
    Shell {
        pid: Option<u32>,
        size: (u16, u16),
        with: Option<Vec<String>>,
    },
}

/// The words a request's arguments start with.
const INSPECT_CAT: &str = "cat";
const INSPECT_RUNNING: &str = "running";
const INSPECT_FILES: &str = "files";
const INSPECT_LIST: &str = "list";
const INSPECT_TREE: &str = "tree";
const INSPECT_SHELL: &str = "shell";

/// After a shell's size: the bin directories of the extras slot follow.
const INSPECT_WITH: &str = "--with";

/// How a request names the job's view in place of a pid.
const JOBS_VIEW: u32 = 0;

impl InspectRequest {
    /// The request as the arguments the kernel passes on to init.
    pub fn args(&self) -> Vec<String> {
        let pid = |pid: &Option<u32>| pid.unwrap_or(JOBS_VIEW).to_string();
        match self {
            InspectRequest::Cat { pid: p, path } => {
                vec![INSPECT_CAT.into(), pid(p), path.clone()]
            }
            InspectRequest::Running { pid: None } => vec![INSPECT_RUNNING.into()],
            InspectRequest::Running { pid: Some(p) } => {
                vec![INSPECT_RUNNING.into(), p.to_string()]
            }
            InspectRequest::Files { pid: p } => vec![INSPECT_FILES.into(), pid(p)],
            InspectRequest::List { pid: p, path } => {
                vec![INSPECT_LIST.into(), pid(p), path.clone()]
            }
            InspectRequest::Tree { pid: p, path } => {
                vec![INSPECT_TREE.into(), pid(p), path.clone()]
            }
            InspectRequest::Shell {
                pid: p,
                size: (cols, rows),
                with,
            } => {
                let mut args = vec![
                    INSPECT_SHELL.into(),
                    pid(p),
                    cols.to_string(),
                    rows.to_string(),
                ];
                if let Some(bins) = with {
                    args.push(INSPECT_WITH.into());
                    args.extend(bins.iter().cloned());
                }
                args
            }
        }
    }

    /// The request `args` make, as init reads them after [`INSPECT_ARG`].
    pub fn parse(args: &[String]) -> Option<InspectRequest> {
        let pid = |arg: &str| -> Option<Option<u32>> {
            let pid: u32 = arg.parse().ok()?;
            Some((pid != JOBS_VIEW).then_some(pid))
        };
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        match args.as_slice() {
            [INSPECT_CAT, p, path] => Some(InspectRequest::Cat {
                pid: pid(p)?,
                path: path.to_string(),
            }),
            [INSPECT_RUNNING] => Some(InspectRequest::Running { pid: None }),
            [INSPECT_RUNNING, p] => Some(InspectRequest::Running {
                pid: Some(p.parse().ok()?),
            }),
            [INSPECT_FILES, p] => Some(InspectRequest::Files { pid: pid(p)? }),
            [INSPECT_LIST, p, path] => Some(InspectRequest::List {
                pid: pid(p)?,
                path: path.to_string(),
            }),
            [INSPECT_TREE, p, path] => Some(InspectRequest::Tree {
                pid: pid(p)?,
                path: path.to_string(),
            }),
            [INSPECT_SHELL, p, cols, rows, extras @ ..] => {
                let with = match extras {
                    [] => None,
                    [INSPECT_WITH, bins @ ..] => Some(bins.iter().map(|b| b.to_string()).collect()),
                    _ => return None,
                };
                Some(InspectRequest::Shell {
                    pid: pid(p)?,
                    size: (cols.parse().ok()?, rows.parse().ok()?),
                    with,
                })
            }
            _ => None,
        }
    }
}

/// The names of a running answer's first two sections.
pub const SECTION_PID: &str = "pid";
pub const SECTION_MAPS: &str = "maps";

/// The variable the kernel starts every inspection with: the thread group
/// id of the process that was running at the step, or 0.
pub const RUNNING_ENV: &str = "REWIND_RUNNING";

/// The output stream /dev/rewind-console's writes are reported on.
pub const CONSOLE_FD: u32 = 3;

/// Console input that resizes the shell's terminal: this byte, which
/// never occurs in UTF-8, then [`RESIZE_TAG`], then the columns and rows
/// as little-endian u16s. Everything else is typed as is.
pub const RESIZE_ESCAPE: u8 = 0xff;
pub const RESIZE_TAG: u8 = b'W';
pub const RESIZE_LEN: usize = 6;

/// The bytes that resize the shell's terminal.
pub fn resize_message(cols: u16, rows: u16) -> [u8; RESIZE_LEN] {
    let [c0, c1] = cols.to_le_bytes();
    let [r0, r1] = rows.to_le_bytes();
    [RESIZE_ESCAPE, RESIZE_TAG, c0, c1, r0, r1]
}

/// How an inspection ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InspectStatus {
    Done,
    Failed,
    NotFound,
}

impl InspectStatus {
    pub fn code(self) -> u32 {
        match self {
            InspectStatus::Done => 0,
            InspectStatus::Failed => 1,
            InspectStatus::NotFound => 2,
        }
    }

    pub fn from_code(code: u32) -> InspectStatus {
        match code {
            0 => InspectStatus::Done,
            2 => InspectStatus::NotFound,
            _ => InspectStatus::Failed,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    /// The program to execute, when it is not `argv[0]`: nix-daemon
    /// executes a builder by its path and passes only its file name as
    /// `argv[0]`.
    pub program: Option<String>,
    /// The program and its arguments, or with `program` set, its name and
    /// its arguments. A program without a slash is looked up on the PATH in
    /// `env`.
    pub argv: Vec<String>,
    /// The environment, in order.
    pub env: Vec<(String, String)>,
    pub cwd: String,
    pub uid: u32,
    pub gid: u32,
    pub hostname: String,
    pub root: Root,
    /// Files init writes before the job starts, owned by the job's user.
    pub files: Vec<JobFile>,
    /// Paths the job produces. After it succeeds, init hashes each with
    /// [`nar_hash`] and reports the hash as a mark, so two runs can be
    /// compared by what they built.
    pub outputs: Vec<String>,
    /// What the job's standard output and error are.
    pub output: Output,
    /// The namespaces the job runs in.
    pub sandbox: Sandbox,
    /// How many store layers the job has: erofs images on the persistent
    /// memory devices after the input image, each one a lower layer of
    /// the overlay under the image.
    pub layers: u32,
    /// A program that init executes as PID 1 next to the job, for example
    /// the `init` of a NixOS system. A helper process runs the job in its
    /// place and powers off the VM when the job stops, so the system runs
    /// for as long as the job does. The job's root must be init's root.
    pub boot: Option<String>,
    /// Optional network interface configuration for multi-node clusters.
    /// Absent on single-node runs so their job files stay unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<NetConfig>,
    /// Optional mount point inside the job's root for the paravirtual
    /// crash-consistent block device (`/dev/rwd0`, formatted as ext4 on first boot).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_mount: Option<String>,
}

/// Network interface and peer hostname configuration for a node in a cluster.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetConfig {
    /// Interface name inside the guest (e.g. `"eth0"`).
    pub interface: String,
    /// IPv4 address (e.g. `"10.0.0.1"`).
    pub ip: String,
    /// IPv4 prefix length (e.g. `24`).
    pub prefix_len: u8,
    /// Optional IPv4 default gateway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<String>,
    /// Peer `(ip, hostname)` entries to install into `/etc/hosts`.
    #[serde(default)]
    pub hosts: Vec<(String, String)>,
}

/// The namespaces a job runs in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sandbox {
    /// init's own namespaces, as the job's `uid` and `gid`.
    #[default]
    Shared,
    /// The sandbox nix-daemon gives a derivation that asks for
    /// `uid-range`: user, mount, network and cgroup namespaces of the
    /// job's own. The user namespace maps [`UID_RANGE_COUNT`] ids, from
    /// [`UID_RANGE_FIRST`] outside, so the job's root is root only over
    /// its own namespaces. The job owns a cgroup, in which it can start
    /// containers.
    UidRange,
}

/// The first id outside a [`Sandbox::UidRange`] job's user namespace that
/// the job's ids map to: nix-daemon's default `start-id` for
/// auto-allocate-uids.
pub const UID_RANGE_FIRST: u32 = 872_415_232;

/// How many ids a [`Sandbox::UidRange`] job's user namespace maps, as many
/// as nix-daemon maps for a derivation that asks for `uid-range`.
pub const UID_RANGE_COUNT: u32 = 65_536;

impl Job {
    /// The job's user and group as init sees them: the job's own ids, or
    /// for a job in a [`Sandbox::UidRange`] namespace, the ids they map to
    /// outside it.
    pub fn host_ids(&self) -> (u32, u32) {
        match self.sandbox {
            Sandbox::Shared => (self.uid, self.gid),
            Sandbox::UidRange => (UID_RANGE_FIRST + self.uid, UID_RANGE_FIRST + self.gid),
        }
    }
}

/// What a job's standard output and error are. Programs ask: one whose
/// output is a terminal writes a line at a time, and colors it; one whose
/// output is not buffers it and writes it in blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Output {
    /// A terminal in raw mode, as nix-daemon gives a builder a
    /// pseudoterminal.
    Terminal,
    /// Devices that are not a terminal, as `docker run` gives a container
    /// without -t.
    Plain,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobFile {
    pub path: String,
    pub contents: String,
}

/// The hash of a file tree serialized as a NAR, `sha256:` and the digest
/// in hex: the hash Nix records as a store path's narHash and binary caches
/// publish as NarHash. It covers names, file contents, the executable bit
/// and symlink targets, and nothing else, so it is equal wherever and
/// whenever the same tree was built.
#[cfg(feature = "nar")]
pub fn nar_hash(path: &std::path::Path) -> std::io::Result<String> {
    let hash = nix_archive::nar::hash_path(path, nix_archive::nar::CaseHack::native())
        .map_err(std::io::Error::other)?;
    let hex: String = hash.sha256.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("{NAR_HASH_PREFIX}{hex}"))
}

/// How [`nar_hash`] names its algorithm, as Nix writes a base-16 hash.
pub const NAR_HASH_PREFIX: &str = "sha256:";

/// The header of one section of an answer that carries several things:
/// the length in decimal, a space and the name, on a line, then that many
/// bytes. The length comes first so a name may hold any character but a
/// newline.
pub fn section_header(name: &str, len: usize) -> String {
    format!("{len} {name}\n")
}

/// The sections of an answer, in order, or None when it is cut short.
pub fn sections(mut answer: &[u8]) -> Option<Vec<(String, &[u8])>> {
    let mut found = Vec::new();
    while !answer.is_empty() {
        let line_end = answer.iter().position(|b| *b == b'\n')?;
        let header = std::str::from_utf8(&answer[..line_end]).ok()?;
        let (len, name) = header.split_once(' ')?;
        let len: usize = len.parse().ok()?;
        let end = (line_end + 1).checked_add(len)?;
        let body = answer.get(line_end + 1..end)?;
        found.push((name.to_string(), body));
        answer = &answer[end..];
    }
    Some(found)
}

/// The most entries a listing holds. A directory with more is cut there,
/// the entries nearest the directory kept.
pub const MAX_LISTED: usize = 10_000;

/// One entry below a listed directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listed {
    /// The entry's path below the listed directory.
    pub path: String,
    pub kind: ListedKind,
    /// The permission bits, as chmod takes them.
    pub mode: u32,
    /// A file's length in bytes; 0 for anything else.
    pub size: u64,
    /// Where a symbolic link points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// What a listed entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListedKind {
    File,
    Directory,
    Symlink,
    /// A device, a socket or a pipe.
    Other,
}

/// Whether a listing has every entry below its directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListedAll {
    Yes,
    /// The directory holds more than [`MAX_LISTED`] entries.
    No,
}

/// The entries below a directory, the answer to
/// [`InspectRequest::List`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listing {
    pub entries: Vec<Listed>,
    pub complete: ListedAll,
}

/// A line of a listing: an entry, or after the last entry of a listing
/// that was cut, the note that says so.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum ListingLine {
    Entry(Listed),
    Cut { cut: bool },
}

impl Listing {
    /// The listing as init writes it: a line of JSON for each entry, and
    /// one more after them when the listing was cut.
    pub fn lines(&self) -> String {
        let cut = match self.complete {
            ListedAll::Yes => None,
            ListedAll::No => Some(ListingLine::Cut { cut: true }),
        };
        let mut lines = String::new();
        let entries = self.entries.iter().cloned().map(ListingLine::Entry);
        for line in entries.chain(cut) {
            // A line of strings and numbers always serializes.
            lines.push_str(&serde_json::to_string(&line).unwrap_or_default());
            lines.push('\n');
        }
        lines
    }

    /// The listing `answer` holds, or None when `answer` is not a whole
    /// listing.
    pub fn parse(answer: &[u8]) -> Option<Listing> {
        let mut listing = Listing {
            entries: Vec::new(),
            complete: ListedAll::Yes,
        };
        let text = std::str::from_utf8(answer).ok()?;
        if !text.is_empty() && !text.ends_with('\n') {
            return None;
        }
        for line in text.lines() {
            match serde_json::from_str(line).ok()? {
                ListingLine::Entry(entry) => listing.entries.push(entry),
                ListingLine::Cut { cut: true } => listing.complete = ListedAll::No,
                ListingLine::Cut { cut: false } => {}
            }
        }
        Some(listing)
    }
}

/// One entry of a tree, the answer to [`InspectRequest::Tree`]: the path
/// asked for, or a file, link or directory below it. Init writes an entry
/// as [`TreeEntry::header`], then a file's bytes, and [`TreeReader`] reads
/// the entries back. The entries of a directory follow the directory's
/// own, by name as bytes compare, and everything below one entry comes
/// before the next name, so the same tree is always the same bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    /// The entry's path below the path asked for, in the bytes the VM's
    /// filesystem holds, which need not be text; empty for the path asked
    /// for.
    pub path: Vec<u8>,
    pub kind: ListedKind,
    /// The permission bits, as chmod takes them.
    pub mode: u32,
    /// The entry's owner and group, as the VM numbers them.
    pub uid: u32,
    pub gid: u32,
    /// When the entry was last modified by the VM's clock, in seconds
    /// since the Unix epoch.
    pub mtime: i64,
    /// A file's length in bytes, which follow the entry; 0 for anything
    /// else.
    pub size: u64,
    /// Where a symbolic link points; empty for anything else.
    pub target: Vec<u8>,
}

/// The longest path below a tree's root, and the longest link target, a
/// tree holds, in bytes: more than any path Linux resolves, so only a
/// corrupt tree names a longer one.
pub const MAX_TREE_NAME: usize = 64 * 1024;

/// The longest line a tree entry's numbers make, in bytes: eight numbers
/// of at most 20 digits and the spaces between them fit with room over.
const MAX_TREE_LINE: usize = 256;

/// The letters that name an entry's kind on the entry's line.
const TREE_FILE: &str = "f";
const TREE_DIRECTORY: &str = "d";
const TREE_SYMLINK: &str = "l";
const TREE_OTHER: &str = "o";

/// The base an entry's permission bits are written in.
const OCTAL: u32 = 8;

impl TreeEntry {
    /// The entry as init writes it, before a file's bytes: a line of the
    /// kind, the permissions in octal, the owner, the group, the time,
    /// the size and the lengths of the path and of the target, then the
    /// path's bytes and the target's. The lengths come first so a path
    /// may hold any byte, a newline included.
    pub fn header(&self) -> Vec<u8> {
        let kind = match self.kind {
            ListedKind::File => TREE_FILE,
            ListedKind::Directory => TREE_DIRECTORY,
            ListedKind::Symlink => TREE_SYMLINK,
            ListedKind::Other => TREE_OTHER,
        };
        let line = format!(
            "{kind} {:o} {} {} {} {} {} {}\n",
            self.mode,
            self.uid,
            self.gid,
            self.mtime,
            self.size,
            self.path.len(),
            self.target.len()
        );
        let mut header = line.into_bytes();
        header.extend_from_slice(&self.path);
        header.extend_from_slice(&self.target);
        header
    }

    /// The entry an entry's line describes, with the path and the target
    /// still to come, and their lengths. None when `line` is no entry's.
    fn parse_line(line: &[u8]) -> Option<(TreeEntry, usize, usize)> {
        let line = std::str::from_utf8(line).ok()?;
        let fields: Vec<&str> = line.split(' ').collect();
        let [kind, mode, uid, gid, mtime, size, path_len, target_len] = fields.as_slice() else {
            return None;
        };
        let kind = match *kind {
            TREE_FILE => ListedKind::File,
            TREE_DIRECTORY => ListedKind::Directory,
            TREE_SYMLINK => ListedKind::Symlink,
            TREE_OTHER => ListedKind::Other,
            _ => return None,
        };
        let entry = TreeEntry {
            path: Vec::new(),
            kind,
            mode: u32::from_str_radix(mode, OCTAL).ok()?,
            uid: uid.parse().ok()?,
            gid: gid.parse().ok()?,
            mtime: mtime.parse().ok()?,
            size: size.parse().ok()?,
            target: Vec::new(),
        };
        let path_len: usize = path_len.parse().ok()?;
        let target_len: usize = target_len.parse().ok()?;
        if path_len > MAX_TREE_NAME || target_len > MAX_TREE_NAME {
            return None;
        }
        Some((entry, path_len, target_len))
    }
}

/// Where a tree's reader hands on what it reads, in the order init wrote
/// the tree.
pub trait TreeSink {
    /// The next entry. A file's bytes follow in [`TreeSink::contents`],
    /// `entry.size` of them in all, and then [`TreeSink::end_of_file`].
    fn entry(&mut self, entry: &TreeEntry) -> std::io::Result<()>;

    /// The next bytes of the last entry's file.
    fn contents(&mut self, bytes: &[u8]) -> std::io::Result<()>;

    /// The last entry's file has had all its bytes; called for an empty
    /// file too.
    fn end_of_file(&mut self) -> std::io::Result<()>;
}

/// Reads a tree as it arrives, in parts of any size, and hands each entry
/// and each part of a file's contents to a [`TreeSink`], keeping no more
/// than an entry's line and names.
#[derive(Debug, Default)]
pub struct TreeReader {
    /// The bytes of an entry's line, or of its path and target, so far.
    pending: Vec<u8>,
    reading: TreeReading,
}

/// What a tree's reader is in the middle of.
#[derive(Debug, Default)]
enum TreeReading {
    /// An entry's line, up to its newline.
    #[default]
    Line,
    /// The path and the target after `entry`'s line, of these lengths.
    Names {
        entry: TreeEntry,
        path_len: usize,
        target_len: usize,
    },
    /// A file's contents, with this many bytes still to come.
    Contents { remaining: u64 },
}

impl TreeReader {
    /// Reads `bytes`, the next part of the tree, handing what they
    /// complete to `sink`. An error when the bytes are no tree, or `sink`
    /// returns one; the reader is of no use after either.
    pub fn feed(
        &mut self,
        mut bytes: &[u8],
        sink: &mut (impl TreeSink + ?Sized),
    ) -> std::io::Result<()> {
        while !bytes.is_empty() {
            match &mut self.reading {
                TreeReading::Line => bytes = self.feed_line(bytes, sink)?,
                TreeReading::Names { .. } => bytes = self.feed_names(bytes, sink)?,
                TreeReading::Contents { remaining } => {
                    let part =
                        usize::try_from(*remaining).map_or(bytes.len(), |r| r.min(bytes.len()));
                    sink.contents(&bytes[..part])?;
                    *remaining -= part as u64;
                    bytes = &bytes[part..];
                    if *remaining == 0 {
                        sink.end_of_file()?;
                        self.reading = TreeReading::Line;
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether the tree fed so far is whole: an error when it ends inside
    /// an entry or a file's contents.
    pub fn finish(&self) -> std::io::Result<()> {
        if matches!(self.reading, TreeReading::Line) && self.pending.is_empty() {
            return Ok(());
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "the tree is cut short",
        ))
    }

    /// Takes an entry's line off the front of `bytes`, or as much of the
    /// line as `bytes` holds, and returns the rest.
    fn feed_line<'a>(
        &mut self,
        bytes: &'a [u8],
        sink: &mut (impl TreeSink + ?Sized),
    ) -> std::io::Result<&'a [u8]> {
        let not_a_tree = || std::io::Error::new(std::io::ErrorKind::InvalidData, "not a tree");

        // The line may have started in an earlier part.
        let Some(end) = bytes.iter().position(|b| *b == b'\n') else {
            self.pending.extend_from_slice(bytes);
            if self.pending.len() > MAX_TREE_LINE {
                return Err(not_a_tree());
            }
            return Ok(&[]);
        };
        self.pending.extend_from_slice(&bytes[..end]);
        let (entry, path_len, target_len) =
            TreeEntry::parse_line(&self.pending).ok_or_else(not_a_tree)?;
        self.pending.clear();
        self.reading = TreeReading::Names {
            entry,
            path_len,
            target_len,
        };

        // An entry with neither a path nor a target, as the path asked
        // for is unless it is a link, is whole already.
        self.feed_names(&bytes[end + 1..], sink)
    }

    /// Takes the path and the target of the entry being read off the
    /// front of `bytes`, or as much of them as `bytes` holds, hands the
    /// entry on once it is whole, and returns the rest.
    fn feed_names<'a>(
        &mut self,
        bytes: &'a [u8],
        sink: &mut (impl TreeSink + ?Sized),
    ) -> std::io::Result<&'a [u8]> {
        let TreeReading::Names {
            entry,
            path_len,
            target_len,
        } = &mut self.reading
        else {
            return Ok(bytes);
        };
        let missing = *path_len + *target_len - self.pending.len();
        let part = missing.min(bytes.len());
        self.pending.extend_from_slice(&bytes[..part]);
        if part < missing {
            return Ok(&[]);
        }

        // The entry is whole: its file's contents come next, if it has
        // any.
        entry.target = self.pending.split_off(*path_len);
        entry.path = std::mem::take(&mut self.pending);
        sink.entry(entry)?;
        self.reading = match (entry.kind, entry.size) {
            (ListedKind::File, 0) => {
                sink.end_of_file()?;
                TreeReading::Line
            }
            (ListedKind::File, size) => TreeReading::Contents { remaining: size },
            _ => TreeReading::Line,
        };
        Ok(&bytes[part..])
    }
}

/// How init makes a store path of `rewind shell --with`'s extras slot
/// appear in the store of the view the shell starts in.
#[derive(Debug, PartialEq, Eq)]
pub enum Placement {
    /// A store path that is a symlink, made again with the same target. A
    /// bind mount would follow the link from where the slot is mounted,
    /// where its target, another store path, is not.
    Link(std::path::PathBuf),
    /// A directory, bind-mounted over one made for it.
    Directory,
    /// A file, bind-mounted over an empty one made for it.
    File,
}

/// How the store path at `source` is placed in a view's store: what it
/// is itself, without following a symlink.
pub fn placement(source: &std::path::Path) -> std::io::Result<Placement> {
    let meta = std::fs::symlink_metadata(source)?;
    if meta.file_type().is_symlink() {
        return Ok(Placement::Link(std::fs::read_link(source)?));
    }
    if meta.is_dir() {
        return Ok(Placement::Directory);
    }
    Ok(Placement::File)
}

/// How the input image becomes the job's filesystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Root {
    /// The image holds store paths. It is mounted read-only under a
    /// writable overlay at /nix/store, and the initramfs is the root, laid
    /// out like the Nix build sandbox.
    Store,
    /// The image is a whole root filesystem. It is mounted under a writable
    /// overlay and the job runs chrooted into it.
    Image,
    /// There is no image; the job runs in the initramfs.
    Initramfs,
}

#[cfg(test)]
mod tests {
    // Sections written one after another and read back, and an answer cut
    // short in the middle of one.
    use super::*;

    #[test]
    fn an_extra_store_path_is_placed_as_what_it_is_not_what_it_names() {
        // A directory, a file, and a symlink to a store path that is not
        // there, as `binutils-wrapper`'s man output links to binutils'
        // own: the link is made again with its target, since a bind mount
        // would follow it to a path the extras slot holds elsewhere.
        let dir = std::env::temp_dir().join(format!("rewind-extras-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("dir")).unwrap();
        std::fs::write(dir.join("file"), "").unwrap();
        let elsewhere = "/nix/store/aqqy8dlac5hm5p45qvmmp1624j4x1cm1-binutils-2.46-man";
        std::os::unix::fs::symlink(elsewhere, dir.join("link")).unwrap();

        assert_eq!(placement(&dir.join("dir")).unwrap(), Placement::Directory);
        assert_eq!(placement(&dir.join("file")).unwrap(), Placement::File);
        assert_eq!(
            placement(&dir.join("link")).unwrap(),
            Placement::Link(std::path::PathBuf::from(elsewhere))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg(feature = "nar")]
    fn an_output_is_hashed_as_nix_hashes_a_store_path() {
        // A tree with a file, an executable and a symlink, and a file on its
        // own, hash to what `nix hash path --algo sha256 --base16` printed
        // for the same tree, the hash Nix records as a path's narHash.
        let dir = std::env::temp_dir().join(format!("rewind-nar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("a"), "hello\n").unwrap();
        std::fs::write(dir.join("bin/run"), "#!/bin/sh\necho hi\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.join("bin/run"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        std::os::unix::fs::symlink("a", dir.join("l")).unwrap();

        assert_eq!(
            nar_hash(&dir).unwrap(),
            "sha256:3396a269de6b6355be0bcaef381dfaddf85eb8237aeff4d930f72816a67080fb"
        );
        assert_eq!(
            nar_hash(&dir.join("a")).unwrap(),
            "sha256:1c37d01af40be2e80691de3cc3df44377a699afbb17c68f080964b2fd071fc13"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sections_come_back_in_order_with_any_bytes() {
        let mut answer = Vec::new();
        for (name, body) in [("pid", &b"42"[..]), ("/build/a b", b"\n\x7fELF\n")] {
            answer.extend(section_header(name, body.len()).into_bytes());
            answer.extend(body);
        }
        assert_eq!(
            sections(&answer).unwrap(),
            vec![
                ("pid".to_string(), &b"42"[..]),
                ("/build/a b".to_string(), &b"\n\x7fELF\n"[..])
            ]
        );
    }

    #[test]
    fn marks_read_back_as_init_wrote_them() {
        // Each mark's text parses back to the mark; text that only starts
        // like one, or says too little or too much, is not one.
        let marks = [
            Mark::Start,
            Mark::Exit { status: 512 },
            Mark::Output {
                path: "/nix/store/x-mylib".into(),
                hash: "sha256:00ff".into(),
            },
            Mark::InspectBegin,
            Mark::InspectEnd(InspectStatus::NotFound),
            Mark::Helper { pid: 34 },
        ]
        .into_iter()
        .chain(Probe::ALL.map(Mark::Probe));
        for mark in marks {
            assert_eq!(Mark::parse(&mark.to_string()), Some(mark));
        }
        assert_eq!(
            Mark::parse("rewind-exit 512"),
            Some(Mark::Exit { status: 512 })
        );
        for not_a_mark in [
            "rewind-exit",
            "rewind-exit x",
            "rewind-start now",
            "rewind-started",
            "rewind-probe",
            "rewind-probe loads",
            "rewind-helper",
            "rewind-helper -1",
            "build",
            "",
        ] {
            assert_eq!(Mark::parse(not_a_mark), None, "{not_a_mark:?}");
        }
    }

    #[test]
    fn requests_read_back_as_rewind_made_them() {
        // Each request's arguments parse back to the request, the job's
        // view as pid 0; malformed arguments are no request.
        let requests = [
            InspectRequest::Cat {
                pid: None,
                path: "/build/a b".into(),
            },
            InspectRequest::Cat {
                pid: Some(42),
                path: "x".into(),
            },
            InspectRequest::Running { pid: None },
            InspectRequest::Running { pid: Some(7) },
            InspectRequest::Files { pid: Some(3) },
            InspectRequest::List {
                pid: None,
                path: "/nix/store/x-out".into(),
            },
            InspectRequest::List {
                pid: Some(12),
                path: "a b".into(),
            },
            InspectRequest::Tree {
                pid: None,
                path: "/nix/store/x-out".into(),
            },
            InspectRequest::Tree {
                pid: Some(12),
                path: "a b".into(),
            },
            InspectRequest::Shell {
                pid: None,
                size: (80, 24),
                with: None,
            },
            InspectRequest::Shell {
                pid: Some(9),
                size: (120, 40),
                with: Some(vec!["/nix/store/x-gdb/bin".into()]),
            },
        ];
        for request in requests {
            assert_eq!(InspectRequest::parse(&request.args()), Some(request));
        }
        let parse = |args: &[&str]| {
            InspectRequest::parse(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(
            parse(&["cat", "0", "/a"]).unwrap(),
            InspectRequest::Cat {
                pid: None,
                path: "/a".into()
            }
        );
        assert_eq!(parse(&["cat", "x", "/a"]), None);
        assert_eq!(parse(&["shell", "0", "80"]), None);
        assert_eq!(parse(&["shell", "0", "80", "24", "--without"]), None);
        assert_eq!(parse(&["format", "/"]), None);
    }

    #[test]
    fn a_listing_reads_back_as_init_wrote_it() {
        // A listing of a file, a link and a directory, whole and then cut
        // short: the lines init writes parse back to the same listing, a
        // link's target included and the cut noted. An answer that is not
        // a listing, such as one cut off mid-line, is none.
        let entries = vec![
            Listed {
                path: "bin/shuffle".into(),
                kind: ListedKind::File,
                mode: 0o755,
                size: 18_504,
                target: None,
            },
            Listed {
                path: "lib/libshuffle.so".into(),
                kind: ListedKind::Symlink,
                mode: 0o777,
                size: 0,
                target: Some("libshuffle.so.1".into()),
            },
            Listed {
                path: "share/a\nb".into(),
                kind: ListedKind::Directory,
                mode: 0o755,
                size: 0,
                target: None,
            },
        ];
        for complete in [ListedAll::Yes, ListedAll::No] {
            let listing = Listing {
                entries: entries.clone(),
                complete,
            };
            let lines = listing.lines();
            assert_eq!(Listing::parse(lines.as_bytes()), Some(listing));
        }
        let empty = Listing {
            entries: Vec::new(),
            complete: ListedAll::Yes,
        };
        assert_eq!(empty.lines(), "");
        assert_eq!(Listing::parse(b""), Some(empty));
        assert_eq!(Listing::parse(b"{\"path\":\"bin"), None);
        assert_eq!(Listing::parse(b"inspect: unknown request\n"), None);
    }

    /// What a tree's reader hands on, in order, for the tests to compare.
    #[derive(Debug, PartialEq, Eq)]
    enum Read {
        Entry(TreeEntry),
        Contents(Vec<u8>),
        EndOfFile,
    }

    /// Keeps everything a tree's reader hands on.
    #[derive(Default)]
    struct Kept(Vec<Read>);

    impl TreeSink for Kept {
        fn entry(&mut self, entry: &TreeEntry) -> std::io::Result<()> {
            self.0.push(Read::Entry(entry.clone()));
            Ok(())
        }

        fn contents(&mut self, bytes: &[u8]) -> std::io::Result<()> {
            // Contents arrive in as many parts as the tree was fed in, and
            // the parts of one file are one file's bytes.
            if let Some(Read::Contents(so_far)) = self.0.last_mut() {
                so_far.extend_from_slice(bytes);
                return Ok(());
            }
            self.0.push(Read::Contents(bytes.to_vec()));
            Ok(())
        }

        fn end_of_file(&mut self) -> std::io::Result<()> {
            self.0.push(Read::EndOfFile);
            Ok(())
        }
    }

    /// An entry of a tree with the owner and time every entry of these
    /// tests has.
    fn tree_entry(path: &[u8], kind: ListedKind, mode: u32, size: u64, target: &[u8]) -> TreeEntry {
        TreeEntry {
            path: path.to_vec(),
            kind,
            mode,
            uid: 1000,
            gid: 100,
            mtime: 1_790_985_600,
            size,
            target: target.to_vec(),
        }
    }

    /// A job of uid 0 in the sandbox `sandbox`, with nothing else set.
    fn root_job(sandbox: Sandbox) -> Job {
        Job {
            program: None,
            argv: vec!["true".into()],
            env: Vec::new(),
            cwd: "/".into(),
            uid: 0,
            gid: 0,
            hostname: "localhost".into(),
            root: Root::Store,
            files: Vec::new(),
            outputs: Vec::new(),
            output: Output::Plain,
            sandbox,
            layers: 0,
            boot: None,
            net: None,
            disk_mount: None,
        }
    }

    #[test]
    fn a_job_file_names_its_sandbox() {
        // A job file names its sandbox, init's namespaces as `shared` and
        // nix-daemon's uid-range sandbox as `uid_range`, and reads back
        // with it.
        let shared = root_job(Sandbox::Shared);
        let json = serde_json::to_value(&shared).unwrap();
        assert_eq!(json["sandbox"], "shared");
        assert_eq!(serde_json::from_value::<Job>(json).unwrap(), shared);

        let uid_range = root_job(Sandbox::UidRange);
        let json = serde_json::to_value(&uid_range).unwrap();
        assert_eq!(json["sandbox"], "uid_range");
        assert_eq!(serde_json::from_value::<Job>(json).unwrap(), uid_range);
    }

    #[test]
    fn a_uid_range_job_is_owned_by_its_mapped_ids() {
        // init gives files and the terminal to the job's ids as they are
        // outside its namespaces: the same ids for a shared job, and root
        // of a uid-range job maps to the first id of the range.
        assert_eq!(root_job(Sandbox::Shared).host_ids(), (0, 0));
        assert_eq!(
            root_job(Sandbox::UidRange).host_ids(),
            (UID_RANGE_FIRST, UID_RANGE_FIRST)
        );
    }

    #[test]
    fn a_tree_reads_back_as_init_wrote_it() {
        // A tree of a directory, a file whose contents hold a newline and
        // bytes that are not text, an empty file, a link and a name that
        // is not UTF-8, written as init writes one: each entry's header,
        // then a file's bytes. The reader hands on the same entries and
        // bytes, and the end of each file, whether the tree arrives whole,
        // a byte at a time or in parts of seven bytes.
        let contents = b"\x7fELF\n\x00 1 2\n";
        let entries = [
            (
                tree_entry(b"", ListedKind::Directory, 0o755, 0, b""),
                &b""[..],
            ),
            (
                tree_entry(
                    b"bin/tool",
                    ListedKind::File,
                    0o755,
                    contents.len() as u64,
                    b"",
                ),
                &contents[..],
            ),
            (
                tree_entry(b"empty", ListedKind::File, 0o600, 0, b""),
                &b""[..],
            ),
            (
                tree_entry(b"bin/alias", ListedKind::Symlink, 0o777, 0, b"tool\n2"),
                &b""[..],
            ),
            (
                tree_entry(b"caf\xe9 \n", ListedKind::Other, 0o644, 0, b""),
                &b""[..],
            ),
        ];
        let mut tree = Vec::new();
        let mut want = Vec::new();
        for (entry, contents) in &entries {
            tree.extend(entry.header());
            tree.extend_from_slice(contents);
            want.push(Read::Entry(entry.clone()));
            if entry.kind != ListedKind::File {
                continue;
            }
            if !contents.is_empty() {
                want.push(Read::Contents(contents.to_vec()));
            }
            want.push(Read::EndOfFile);
        }

        for part in [tree.len(), 1, 7] {
            let mut reader = TreeReader::default();
            let mut kept = Kept::default();
            for bytes in tree.chunks(part) {
                reader.feed(bytes, &mut kept).unwrap();
            }
            reader.finish().unwrap();
            assert_eq!(kept.0, want, "in parts of {part}");
        }
    }

    #[test]
    fn a_tree_cut_short_or_malformed_is_refused() {
        // A tree that ends inside a header, inside a name or inside a
        // file's contents is not whole, and its reader says so when asked.
        // A header that is not one, or that names a path longer than a
        // tree holds, is refused as it arrives.
        let entry = tree_entry(b"bin/tool", ListedKind::File, 0o755, 4, b"");
        let mut whole = entry.header();
        whole.extend_from_slice(b"\x7fELF");
        for cut in [3, entry.header().len() - 2, whole.len() - 1] {
            let mut reader = TreeReader::default();
            reader.feed(&whole[..cut], &mut Kept::default()).unwrap();
            assert!(reader.finish().is_err(), "cut at {cut}");
        }

        let too_long = format!("f 644 0 0 0 0 {} 0\n", MAX_TREE_NAME + 1);
        for bad in [
            "inspect: unknown request\n",
            "x 644 0 0 0 0 1 0\n",
            "f 644 0 0 0 0 1\n",
            too_long.as_str(),
        ] {
            let mut reader = TreeReader::default();
            let fed = reader.feed(bad.as_bytes(), &mut Kept::default());
            assert!(fed.is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_section_longer_than_memory_has_no_sections() {
        // A corrupt length near usize::MAX would wrap the end of its body
        // around to a small number; the answer is cut short instead
        // (found by fuzz/maps).
        let answer = format!("{} pid\n42", usize::MAX - 1);
        assert_eq!(sections(answer.as_bytes()), None);
    }

    #[test]
    fn an_answer_cut_short_has_no_sections() {
        let mut answer = section_header("maps", 10).into_bytes();
        answer.extend(b"short");
        assert_eq!(sections(&answer), None);
    }
}
