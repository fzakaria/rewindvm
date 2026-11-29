//! Supervision of the bundled `rewind cluster serve` gRPC API daemon over a
//! Unix domain socket, plus discovery of resources bundled inside `Rewind VM.app`.
//!
//! When the desktop app starts (and `--no-api` / `REWIND_APP_NO_API` is not
//! set), it spawns `rewind cluster serve --socket <path> --exit-on-stdin-eof`
//! and keeps its stdin pipe open for the lifetime of the app. When the app
//! quits (or crashes), EOF on stdin makes `rewind cluster serve` shut down
//! cleanly and unlink the socket.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Environment variable overriding the Unix domain socket path, matching
/// `sdk/python/rewind/cluster.py`.
pub const SOCKET_ENV: &str = "REWIND_CLUSTER_SOCK";

/// Set to a truthy value (`1`, `true`, `yes`) to disable the embedded UDS API
/// daemon in `rewind-app`.
pub const NO_API_ENV: &str = "REWIND_APP_NO_API";

/// Default filename for the UDS socket inside Rewind's home directory.
pub const DEFAULT_SOCKET_NAME: &str = "rewind.sock";

/// Paths discovered from the current executable and its enclosing macOS `.app`
/// bundle (if running from one).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BundleInfo {
    /// Resolved `rewind` CLI path (from `REWIND_BIN`, sibling binary in
    /// `Rewind VM.app/Contents/MacOS/rewind`, or bare `"rewind"` on `PATH`).
    pub rewind_bin: OsString,
    /// True when `rewind_bin` was found inside the same directory as this app.
    pub bundled_cli: bool,
    /// Enclosing `*.app` directory when running from a macOS app bundle.
    pub app_bundle: Option<PathBuf>,
    /// `Contents/Resources` inside the bundle, when present.
    pub resources_dir: Option<PathBuf>,
    /// `Contents/Resources/proto/rewind/cluster/v1/cluster.proto`, when present.
    pub proto_file: Option<PathBuf>,
    /// `Contents/Resources/fonts`, when present.
    pub fonts_dir: Option<PathBuf>,
    /// `Contents/Resources/guest`, when present.
    pub guest_dir: Option<PathBuf>,
}

impl BundleInfo {
    /// Discovers bundled CLI and resource paths from the current executable and
    /// environment.
    pub fn discover() -> Self {
        #[cfg(target_family = "wasm")]
        {
            return Self {
                rewind_bin: OsString::from(crate::engine::DEFAULT_PROGRAM),
                ..Self::default()
            };
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let exe = std::env::current_exe().ok();
            let env_bin = std::env::var_os(crate::engine::PROGRAM_ENV).filter(|v| !v.is_empty());
            Self::from_paths(exe.as_deref(), env_bin)
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn from_paths(exe: Option<&Path>, env_bin: Option<OsString>) -> Self {
        let mut info = Self {
            rewind_bin: OsString::from(crate::engine::DEFAULT_PROGRAM),
            ..Self::default()
        };

        let exe_dir = exe.and_then(|p| {
            std::fs::canonicalize(p)
                .ok()
                .and_then(|c| c.parent().map(Path::to_path_buf))
                .or_else(|| p.parent().map(Path::to_path_buf))
        });

        if let Some(dir) = &exe_dir {
            // Detect `<Name>.app/Contents/MacOS` layout.
            if dir.file_name().and_then(|n| n.to_str()) == Some("MacOS")
                && let Some(contents) = dir.parent()
                && contents.file_name().and_then(|n| n.to_str()) == Some("Contents")
                && let Some(bundle) = contents.parent()
            {
                info.app_bundle = Some(bundle.to_path_buf());
            }

            let resources = dir.join("../Resources");
            if resources.is_dir() {
                let resources = std::fs::canonicalize(&resources).unwrap_or(resources);
                let proto = resources.join("proto/rewind/cluster/v1/cluster.proto");
                if proto.is_file() {
                    info.proto_file = Some(proto);
                }
                let fonts = resources.join("fonts");
                if fonts.is_dir() {
                    info.fonts_dir = Some(fonts);
                }
                let guest = resources.join("guest");
                if guest.is_dir() {
                    info.guest_dir = Some(guest);
                }
                info.resources_dir = Some(resources);
            }

            let sibling = dir.join(crate::engine::DEFAULT_PROGRAM);
            if sibling.is_file() {
                info.bundled_cli = true;
                info.rewind_bin = sibling.into_os_string();
            }
        }

        if let Some(explicit) = env_bin {
            info.rewind_bin = explicit;
            info.bundled_cli = false;
        }

        info
    }

    /// The `rewind` CLI path as a display string.
    pub fn rewind_bin_display(&self) -> String {
        Path::new(&self.rewind_bin).display().to_string()
    }
}

/// Current state of the embedded UDS gRPC API server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiStatus {
    Disabled,
    Starting,
    Listening { endpoint: String, pid: u32 },
    External { endpoint: String },
    Failed(String),
    Stopped,
}

/// Snapshot of the API daemon state for rendering in the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiSnapshot {
    pub socket_path: PathBuf,
    pub status: ApiStatus,
    pub bundle: BundleInfo,
}

