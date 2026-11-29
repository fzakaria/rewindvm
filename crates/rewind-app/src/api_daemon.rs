//! Supervision of the bundled `rewind cluster serve` gRPC API daemon over a
//! Unix domain socket, plus discovery of resources bundled inside `Rewind.app`.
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

/// Discovery metadata file written next to the socket while this app owns it.
pub const DISCOVERY_FILE_NAME: &str = "api.json";

/// Paths discovered from the current executable and its enclosing macOS `.app`
/// bundle (if running from one).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BundleInfo {
    /// Resolved `rewind` CLI path (from `REWIND_BIN`, sibling binary in
    /// `Rewind.app/Contents/MacOS/rewind`, or bare `"rewind"` on `PATH`).
    pub rewind_bin: OsString,
    /// True when `rewind_bin` was found inside the same directory as this app.
    pub bundled_cli: bool,
    /// Enclosing `*.app` directory when running from a macOS app bundle.
    pub app_bundle: Option<PathBuf>,
    /// `Contents/Resources` inside the bundle, when present.
    pub resources_dir: Option<PathBuf>,
    /// `Contents/Resources/sdk`, when present.
    pub sdk_dir: Option<PathBuf>,
    /// `Contents/Resources/sdk/python`, when present.
    pub python_sdk_dir: Option<PathBuf>,
    /// `Contents/Resources/proto/rewind/cluster/v1/cluster.proto`, when present.
    pub proto_file: Option<PathBuf>,
    /// `Contents/Resources/fonts`, when present.
    pub fonts_dir: Option<PathBuf>,
    /// `Contents/Resources/guest`, when present.
    pub guest_dir: Option<PathBuf>,
}