impl ApiSnapshot {
    /// Returns the `unix://...` gRPC endpoint URI.
    pub fn endpoint(&self) -> String {
        match &self.status {
            ApiStatus::Listening { endpoint, .. } | ApiStatus::External { endpoint } => {
                endpoint.clone()
            }
            _ => format!("unix://{}", self.socket_path.display()),
        }
    }

    /// True when the UDS endpoint is live and ready for gRPC clients.
    pub fn is_live(&self) -> bool {
        matches!(
            self.status,
            ApiStatus::Listening { .. } | ApiStatus::External { .. }
        )
    }
}

/// Resolves the default UDS socket path: explicit override, then
/// `REWIND_CLUSTER_SOCK`, then `<REWIND_HOME>/rewind.sock`. Relative paths are
/// resolved against the process's current working directory so endpoint URIs
/// and copied commands work from any directory.
pub fn resolve_socket_path(override_path: Option<PathBuf>) -> PathBuf {
    let raw = if let Some(path) = override_path {
        path
    } else if let Some(env_path) = std::env::var_os(SOCKET_ENV).filter(|v| !v.is_empty()) {
        PathBuf::from(env_path)
    } else if let Some(home) = rewind_home_dir() {
        home.join(DEFAULT_SOCKET_NAME)
    } else {
        std::env::temp_dir().join(DEFAULT_SOCKET_NAME)
    };
    if raw.is_absolute() {
        raw
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(raw)
    } else {
        raw
    }
}

/// Returns whether the API daemon was disabled via `REWIND_APP_NO_API`.
pub fn disabled_by_env() -> bool {
    std::env::var(NO_API_ENV)
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
}

fn rewind_home_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(crate::engine::HOME_ENV).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("rewind"));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".local/share/rewind"))
}

#[cfg(not(target_family = "wasm"))]
mod native {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::time::{Duration, Instant};

    struct RunningChild {
        pgid: u32,
        stdin: Option<ChildStdin>,
    }

    struct Lifecycle {
        stopping: bool,
        child: Option<RunningChild>,
    }

    struct Shared {
        status: Mutex<ApiStatus>,
        lifecycle: Mutex<Lifecycle>,
    }

    /// Handle to the background `rewind cluster serve` UDS daemon supervised by
    /// the desktop app. Stopping or dropping it terminates the child cleanly.
    pub struct ApiDaemon {
        socket_path: PathBuf,
        bundle: BundleInfo,
        shared: Arc<Shared>,
        thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    }