impl BundleInfo {
    /// Discovers bundled CLI and SDK paths from the current executable and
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
                let sdk = resources.join("sdk");
                if sdk.is_dir() {
                    let py = sdk.join("python");
                    if py.is_dir() {
                        info.python_sdk_dir = Some(py);
                    }
                    info.sdk_dir = Some(sdk);
                }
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
/// `REWIND_CLUSTER_SOCK`, then `<REWIND_HOME>/rewind.sock`.
pub fn resolve_socket_path(override_path: Option<PathBuf>) -> PathBuf {
    if let Some(path) = override_path {
        return path;
    }
    if let Some(env_path) = std::env::var_os(SOCKET_ENV).filter(|v| !v.is_empty()) {
        return PathBuf::from(env_path);
    }
    if let Some(home) = rewind_home_dir() {
        return home.join(DEFAULT_SOCKET_NAME);
    }
    std::env::temp_dir().join(DEFAULT_SOCKET_NAME)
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
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    struct RunningChild {
        pgid: u32,
        stdin: Option<ChildStdin>,
    }

    struct Shared {
        status: Mutex<ApiStatus>,
        child: Mutex<Option<RunningChild>>,
        stopping: AtomicBool,
        wrote_discovery: AtomicBool,
    }

    /// Handle to the background `rewind cluster serve` UDS daemon supervised by
    /// the desktop app. Stopping or dropping it terminates the child cleanly.
    pub struct ApiDaemon {
        socket_path: PathBuf,
        discovery_path: Option<PathBuf>,
        bundle: BundleInfo,
        shared: Arc<Shared>,
        thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    }

    impl ApiDaemon {
        /// Starts a disabled handle (no daemon spawned, e.g. `--no-api`).
        pub fn disabled(bundle: BundleInfo, socket_path: PathBuf) -> Arc<Self> {
            Arc::new(Self {
                socket_path,
                discovery_path: None,
                bundle,
                shared: Arc::new(Shared {
                    status: Mutex::new(ApiStatus::Disabled),
                    child: Mutex::new(None),
                    stopping: AtomicBool::new(true),
                    wrote_discovery: AtomicBool::new(false),
                }),
                thread: Mutex::new(None),
            })
        }

        /// Starts supervising `rewind cluster serve --socket <path>` in the
        /// background.
        pub fn start(bundle: BundleInfo, socket_override: Option<PathBuf>) -> Arc<Self> {
            let socket_path = resolve_socket_path(socket_override);
            let discovery_path = socket_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.join(DISCOVERY_FILE_NAME));
            let shared = Arc::new(Shared {
                status: Mutex::new(ApiStatus::Starting),
                child: Mutex::new(None),
                stopping: AtomicBool::new(false),
                wrote_discovery: AtomicBool::new(false),
            });

            let daemon = Arc::new(Self {
                socket_path: socket_path.clone(),
                discovery_path: discovery_path.clone(),
                bundle: bundle.clone(),
                shared: Arc::clone(&shared),
                thread: Mutex::new(None),
            });

            let handle = std::thread::Builder::new()
                .name("rewind-api-daemon".into())
                .spawn(move || {
                    supervise_loop(bundle, socket_path, discovery_path, shared);
                })
                .ok();
            if let Ok(mut slot) = daemon.thread.lock() {
                *slot = handle;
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

        /// Gracefully stops the supervised `rewind cluster serve` daemon and
        /// cleans up the discovery file.
        pub fn stop(&self) {
            if self.shared.stopping.swap(true, Ordering::SeqCst) {
                return;
            }
            // Dropping stdin signals `--exit-on-stdin-eof`.
            let pgid = self
                .shared
                .child
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
                .map(|mut running| {
                    drop(running.stdin.take());
                    running.pgid
                });

            if let Some(handle) = self.thread.lock().ok().and_then(|mut t| t.take()) {
                let deadline = Instant::now() + Duration::from_secs(2);
                while !handle.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(25));
                }
                if !handle.is_finished()
                    && let Some(pgid) = pgid
                {
                    sigterm_group(pgid);
                    let kill_deadline = Instant::now() + Duration::from_secs(1);
                    while !handle.is_finished() && Instant::now() < kill_deadline {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
                if handle.is_finished() {
                    let _ = handle.join();
                }
            } else if let Some(pgid) = pgid {
                sigterm_group(pgid);
            }

            if self.shared.wrote_discovery.swap(false, Ordering::SeqCst)
                && let Some(path) = &self.discovery_path
            {
                let _ = std::fs::remove_file(path);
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

    fn set_status(shared: &Shared, next: ApiStatus) {
        if let Ok(mut guard) = shared.status.lock() {
            *guard = next;
        }
    }

    fn sigterm_group(pgid: u32) {
        if let Ok(pgid) = i32::try_from(pgid) {
            // SAFETY: sends SIGTERM to the child process group this app spawned.
            unsafe {
                libc::kill(-pgid, libc::SIGTERM);
            }
        }
    }

    fn socket_already_live(path: &Path) -> bool {
        path.exists() && UnixStream::connect(path).is_ok()
    }

    fn write_discovery_file(
        path: &Path,
        socket_path: &Path,
        endpoint: &str,
        pid: u32,
        bundle: &BundleInfo,
    ) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let payload = serde_json::json!({
            "transport": "unix",
            "socket": socket_path.display().to_string(),
            "endpoint": endpoint,
            "pid": pid,
            "app_pid": std::process::id(),
            "rewind_bin": bundle.rewind_bin_display(),
            "app_bundle": bundle.app_bundle.as_ref().map(|p| p.display().to_string()),
            "sdk_dir": bundle.sdk_dir.as_ref().map(|p| p.display().to_string()),
            "python_sdk": bundle.python_sdk_dir.as_ref().map(|p| p.display().to_string()),
            "proto": bundle.proto_file.as_ref().map(|p| p.display().to_string()),
        });
        if let Ok(bytes) = serde_json::to_vec_pretty(&payload) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, bytes).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }

    fn supervise_loop(
        bundle: BundleInfo,
        socket_path: PathBuf,
        discovery_path: Option<PathBuf>,
        shared: Arc<Shared>,
    ) {
        // If another instance of Rewind.app or `rewind cluster serve` is
        // already serving on this socket, don't clobber it.
        if socket_already_live(&socket_path) {
            let endpoint = format!("unix://{}", socket_path.display());
            set_status(&shared, ApiStatus::External { endpoint });
            return;
        }

        let mut consecutive_quick_failures: u32 = 0;

        while !shared.stopping.load(Ordering::SeqCst) {
            set_status(&shared, ApiStatus::Starting);
            if let Some(parent) = socket_path.parent()
                && !parent.as_os_str().is_empty()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                set_status(
                    &shared,
                    ApiStatus::Failed(format!("could not create socket directory: {e}")),
                );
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
                            "rewind CLI not found ({}); install rewind or run from Rewind.app",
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
            let stdin = child.stdin.take();
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            if let Ok(mut slot) = shared.child.lock() {
                *slot = Some(RunningChild { pgid: pid, stdin });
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

            // Read the single JSON ready line printed by `rewind cluster serve`.
            let mut became_ready = false;
            if let Some(out) = stdout {
                let mut reader = BufReader::new(out);
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() && !line.trim().is_empty() {
                    let endpoint = serde_json::from_str::<serde_json::Value>(&line)
                        .ok()
                        .and_then(|v| v.get("endpoint")?.as_str().map(str::to_string))
                        .unwrap_or_else(|| format!("unix://{}", socket_path.display()));
                    became_ready = true;
                    consecutive_quick_failures = 0;
                    if let Some(disc) = &discovery_path {
                        write_discovery_file(disc, &socket_path, &endpoint, pid, &bundle);
                        shared.wrote_discovery.store(true, Ordering::SeqCst);
                    }
                    set_status(&shared, ApiStatus::Listening { endpoint, pid });
                }
                // Drain any remaining stdout until child exits.
                let mut rest = String::new();
                while reader.read_line(&mut rest).is_ok_and(|n| n > 0) {
                    rest.clear();
                }
            }

            let exit_status = child.wait().ok();
            if let Some(t) = stderr_thread {
                let _ = t.join();
            }
            if let Ok(mut slot) = shared.child.lock() {
                *slot = None;
            }
            if shared.wrote_discovery.swap(false, Ordering::SeqCst)
                && let Some(disc) = &discovery_path
            {
                let _ = std::fs::remove_file(disc);
            }

            if shared.stopping.load(Ordering::SeqCst) {
                set_status(&shared, ApiStatus::Stopped);
                return;
            }

            if !became_ready {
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
            std::thread::sleep(Duration::from_millis(300));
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
        let macos = root.join("Rewind.app/Contents/MacOS");
        let resources = root.join("Rewind.app/Contents/Resources");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::create_dir_all(resources.join("sdk/python")).unwrap();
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
            std::fs::canonicalize(root.join("Rewind.app")).unwrap()
        );
        assert!(info.sdk_dir.is_some());
        assert!(info.python_sdk_dir.is_some());
        assert!(info.proto_file.is_some());
        assert!(info.fonts_dir.is_some());
        assert!(info.guest_dir.is_some());

        // Explicit REWIND_BIN wins over sibling CLI.
        let overridden = BundleInfo::from_paths(Some(&app_exe), Some(OsString::from("/opt/rewind")));
        assert!(!overridden.bundled_cli);
        assert_eq!(overridden.rewind_bin, OsString::from("/opt/rewind"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