    impl ApiDaemon {
        /// Starts a disabled handle (no daemon spawned, e.g. `--no-api`).
        pub fn disabled(bundle: BundleInfo, socket_path: PathBuf) -> Arc<Self> {
            Arc::new(Self {
                socket_path,
                bundle,
                shared: Arc::new(Shared {
                    status: Mutex::new(ApiStatus::Disabled),
                    lifecycle: Mutex::new(Lifecycle {
                        stopping: true,
                        child: None,
                    }),
                }),
                thread: Mutex::new(None),
            })
        }

        /// Starts supervising `rewind cluster serve --socket <path>` in the
        /// background.
        pub fn start(bundle: BundleInfo, socket_override: Option<PathBuf>) -> Arc<Self> {
            let socket_path = resolve_socket_path(socket_override);
            let shared = Arc::new(Shared {
                status: Mutex::new(ApiStatus::Starting),
                lifecycle: Mutex::new(Lifecycle {
                    stopping: false,
                    child: None,
                }),
            });

            let daemon = Arc::new(Self {
                socket_path: socket_path.clone(),
                bundle: bundle.clone(),
                shared: Arc::clone(&shared),
                thread: Mutex::new(None),
            });

            match std::thread::Builder::new()
                .name("rewind-api-daemon".into())
                .spawn(move || {
                    supervise_loop(bundle, socket_path, shared);
                }) {
                Ok(handle) => {
                    if let Ok(mut slot) = daemon.thread.lock() {
                        *slot = Some(handle);
                    }
                }
                Err(e) => {
                    set_status(
                        &daemon.shared,
                        ApiStatus::Failed(format!("could not spawn API supervisor thread: {e}")),
                    );
                }
            }
            daemon
        }

        /// Current status snapshot for the UI.
        pub fn snapshot(&self) -> ApiSnapshot {
            let status = self
                .shared
                .status
                .lock()
                .map(|s| s.clone())
                .unwrap_or(ApiStatus::Stopped);
            ApiSnapshot {
                socket_path: self.socket_path.clone(),
                status,
                bundle: self.bundle.clone(),
            }
        }

        /// Gracefully stops the supervised `rewind cluster serve` daemon.
        pub fn stop(&self) {
            let pgid = {
                let Ok(mut lc) = self.shared.lifecycle.lock() else {
                    return;
                };
                if lc.stopping {
                    return;
                }
                lc.stopping = true;
                // Dropping stdin signals `--exit-on-stdin-eof`.
                lc.child.take().map(|mut running| {
                    drop(running.stdin.take());
                    running.pgid
                })
            };

            if let Some(handle) = self.thread.lock().ok().and_then(|mut t| t.take()) {
                let deadline = Instant::now() + Duration::from_secs(2);
                while !handle.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(25));
                }
                if !handle.is_finished()
                    && let Some(pgid) = pgid
                {
                    signal_group(pgid, libc::SIGTERM);
                    let kill_deadline = Instant::now() + Duration::from_secs(1);
                    while !handle.is_finished() && Instant::now() < kill_deadline {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    if !handle.is_finished() {
                        signal_group(pgid, libc::SIGKILL);
                    }
                }
                if handle.is_finished() {
                    let _ = handle.join();
                }
            } else if let Some(pgid) = pgid {
                signal_group(pgid, libc::SIGTERM);
            }

            if let Ok(mut status) = self.shared.status.lock()
                && !matches!(*status, ApiStatus::Disabled)
            {
                *status = ApiStatus::Stopped;
            }
        }
    }

    impl Drop for ApiDaemon {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn is_stopping(shared: &Shared) -> bool {
        shared
            .lifecycle
            .lock()
            .map(|lc| lc.stopping)
            .unwrap_or(true)
    }

    fn set_status(shared: &Shared, next: ApiStatus) {
        if let Ok(mut guard) = shared.status.lock() {
            *guard = next;
        }
    }

    fn signal_group(pgid: u32, sig: libc::c_int) {
        if let Ok(pgid) = i32::try_from(pgid) {
            // SAFETY: sends a signal to the child process group this app spawned.
            unsafe {
                libc::kill(-pgid, sig);
            }
        }
    }

    /// Returns true when another `rewind cluster serve` process holds the
    /// exclusive `<socket>.lock` flock for `socket_path`. Foreign applications
    /// never hold this lock, so we never mistake a foreign socket for a Rewind
    /// API server.
    pub(super) fn lock_held_by_rewind(socket_path: &Path) -> bool {
        let Some(file_name) = socket_path.file_name() else {
            return false;
        };
        let mut lock_name = file_name.to_os_string();
        lock_name.push(".lock");
        let lock_path = match socket_path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.join(lock_name),
            _ => PathBuf::from(lock_name),
        };
        let Ok(file) = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path)
        else {
            return false;
        };
        matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
    }

    fn socket_connectable(socket_path: &Path) -> bool {
        std::os::unix::net::UnixStream::connect(socket_path).is_ok()
    }

    fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
        if dir.exists() {
            return Ok(());
        }
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }

    fn sleep_interruptible(shared: &Shared, total: Duration) {
        let end = Instant::now() + total;
        while Instant::now() < end && !is_stopping(shared) {
            let remaining = end.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    }

    fn supervise_loop(bundle: BundleInfo, socket_path: PathBuf, shared: Arc<Shared>) {
        let mut consecutive_quick_failures: u32 = 0;

        while !is_stopping(&shared) {
            // If another Rewind server already owns `<socket>.lock`, monitor both
            // lock ownership AND actual socket connectivity so a deleted/dead
            // socket is never reported as live.
            if lock_held_by_rewind(&socket_path) {
                let endpoint = format!("unix://{}", socket_path.display());
                consecutive_quick_failures = 0;
                let mut unconnectable_ticks: u32 = 0;
                while !is_stopping(&shared) && lock_held_by_rewind(&socket_path) {
                    if socket_connectable(&socket_path) {
                        unconnectable_ticks = 0;
                        set_status(
                            &shared,
                            ApiStatus::External {
                                endpoint: endpoint.clone(),
                            },
                        );
                    } else {
                        unconnectable_ticks = unconnectable_ticks.saturating_add(1);
                        if unconnectable_ticks <= 3 {
                            set_status(&shared, ApiStatus::Starting);
                        } else {
                            set_status(
                                &shared,
                                ApiStatus::Failed(format!(
                                    "existing Rewind daemon holds lock, but {} is unreachable",
                                    socket_path.display()
                                )),
                            );
                        }
                    }
                    sleep_interruptible(&shared, Duration::from_secs(1));
                }
                continue;
            }

            set_status(&shared, ApiStatus::Starting);
            if let Some(parent) = socket_path.parent()
                && !parent.as_os_str().is_empty()
                && let Err(e) = ensure_private_dir(parent)
            {
                set_status(
                    &shared,
                    ApiStatus::Failed(format!("could not create socket directory: {e}")),
                );
                return;
            }

            if is_stopping(&shared) {
                set_status(&shared, ApiStatus::Stopped);
                return;
            }

            let mut cmd = Command::new(&bundle.rewind_bin);
            cmd.args(["cluster", "serve", "--socket"])
                .arg(&socket_path)
                .arg("--exit-on-stdin-eof")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0);

            let mut child: Child = match cmd.spawn() {
                Ok(child) => child,
                Err(e) => {
                    let msg = if e.kind() == std::io::ErrorKind::NotFound {
                        format!(
                            "rewind CLI not found ({}); install rewind or run from Rewind VM.app",
                            bundle.rewind_bin_display()
                        )
                    } else {
                        format!("failed to start rewind cluster serve: {e}")
                    };
                    set_status(&shared, ApiStatus::Failed(msg));
                    return;
                }
            };

            let pid = child.id();
            let mut stdin = child.stdin.take();
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            // Atomically check `stopping` and publish the child under the same
            // mutex so `stop()` can never miss a child spawned concurrently.
            let aborted_during_start = {
                if let Ok(mut lc) = shared.lifecycle.lock() {
                    if lc.stopping {
                        true
                    } else {
                        lc.child = Some(RunningChild {
                            pgid: pid,
                            stdin: stdin.take(),
                        });
                        false
                    }
                } else {
                    true
                }
            };
            if aborted_during_start {
                drop(stdin);
                signal_group(pid, libc::SIGTERM);
                let _ = child.wait();
                set_status(&shared, ApiStatus::Stopped);
                return;
            }

            // Drain stderr on a helper thread so the child never blocks on a
            // full pipe buffer, keeping the last non-empty line for errors.
            let last_err = Arc::new(Mutex::new(String::new()));
            let stderr_thread = stderr.map(|err| {
                let last_err = Arc::clone(&last_err);
                std::thread::spawn(move || {
                    let reader = BufReader::new(err);
                    for line in reader.lines().map_while(Result::ok) {
                        let trimmed = line.trim();
                        if !trimmed.is_empty()
                            && let Ok(mut guard) = last_err.lock()
                        {
                            *guard = trimmed.to_string();
                        }
                    }
                })
            });

            // Read stdout until we receive a valid JSON ready line carrying a
            // non-empty `"endpoint"`, then hand off remaining stdout draining
            // to a helper thread so the supervisor can actively probe socket
            // health while the child stays alive.
            let mut ready_endpoint: Option<String> = None;
            let mut stdout_thread: Option<std::thread::JoinHandle<()>> = None;
            if let Some(out) = stdout {
                let mut reader = BufReader::new(out);
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 0) {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(line.trim())
                        && let Some(endpoint) = val
                            .get("endpoint")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                    {
                        ready_endpoint = Some(endpoint.to_string());
                        break;
                    }
                    line.clear();
                }
                if ready_endpoint.is_some() {
                    stdout_thread = Some(std::thread::spawn(move || {
                        let mut sink = String::new();
                        while reader.read_line(&mut sink).is_ok_and(|n| n > 0) {
                            sink.clear();
                        }
                    }));
                }
            }

            let became_ready = ready_endpoint.is_some();
            let exit_status = if let Some(endpoint) = ready_endpoint {
                consecutive_quick_failures = 0;
                set_status(
                    &shared,
                    ApiStatus::Listening {
                        endpoint: endpoint.clone(),
                        pid,
                    },
                );
                let mut unconnectable_ticks: u32 = 0;
                let mut status = None;
                loop {
                    match child.try_wait() {
                        Ok(Some(st)) => {
                            status = Some(st);
                            break;
                        }
                        Ok(None) => {}
                        Err(_) => break,
                    }
                    if is_stopping(&shared) {
                        status = child.wait().ok();
                        break;
                    }
                    if socket_connectable(&socket_path) {
                        if unconnectable_ticks > 0 {
                            unconnectable_ticks = 0;
                            set_status(
                                &shared,
                                ApiStatus::Listening {
                                    endpoint: endpoint.clone(),
                                    pid,
                                },
                            );
                        }
                    } else {
                        unconnectable_ticks = unconnectable_ticks.saturating_add(1);
                        if unconnectable_ticks >= 2 {
                            set_status(
                                &shared,
                                ApiStatus::Failed(format!(
                                    "gRPC socket {} is no longer reachable",
                                    socket_path.display()
                                )),
                            );
                        }
                    }
                    sleep_interruptible(&shared, Duration::from_millis(500));
                }
                status
            } else {
                child.wait().ok()
            };
            if let Some(t) = stdout_thread {
                let _ = t.join();
            }
            if let Some(t) = stderr_thread {
                let _ = t.join();
            }
            if let Ok(mut lc) = shared.lifecycle.lock() {
                lc.child = None;
            }

            if is_stopping(&shared) {
                set_status(&shared, ApiStatus::Stopped);
                return;
            }

            if !became_ready {
                // If another Rewind instance won the socket lock concurrently,
                // seamlessly switch to watching it instead of reporting failure.
                if lock_held_by_rewind(&socket_path) {
                    continue;
                }
                consecutive_quick_failures += 1;
                let err_line = last_err
                    .lock()
                    .ok()
                    .map(|s| s.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| match exit_status {
                        Some(st) => format!("rewind cluster serve exited ({st})"),
                        None => "rewind cluster serve exited before ready".to_string(),
                    });
                set_status(&shared, ApiStatus::Failed(err_line));
                if consecutive_quick_failures >= 2 {
                    return;
                }
            }

            // Brief backoff before restarting (e.g. if a client sent Shutdown).
            sleep_interruptible(&shared, Duration::from_millis(300));
        }
    }
}

#[cfg(target_family = "wasm")]
mod native {
    use super::*;

    pub struct ApiDaemon {
        socket_path: PathBuf,
        bundle: BundleInfo,
    }

    impl ApiDaemon {
        pub fn disabled(bundle: BundleInfo, socket_path: PathBuf) -> Arc<Self> {
            Arc::new(Self {
                socket_path,
                bundle,
            })
        }

        pub fn start(bundle: BundleInfo, socket_override: Option<PathBuf>) -> Arc<Self> {
            Self::disabled(bundle, resolve_socket_path(socket_override))
        }

        pub fn snapshot(&self) -> ApiSnapshot {
            ApiSnapshot {
                socket_path: self.socket_path.clone(),
                status: ApiStatus::Disabled,
                bundle: self.bundle.clone(),
            }
        }

        pub fn stop(&self) {}
    }
}

pub use native::ApiDaemon;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_info_discovers_macos_app_layout() {
        let root = std::env::temp_dir().join(format!(
            "rewind-app-bundle-test-{}",
            std::process::id()
        ));
        let macos = root.join("Rewind VM.app/Contents/MacOS");
        let resources = root.join("Rewind VM.app/Contents/Resources");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::create_dir_all(resources.join("proto/rewind/cluster/v1")).unwrap();
        std::fs::create_dir_all(resources.join("fonts")).unwrap();
        std::fs::create_dir_all(resources.join("guest")).unwrap();

        let app_exe = macos.join("rewind-app");
        let cli_exe = macos.join("rewind");
        let proto = resources.join("proto/rewind/cluster/v1/cluster.proto");
        std::fs::write(&app_exe, b"").unwrap();
        std::fs::write(&cli_exe, b"").unwrap();
        std::fs::write(&proto, b"").unwrap();

        let info = BundleInfo::from_paths(Some(&app_exe), None);
        assert!(info.bundled_cli);
        assert_eq!(
            std::fs::canonicalize(Path::new(&info.rewind_bin)).unwrap(),
            std::fs::canonicalize(&cli_exe).unwrap()
        );
        assert_eq!(
            std::fs::canonicalize(info.app_bundle.as_ref().unwrap()).unwrap(),
            std::fs::canonicalize(root.join("Rewind VM.app")).unwrap()
        );
        assert!(info.proto_file.is_some());
        assert!(info.fonts_dir.is_some());
        assert!(info.guest_dir.is_some());

        // Explicit REWIND_BIN wins over sibling CLI.
        let overridden = BundleInfo::from_paths(Some(&app_exe), Some(OsString::from("/opt/rewind")));
        assert!(!overridden.bundled_cli);
        assert_eq!(overridden.rewind_bin, OsString::from("/opt/rewind"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn resolve_socket_path_makes_relative_paths_absolute_and_lock_check_ignores_foreign_sockets() {
        let resolved = resolve_socket_path(Some(PathBuf::from("relative-api.sock")));
        assert!(resolved.is_absolute(), "expected absolute path: {resolved:?}");
        assert!(resolved.ends_with("relative-api.sock"));

        // A listening socket from another app has no Rewind `.lock` flock.
        let sock = PathBuf::from(format!("/tmp/rwd-foreign-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        assert!(!native::lock_held_by_rewind(&sock));
        let _ = std::fs::remove_file(&sock);
    }
}
