//! Language-agnostic gRPC server (`rewind cluster serve`) driving an
//! interactive [`ClusterSession`], recorded cluster queries/exports, and
//! zero-port bidirectional TCP tunnels into read-only in-memory cluster forks.
//!
//! Speaks standard HTTP/2 gRPC (`rewind.cluster.v1.ClusterService`) over either
//! a Unix domain socket (`--socket <PATH>`, or an ephemeral `$TMPDIR` socket by
//! default) or TCP (`--listen <ADDR:PORT>`).

use std::collections::HashMap;
use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rewind_trace::cluster::{
    ClusterSpecFile, FaultSpecFile, LinkSpecFile, NemesisSpecFile, NetworkSpecFile, NodeFileSpec,
    NodeSpecFile,
};
use rewind_vmm::cluster::BranchConfig;
use rewind_vmm::disk::DiskFaultConfig;
use rewind_vmm::net::{ClogMode, HidEvent, LinkOverride, NetEvent};
use rewind_vmm::{ClockSource, CpuModel};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc as tokio_mpsc, oneshot, watch};
use tokio_stream::Stream;
use tokio_stream::wrappers::{TcpListenerStream, UnixListenerStream};
use tonic::transport::Server;
use tonic::{Request, Response, Status, Streaming};

use crate::cluster::{
    ClusterPruneFilter, ClusterRun, ClusterRunOptions, ClusterVerdictFilter, parse_spec_file,
    prepare_cluster, prune_clusters,
};
use crate::cluster_session::{
    ClusterSession, LogStream, files_result_from_inspection,
};
use crate::explore::{ExploreSpecOptions, explore_cluster_spec};
use crate::forward::{ChannelMsg, ForwardSpec, IncomingChannel, run_forward_loop};
use crate::home::{Guest, Home};
use crate::inspect::{Inspection, cat_on_machine, list_on_machine};
use crate::run::{CompareMachine, Keyframes};

#[allow(
    clippy::all,
    clippy::allow_attributes_without_reason,
    clippy::unwrap_used,
    missing_debug_implementations,
    unreachable_pub,
    unused_qualifications,
    dead_code,
    reason = "generated protobuf and tonic gRPC service stubs"
)]
pub(crate) mod proto {
    tonic::include_proto!("rewind.cluster.v1");
}

use proto::cluster_service_server::{ClusterService, ClusterServiceServer};
use proto::*;

const MAX_GRPC_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

/// Server defaults inherited from CLI flags and environment variables (such as
/// `REWIND_SEED`, `REWIND_SCHEDULE`, `REWIND_NEMESIS`, `REWIND_FAULT_FROM_MS`,
/// `REWIND_FAULT_UNTIL_MS`, `REWIND_KEYFRAMES` injected by `rewind cluster check`).
#[derive(Clone, Debug)]
pub struct ServeDefaults {
    pub home: Home,
    pub guest: Guest,
    pub cpu: CpuModel,
    pub clock: ClockSource,
    pub workdir: PathBuf,
}

/// Bind target for `rewind cluster serve`.
#[derive(Clone, Debug)]
pub enum GrpcBind {
    /// Listen on a Unix domain socket (cleaned up on exit).
    Unix(PathBuf),
    /// Listen on an ephemeral Unix socket inside a newly-created, exclusively
    /// owned `0700` directory under the given parent temp directory.
    UnixEphemeralIn(PathBuf),
    /// Listen on a TCP address (e.g. `127.0.0.1:50051` or `127.0.0.1:0`).
    Tcp(SocketAddr),
}

/// Starts the gRPC `ClusterService` server, prints one JSON ready line to
/// stdout, and serves until `Shutdown` is called (or stdin reaches EOF when
/// `exit_on_stdin_eof` is set).
pub fn serve_grpc(
    bind: GrpcBind,
    defaults: ServeDefaults,
    exit_on_stdin_eof: bool,
) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("rewind-grpc")
        .build()
        .context("creating tokio runtime for gRPC server")?;
    let res = rt.block_on(serve_grpc_async(bind, defaults, exit_on_stdin_eof));
    // Bound Tokio runtime teardown so abandoned client connection tasks cannot
    // stall process exit past the shutdown deadline.
    rt.shutdown_timeout(Duration::from_millis(250));
    res
}

/// Maximum Unix domain socket pathname length (excluding NUL terminator).
/// macOS/BSD `sockaddr_un.sun_path` is 104 bytes; Linux is 108 bytes.
#[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
const MAX_SUN_PATH_LEN: usize = 103;
#[cfg(not(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd")))]
const MAX_SUN_PATH_LEN: usize = 107;

/// Owns a bound Unix domain socket, its sibling `.lock` file, and its `(dev, ino)`
/// identity so cleanup only ever unlinks the exact socket created by this server.
#[derive(Debug)]
struct OwnedUnixSocket {
    path: PathBuf,
    ephemeral_dir: Option<PathBuf>,
    #[cfg(unix)]
    lock_path: PathBuf,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    _lock: std::fs::File,
}

impl OwnedUnixSocket {
    /// Creates an exclusively owned `0700` directory under `parent_tmp` (never
    /// reusing a pre-existing directory or following a symlink) and binds
    /// `s.sock` inside it.
    fn bind_ephemeral_in(parent_tmp: &Path) -> Result<(PathBuf, tokio::net::UnixListener, Self)> {
        static EPH_SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let mut dir_path = None;
        for _ in 0..64 {
            let seq = EPH_SEQ.fetch_add(1, Ordering::Relaxed);
            let now_nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let candidate = parent_tmp.join(format!("rwd-{pid:x}-{seq}-{:x}", now_nanos & 0xffff));
            #[cfg(unix)]
            let created = {
                use std::os::unix::fs::DirBuilderExt as _;
                std::fs::DirBuilder::new().mode(0o700).create(&candidate)
            };
            #[cfg(not(unix))]
            let created = std::fs::create_dir(&candidate);
            match created {
                Ok(()) => {
                    dir_path = Some(candidate);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!(
                            "creating private ephemeral socket directory under {}",
                            parent_tmp.display()
                        )
                    });
                }
            }
        }
        let eph_dir = dir_path.ok_or_else(|| {
            anyhow::anyhow!(
                "could not allocate unique ephemeral socket directory under {}",
                parent_tmp.display()
            )
        })?;
        let sock_path = eph_dir.join("s.sock");
        match Self::bind(sock_path.clone(), Some(eph_dir.clone())) {
            Ok((listener, owned)) => Ok((sock_path, listener, owned)),
            Err(err) => {
                let _ = std::fs::remove_dir_all(&eph_dir);
                Err(err)
            }
        }
    }

    fn bind(
        path: PathBuf,
        ephemeral_dir: Option<PathBuf>,
    ) -> Result<(tokio::net::UnixListener, Self)> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let path_len = path.as_os_str().as_bytes().len();
            if path_len > MAX_SUN_PATH_LEN {
                bail!(
                    "Unix socket path is too long ({path_len} bytes, max {MAX_SUN_PATH_LEN}): {}",
                    path.display()
                );
            }
        }

        let parent_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf);
        if ephemeral_dir.is_none()
            && let Some(parent) = &parent_dir
            && !parent.exists()
        {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)
                    .with_context(|| format!("creating socket directory {}", parent.display()))?;
            }
            #[cfg(not(unix))]
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating socket directory {}", parent.display()))?;
        }

        #[cfg(unix)]
        {
            use std::fs::OpenOptions;
            use std::os::unix::ffi::OsStrExt as _;
            use std::os::unix::fs::{
                DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _,
                PermissionsExt as _,
            };

            let parent_path = parent_dir.as_deref().unwrap_or(Path::new("."));
            let parent_meta = std::fs::metadata(parent_path).with_context(|| {
                format!("inspecting socket parent directory {}", parent_path.display())
            })?;
            // Reject explicit sockets placed in group- or world-writable
            // directories upfront so every published socket can be safely
            // cleaned up on Drop and restarted cleanly without stale files.
            if ephemeral_dir.is_none() && (parent_meta.mode() & 0o022 != 0) {
                bail!(
                    "refusing to bind gRPC Unix socket {} in group- or world-writable directory {} (mode {:o}); use a private 0700 subdirectory instead",
                    path.display(),
                    parent_path.display(),
                    parent_meta.mode() & 0o7777
                );
            }

            let file_name = path
                .file_name()
                .ok_or_else(|| anyhow::anyhow!("Unix socket path has no file name: {}", path.display()))?;
            let mut lock_name = file_name.to_os_string();
            lock_name.push(".lock");
            let lock_path = match &parent_dir {
                Some(p) => p.join(lock_name),
                None => PathBuf::from(lock_name),
            };
            let lock_file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&lock_path)
                .with_context(|| format!("opening socket lockfile {}", lock_path.display()))?;
            match lock_file.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => {
                    bail!(
                        "gRPC Unix socket {} is already owned by another rewind server",
                        path.display()
                    );
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(e).with_context(|| {
                        format!("locking socket lockfile {}", lock_path.display())
                    });
                }
            }

            // While holding the exclusive lock, inspect any existing entry.
            // Never unlink a regular file, symlink, live socket, socket in a
            // shared writable directory, or socket whose probe failed ambiguously.
            match std::fs::symlink_metadata(&path) {
                Ok(meta) => {
                    if !meta.file_type().is_socket() {
                        bail!(
                            "refusing to overwrite non-socket path {}",
                            path.display()
                        );
                    }
                    match std::os::unix::net::UnixStream::connect(&path) {
                        Ok(_) => {
                            bail!(
                                "gRPC Unix socket {} is already accepting connections",
                                path.display()
                            );
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                            std::fs::remove_file(&path).with_context(|| {
                                format!("removing stale Unix socket {}", path.display())
                            })?;
                        }
                        Err(e) => {
                            bail!(
                                "refusing to remove existing Unix socket {} (probe failed with {e})",
                                path.display()
                            );
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("inspecting socket path {}", path.display()));
                }
            }

            // Bind inside a private 0700 staging directory on the SAME filesystem,
            // set mode 0600 before exposing the socket, then publish exclusively
            // with `hard_link` (atomic EEXIST if an intervening file appeared).
            static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
            let parent_dev = Some(parent_meta.dev());
            let stage_candidates = [
                parent_dir
                    .as_deref()
                    .unwrap_or(Path::new("."))
                    .join(format!(".r{:x}-{seq}", std::process::id())),
                parent_dir
                    .as_deref()
                    .unwrap_or(Path::new("."))
                    .join(format!(".r{seq}")),
                PathBuf::from("/tmp").join(format!(".r{:x}-{seq}", std::process::id())),
            ];
            let stage_dir = stage_candidates
                .into_iter()
                .find(|dir| {
                    let sock_len = dir.join("s").as_os_str().as_bytes().len();
                    if sock_len > MAX_SUN_PATH_LEN {
                        return false;
                    }
                    // Require same filesystem so hard_link never hits EXDEV.
                    if let (Some(p_dev), Some(base)) = (parent_dev, dir.parent())
                        && let Ok(b_meta) = std::fs::metadata(base)
                    {
                        return b_meta.dev() == p_dev;
                    }
                    true
                })
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "cannot privately stage Unix socket {} within {MAX_SUN_PATH_LEN}-byte AF_UNIX limit on the same filesystem",
                        path.display()
                    )
                })?;

            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&stage_dir)
                .with_context(|| {
                    format!("creating private socket staging dir {}", stage_dir.display())
                })?;

            let staged_sock = stage_dir.join("s");
            let bind_res = (|| -> Result<(tokio::net::UnixListener, u64, u64)> {
                let listener = tokio::net::UnixListener::bind(&staged_sock).with_context(|| {
                    format!("binding gRPC Unix socket at {}", staged_sock.display())
                })?;
                std::fs::set_permissions(&staged_sock, std::fs::Permissions::from_mode(0o600))
                    .with_context(|| {
                        format!("setting 0600 permissions on {}", staged_sock.display())
                    })?;
                // Capture `(dev, ino)` inside our private 0700 staging dir BEFORE
                // publishing so a concurrent replacement at `path` can never be
                // misrecorded as our owned inode.
                let staged_meta = std::fs::symlink_metadata(&staged_sock).with_context(|| {
                    format!("reading metadata of staged socket {}", staged_sock.display())
                })?;
                // Atomic exclusive publication: fails with EEXIST if another
                // process created anything at `path` during staging.
                std::fs::hard_link(&staged_sock, &path).with_context(|| {
                    format!(
                        "exclusively publishing gRPC Unix socket {} -> {}",
                        staged_sock.display(),
                        path.display()
                    )
                })?;
                std::fs::remove_file(&staged_sock).with_context(|| {
                    format!("unlinking staged Unix socket {}", staged_sock.display())
                })?;
                Ok((listener, staged_meta.dev(), staged_meta.ino()))
            })();

            let _ = std::fs::remove_file(&staged_sock);
            let _ = std::fs::remove_dir(&stage_dir);
            let (listener, dev, ino) = bind_res?;

            let owned = Self {
                path,
                ephemeral_dir,
                lock_path,
                dev,
                ino,
                _lock: lock_file,
            };
            Ok((listener, owned))
        }

        #[cfg(not(unix))]
        {
            let listener = tokio::net::UnixListener::bind(&path)
                .with_context(|| format!("binding gRPC Unix socket at {}", path.display()))?;
            let owned = Self {
                path,
                ephemeral_dir,
            };
            Ok((listener, owned))
        }
    }
}

impl Drop for OwnedUnixSocket {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
            if let Ok(meta) = std::fs::symlink_metadata(&self.path)
                && meta.file_type().is_socket()
                && meta.dev() == self.dev
                && meta.ino() == self.ino
            {
                let _ = std::fs::remove_file(&self.path);
            }
            if let Some(dir) = &self.ephemeral_dir {
                let _ = std::fs::remove_file(&self.lock_path);
                let _ = std::fs::remove_dir(dir);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = std::fs::remove_file(&self.path);
            if let Some(dir) = &self.ephemeral_dir {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }
}

async fn serve_grpc_async(
    bind: GrpcBind,
    defaults: ServeDefaults,
    exit_on_stdin_eof: bool,
) -> Result<()> {
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let shutdown_tx = Arc::new(shutdown_tx);
    let (worker_tx, worker_handle) = spawn_session_worker(defaults.clone());
    let inspections = Arc::new(InspectionRegistry::new());

    if exit_on_stdin_eof {
        let tx = Arc::clone(&shutdown_tx);
        std::thread::Builder::new()
            .name("rewind-grpc-stdin".into())
            .spawn(move || {
                let mut buf = [0u8; 64];
                let mut stdin = std::io::stdin().lock();
                loop {
                    match std::io::Read::read(&mut stdin, &mut buf) {
                        Ok(0) | Err(_) => {
                            let _ = tx.send(true);
                            break;
                        }
                        Ok(_) => {}
                    }
                }
            })
            .context("spawning stdin-eof monitor thread")?;
    }

    // Scope `server` (and its cloned `worker_tx`) inside this block so it is
    // ALWAYS dropped before `worker_handle.join()` on every exit path,
    // including early stdin EOF before entering `serve_with_incoming_shutdown`.
    let serve_result = {
        let svc = ClusterGrpcService {
            defaults,
            worker_tx: worker_tx.clone(),
            inspections: Arc::clone(&inspections),
            shutdown: Arc::clone(&shutdown_tx),
        };
        let server = ClusterServiceServer::new(svc)
            .max_decoding_message_size(MAX_GRPC_MESSAGE_BYTES)
            .max_encoding_message_size(MAX_GRPC_MESSAGE_BYTES);

        let shutdown_fut = {
            let mut rx = shutdown_rx.clone();
            let inspections = Arc::clone(&inspections);
            async move {
                let _ = rx.wait_for(|&v| v).await;
                // Stop active inspection forks immediately so open Tunnel
                // streams terminate instead of blocking Tonic's graceful drain.
                inspections.stop_all();
                // Allow a Shutdown RPC response frame to flush cleanly.
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        };

        let bounded_serve = |serve_fut: Pin<Box<dyn Future<Output = Result<()>> + Send>>| {
            let mut rx = shutdown_rx.clone();
            async move {
                let mut serve_fut = serve_fut;
                tokio::select! {
                    res = &mut serve_fut => res,
                    _ = async {
                        let _ = rx.wait_for(|&v| v).await;
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    } => {
                        // Drain exceeded grace period; exit cleanly so socket/lock cleanup runs.
                        Ok(())
                    }
                }
            }
        };

        if *shutdown_rx.borrow() {
            Ok(())
        } else {
            match bind {
                GrpcBind::Unix(path) => {
                    let (listener, _owned_socket) = OwnedUnixSocket::bind(path.clone(), None)?;
                    if *shutdown_rx.borrow() {
                        Ok(())
                    } else {
                        let path_str = path.display().to_string();
                        let ready = json!({
                            "transport": "unix",
                            "endpoint": format!("unix://{path_str}"),
                            "socket": path_str,
                        });
                        println!("{ready}");
                        let _ = std::io::stdout().flush();

                        bounded_serve(Box::pin(async move {
                            Server::builder()
                                .add_service(server)
                                .serve_with_incoming_shutdown(
                                    UnixListenerStream::new(listener),
                                    shutdown_fut,
                                )
                                .await
                                .context("gRPC Unix socket server failed")
                        }))
                        .await
                    }
                }
                GrpcBind::UnixEphemeralIn(parent_tmp) => {
                    let (path, listener, _owned_socket) =
                        OwnedUnixSocket::bind_ephemeral_in(&parent_tmp)?;
                    if *shutdown_rx.borrow() {
                        Ok(())
                    } else {
                        let path_str = path.display().to_string();
                        let ready = json!({
                            "transport": "unix",
                            "endpoint": format!("unix://{path_str}"),
                            "socket": path_str,
                        });
                        println!("{ready}");
                        let _ = std::io::stdout().flush();

                        bounded_serve(Box::pin(async move {
                            Server::builder()
                                .add_service(server)
                                .serve_with_incoming_shutdown(
                                    UnixListenerStream::new(listener),
                                    shutdown_fut,
                                )
                                .await
                                .context("gRPC Unix socket server failed")
                        }))
                        .await
                    }
                }
                GrpcBind::Tcp(addr) => {
                    let listener = tokio::net::TcpListener::bind(addr)
                        .await
                        .with_context(|| format!("binding gRPC TCP listener on {addr}"))?;
                    if *shutdown_rx.borrow() {
                        Ok(())
                    } else {
                        let actual = listener.local_addr()?;
                        let endpoint = actual.to_string();
                        let ready = json!({
                            "transport": "tcp",
                            "endpoint": endpoint,
                            "listen": endpoint,
                        });
                        println!("{ready}");
                        let _ = std::io::stdout().flush();

                        bounded_serve(Box::pin(async move {
                            Server::builder()
                                .add_service(server)
                                .serve_with_incoming_shutdown(
                                    TcpListenerStream::new(listener),
                                    shutdown_fut,
                                )
                                .await
                                .context("gRPC TCP server failed")
                        }))
                        .await
                    }
                }
            }
        }
    };

    // Ensure `shutdown_rx` stays live until after serve finishes.
    let _ = &mut shutdown_rx;

    // Cleanly tear down all inspection forks and signal the session worker to
    // exit explicitly (so even if a lingering Tonic connection task still holds
    // a cloned sender, the worker exits promptly within a bounded deadline).
    inspections.stop_all();
    let (ack_tx, _ack_rx) = oneshot::channel();
    let _ = worker_tx.send(WorkerTask {
        op: WorkerOp::Shutdown,
        reply: ack_tx,
    });
    drop(worker_tx);
    let join_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !worker_handle.is_finished() && std::time::Instant::now() < join_deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    if worker_handle.is_finished() {
        let _ = worker_handle.join();
    }

    serve_result
}

// ---------------------------------------------------------------------------
// Inspection fork registry (concurrent read-only forks + gRPC Tunnel)
// ---------------------------------------------------------------------------

struct InspectionHandle {
    nodes: Vec<String>,
    incoming_tx: std_mpsc::Sender<IncomingChannel>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl InspectionHandle {
    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

struct InspectionRegistry {
    next_id: AtomicU64,
    entries: Mutex<HashMap<u64, InspectionHandle>>,
}

impl InspectionRegistry {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn insert(&self, handle: InspectionHandle) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut map) = self.entries.lock() {
            map.insert(id, handle);
        }
        id
    }

    fn attach_channel(
        &self,
        id: u64,
        node: &str,
        guest_port: u16,
        host_to_guest: std_mpsc::Receiver<ChannelMsg>,
        guest_to_host: tokio_mpsc::UnboundedSender<ChannelMsg>,
    ) -> std::result::Result<(), Status> {
        let map = self
            .entries
            .lock()
            .map_err(|_| Status::internal("inspection registry lock poisoned"))?;
        let handle = map
            .get(&id)
            .ok_or_else(|| Status::not_found(format!("unknown inspection id {id}")))?;
        if !handle.nodes.iter().any(|n| n == node) {
            return Err(Status::not_found(format!(
                "unknown node {node:?} in inspection {id} (nodes: {})",
                handle.nodes.join(", ")
            )));
        }
        handle
            .incoming_tx
            .send(IncomingChannel {
                node: node.to_string(),
                guest_port,
                host_to_guest,
                guest_to_host,
            })
            .map_err(|_| Status::unavailable(format!("inspection {id} has stopped")))?;
        Ok(())
    }

    fn stop(&self, id: u64) -> bool {
        let removed = self.entries.lock().ok().and_then(|mut m| m.remove(&id));
        if let Some(mut handle) = removed {
            handle.stop_and_join();
            true
        } else {
            false
        }
    }

    fn stop_all(&self) {
        let drained: Vec<InspectionHandle> = self
            .entries
            .lock()
            .ok()
            .map(|mut m| m.drain().map(|(_, v)| v).collect())
            .unwrap_or_default();
        for mut handle in drained {
            handle.stop_and_join();
        }
    }
}

// ---------------------------------------------------------------------------
// Dedicated session worker thread (owns Option<ClusterSession>)
// ---------------------------------------------------------------------------

enum WorkerOp {
    Shutdown,
    Start(StartRequest),
    StartFromSnapshot(StartFromSnapshotRequest),
    Status,
    Advance(AdvanceRequest),
    WaitSignal(WaitSignalRequest),
    WaitProbe(WaitProbeRequest),
    Release(ReleaseRequest),
    Signals(SignalsRequest),
    WaitExit(WaitExitRequest),
    Finish(FinishRequest),
    Partition(PartitionRequest),
    Heal(HealRequest),
    SetLink(SetLinkRequest),
    ClogLink(ClogLinkRequest),
    UnclogLink(UnclogLinkRequest),
    ClogNode(ClogNodeRequest),
    Unclog(OptionalNodeRequest),
    SetNemesis(ToggleRequest),
    SetBuggify(ToggleRequest),
    Probes(OptionalClusterRequest),
    BuggifySites(OptionalClusterRequest),
    Coverage(OptionalNodeRequest),
    NetEvents(NetEventsRequest),
    Crash(NodeRequest),
    Restart(NodeRequest),
    Pause(NodeRequest),
    Resume(NodeRequest),
    StepClock(StepClockRequest),
    SetClockDrift(SetClockDriftRequest),
    DiskStats(NodeRequest),
    SetDiskFaults(SetDiskFaultsRequest),
    SendInput(SendInputRequest),
    SendHid(SendHidRequest),
    Logs(LogsRequest),
    Ps(PsRequest),
    Events(EventsRequest),
    Cat(CatRequest),
    Files(FilesRequest),
    Screenshot(ScreenshotRequest),
    Snapshot(SnapshotRequest),
    SaveSnapshot(SaveSnapshotRequest),
    Restore(RestoreRequest),
    Checkpoint(CheckpointRequest),
    Rewind(RewindRequest),
    RunSpec(RunSpecRequest),
    Explore(ExploreRequest),
    ListClusters,
    ShowCluster(OptionalClusterRequest),
    RemoveClusters(RemoveClustersRequest),
    PruneClusters(PruneClustersRequest),
    Replay(ReplayRequest),
    Fork(ForkRequest),
    ExportPcap(ExportPcapRequest),
    ExportVideo(ExportVideoRequest),
    ExportFrames(ExportFramesRequest),
    LastFinishedDir,
}

enum WorkerResp {
    Empty,
    Json(String),
    ClusterTime(ClusterTimeResponse),
    BootCount(BootCountResponse),
    Release(ReleaseResponse),
    Partition(PartitionResponse),
    Until(UntilResponse),
    Toggle(ToggleResponse),
    Probes(ProbesResponse),
    BuggifySites(BuggifySitesResponse),
    Logs(LogsResponse),
    Cat(CatResponse),
    RemoveClusters(RemoveClustersResponse),
    Snapshot(SnapshotResponse),
    SaveSnapshot(SaveSnapshotResponse),
    Checkpoint(CheckpointResponse),
    Rewind(RewindResponse),
    LastFinishedDir(Option<PathBuf>),
}

struct WorkerTask {
    op: WorkerOp,
    reply: oneshot::Sender<Result<WorkerResp>>,
}

fn spawn_session_worker(
    defaults: ServeDefaults,
) -> (std_mpsc::Sender<WorkerTask>, std::thread::JoinHandle<()>) {
    let (tx, rx) = std_mpsc::channel::<WorkerTask>();
    let handle = std::thread::Builder::new()
        .name("rewind-cluster-session".into())
        .spawn(move || {
            let mut session: Option<ClusterSession> = None;
            let mut last_finished_dir: Option<PathBuf> = None;
            while let Ok(task) = rx.recv() {
                let is_shutdown = matches!(task.op, WorkerOp::Shutdown);
                let res = handle_worker_op(
                    task.op,
                    &mut session,
                    &mut last_finished_dir,
                    &defaults,
                );
                let _ = task.reply.send(res);
                if is_shutdown {
                    break;
                }
            }
            drop(session);
        })
        .expect("spawning cluster session worker thread");
    (tx, handle)
}

#[derive(Deserialize)]
struct StartParams {
    #[serde(default = "default_cluster_name")]
    name: String,
    seed: Option<u64>,
    schedule: Option<u64>,
    nemesis_enabled: Option<bool>,
    buggify: Option<bool>,
    fault_window_from_ms: Option<u64>,
    fault_window_until_ms: Option<u64>,
    epoch: Option<u64>,
    mem_mib: Option<u64>,
    cores: Option<u32>,
    max_virtual_ms: Option<u64>,
    slice_us: Option<u64>,
    #[serde(default)]
    packages: Vec<String>,
    stop_when: Option<String>,
    keyframes: Option<bool>,
    #[serde(default)]
    echo: bool,
    wall_timeout_ms: Option<u64>,
    #[serde(default)]
    network: NetworkSpecFile,
    #[serde(default)]
    links: Vec<LinkSpecFile>,
    #[serde(default)]
    faults: Vec<FaultSpecFile>,
    nemesis: Option<NemesisSpecFile>,
    nodes: Vec<NodeStartParams>,
}

#[derive(Deserialize)]
struct NodeStartParams {
    name: String,
    ip: Option<String>,
    role: Option<String>,
    zone: Option<String>,
    rack: Option<String>,
    dc: Option<String>,
    root: Option<PathBuf>,
    #[serde(default)]
    packages: Vec<String>,
    command: Vec<String>,
    #[serde(default)]
    env: Vec<String>,
    cwd: Option<String>,
    uid: Option<u32>,
    gid: Option<u32>,
    mem_mib: Option<u64>,
    cores: Option<u32>,
    #[serde(default)]
    clock_skew_ms: i64,
    #[serde(default)]
    clock_drift_ppm: i32,
    #[serde(default)]
    display: bool,
    display_width: Option<u32>,
    display_height: Option<u32>,
    disk_mib: Option<u64>,
    disk_image: Option<PathBuf>,
    disk_mount: Option<String>,
    #[serde(default)]
    nested_kvm: bool,
    #[serde(default)]
    files: Vec<NodeFileSpec>,
}

fn default_cluster_name() -> String {
    "cluster".into()
}

fn default_explore_branches() -> usize {
    32
}

fn default_true() -> bool {
    true
}

fn default_explore_warm_ms() -> u64 {
    50
}

fn default_explore_mode() -> crate::explore::ExploreMode {
    crate::explore::ExploreMode::Guided
}

fn default_explore_sample_ms() -> u64 {
    20
}

#[derive(Deserialize)]
struct ExploreParams {
    spec_path: Option<PathBuf>,
    #[serde(default = "default_cluster_name")]
    name: String,
    mem_mib: Option<u64>,
    cores: Option<u32>,
    stop_when: Option<String>,
    max_virtual_ms: Option<u64>,
    slice_us: Option<u64>,
    #[serde(default)]
    packages: Vec<String>,
    #[serde(default)]
    network: NetworkSpecFile,
    #[serde(default)]
    links: Vec<LinkSpecFile>,
    #[serde(default)]
    faults: Vec<FaultSpecFile>,
    nemesis: Option<NemesisSpecFile>,
    #[serde(default)]
    nodes: Vec<NodeStartParams>,

    #[serde(default = "default_explore_mode")]
    mode: crate::explore::ExploreMode,
    #[serde(default = "default_explore_branches")]
    branches: usize,
    time_budget_ms: Option<u64>,
    #[serde(default = "default_explore_sample_ms")]
    sample_ms: u64,
    #[serde(default)]
    edge_buckets: crate::explore::EdgeBuckets,
    sancov: Option<String>,
    sancov_nodes: Option<Vec<String>>,
    #[serde(default = "default_explore_warm_ms")]
    warm_ms: u64,
    warm_until_signal: Option<String>,
    #[serde(default)]
    quiesce_ms: u64,
    #[serde(default = "default_true")]
    warm_cache: bool,
    #[serde(default)]
    seed: u64,
    jobs: Option<usize>,
    epoch: Option<u64>,
    #[serde(default)]
    nemesis_enabled: bool,
    #[serde(default)]
    buggify: bool,
    jitter_ms: Option<u64>,
    jitter_us: Option<u64>,
    #[serde(default)]
    link_overrides: Vec<LinkOverride>,
    disk_faults: Option<DiskFaultConfig>,
    #[serde(default)]
    all: bool,
    max_failure_groups: Option<usize>,
    #[serde(default = "default_true")]
    abort_on_systematic_failure: bool,
    #[serde(default)]
    record_failure: bool,
    #[serde(default)]
    minimize: bool,
    minimize_out: Option<PathBuf>,
    wall_timeout_ms: Option<u64>,
    #[serde(default)]
    sites_from: Vec<PathBuf>,
}

fn node_start_to_spec(n: NodeStartParams) -> NodeSpecFile {
    NodeSpecFile {
        name: n.name,
        ip: n.ip,
        role: n.role,
        zone: n.zone,
        rack: n.rack,
        dc: n.dc,
        root: n.root,
        packages: n.packages,
        command: n.command,
        env: n.env,
        cwd: n.cwd,
        uid: n.uid,
        gid: n.gid,
        mem_mib: n.mem_mib,
        cores: n.cores,
        clock_skew_ms: n.clock_skew_ms,
        clock_drift_ppm: n.clock_drift_ppm,
        display: n.display,
        display_width: n.display_width,
        display_height: n.display_height,
        disk_mib: n.disk_mib,
        disk_image: n.disk_image,
        disk_mount: n.disk_mount,
        nested_kvm: n.nested_kvm,
        files: n.files,
    }
}

fn env_u64(key: &str) -> Option<u64> {
    std::env::var(key).ok().and_then(|v| v.parse().ok())
}

fn env_bool(key: &str) -> Option<bool> {
    std::env::var(key).ok().and_then(|v| match v.as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    })
}

fn handle_worker_op(
    op: WorkerOp,
    session: &mut Option<ClusterSession>,
    last_finished_dir: &mut Option<PathBuf>,
    defaults: &ServeDefaults,
) -> Result<WorkerResp> {
    match op {
        WorkerOp::Shutdown => {
            *session = None;
            *last_finished_dir = None;
            Ok(WorkerResp::Empty)
        }
        WorkerOp::LastFinishedDir => Ok(WorkerResp::LastFinishedDir(last_finished_dir.clone())),
        WorkerOp::Start(req) => {
            let p: StartParams = serde_json::from_str(&req.params_json)
                .context("invalid params_json for Start")?;
            let mut network = p.network;
            network.links.extend(p.links);
            let spec = ClusterSpecFile {
                name: p.name,
                mem_mib: p.mem_mib,
                cores: p.cores,
                stop_when: p.stop_when,
                max_virtual_ms: p.max_virtual_ms,
                slice_us: p.slice_us,
                packages: p.packages,
                network,
                faults: p.faults,
                nemesis: p.nemesis,
                nodes: p.nodes.into_iter().map(node_start_to_spec).collect(),
            };

            let seed = env_u64("REWIND_SEED").or(p.seed).unwrap_or(0);
            let schedule = env_u64("REWIND_SCHEDULE").or(p.schedule).unwrap_or(0);
            let nemesis_enabled = env_bool("REWIND_NEMESIS")
                .or(p.nemesis_enabled)
                .unwrap_or(false);
            let buggify_enabled = env_bool("REWIND_BUGGIFY")
                .or(p.buggify)
                .unwrap_or(false);
            let from_ms = env_u64("REWIND_FAULT_FROM_MS").or(p.fault_window_from_ms);
            let until_ms = env_u64("REWIND_FAULT_UNTIL_MS").or(p.fault_window_until_ms);
            let take_kf = env_bool("REWIND_KEYFRAMES")
                .or(p.keyframes)
                .unwrap_or(true);

            let opts = ClusterRunOptions {
                seed,
                schedule,
                fault_window_from_ns: from_ms.map_or(0, |m| m.saturating_mul(1_000_000)),
                fault_window_until_ns: until_ms.map_or(u64::MAX, |m| m.saturating_mul(1_000_000)),
                epoch: p.epoch,
                cpu: defaults.cpu,
                clock: defaults.clock,
                mem_mib_override: None,
                cores_override: None,
                max_virtual_ms_override: None,
                nemesis_enabled,
                buggify_enabled,
                jitter_ns: None,
                link_overrides: Vec::new(),
                keyframes: if take_kf {
                    Keyframes::Take
                } else {
                    Keyframes::Skip
                },
                echo: p.echo,
                wall_timeout: p.wall_timeout_ms.map(Duration::from_millis),
                parent: None,
            };

            if session.is_some() {
                bail!(
                    "a cluster session is already active on this server; call Finish before starting another cluster, or connect to a dedicated server"
                );
            }
            *last_finished_dir = None;
            let s = ClusterSession::start(
                defaults.home.clone(),
                &defaults.guest,
                &spec,
                &defaults.workdir,
                &opts,
            )?;
            let status = s.status()?;
            *session = Some(s);
            Ok(WorkerResp::Json(serde_json::to_string(&status)?))
        }
        WorkerOp::StartFromSnapshot(p) => {
            if session.is_some() {
                bail!(
                    "a cluster session is already active on this server; call Finish before starting another cluster, or connect to a dedicated server"
                );
            }
            let resolved = resolve_path(PathBuf::from(p.path), defaults);
            let take_kf = env_bool("REWIND_KEYFRAMES")
                .or(p.keyframes)
                .unwrap_or(true);
            let kf_mode = if take_kf {
                Keyframes::Take
            } else {
                Keyframes::Skip
            };
            *last_finished_dir = None;
            let s = ClusterSession::start_from_snapshot(
                defaults.home.clone(),
                &resolved,
                p.name,
                kf_mode,
                p.echo,
            )?;
            let status = s.status()?;
            *session = Some(s);
            Ok(WorkerResp::Json(serde_json::to_string(&status)?))
        }
        WorkerOp::Status => {
            let s = require_session(session)?;
            Ok(WorkerResp::Json(serde_json::to_string(&s.status()?)?))
        }
        WorkerOp::Advance(p) => {
            let delta_ns = p
                .ns
                .or_else(|| p.us.map(|u| u.saturating_mul(1_000)))
                .or_else(|| p.ms.map(|m| m.saturating_mul(1_000_000)));
            let until_ns = p.until_ms.map(|m| m.saturating_mul(1_000_000));
            let wall = p.wall_timeout_ms.map(Duration::from_millis);
            let s = require_session(session)?;
            let res = s.advance(delta_ns, until_ns, wall)?;
            Ok(WorkerResp::Json(serde_json::to_string(&res)?))
        }
        WorkerOp::WaitSignal(p) => {
            let names: Option<Vec<String>> = if !p.names.is_empty() {
                Some(p.names)
            } else {
                p.name.map(|n| vec![n])
            };
            let nodes: Option<Vec<String>> = if !p.nodes.is_empty() {
                Some(p.nodes)
            } else {
                p.node.map(|n| vec![n])
            };
            let timeout_ns = p.timeout_ms.map(|m| m.saturating_mul(1_000_000));
            let wall = p.wall_timeout_ms.map(Duration::from_millis);
            let s = require_session(session)?;
            let res = s.wait_signal_with_deadlock(
                names.as_deref(),
                nodes.as_deref(),
                p.barrier,
                timeout_ns,
                p.from_start,
                wall,
                p.detect_deadlock,
            )?;
            Ok(WorkerResp::Json(serde_json::to_string(&res)?))
        }
        WorkerOp::WaitProbe(p) => {
            let names: Vec<String> = if !p.names.is_empty() {
                p.names
            } else {
                p.name.into_iter().collect()
            };
            let nodes: Option<Vec<String>> = if !p.nodes.is_empty() {
                Some(p.nodes)
            } else {
                p.node.map(|n| vec![n])
            };
            let timeout_ns = p.timeout_ms.map(|m| m.saturating_mul(1_000_000));
            let wall = p.wall_timeout_ms.map(Duration::from_millis);
            let s = require_session(session)?;
            let res = s.wait_probe_with_deadlock(
                &names,
                nodes.as_deref(),
                p.min_hits,
                timeout_ns,
                p.from_start,
                wall,
                p.detect_deadlock,
            )?;
            Ok(WorkerResp::Json(serde_json::to_string(&res)?))
        }
        WorkerOp::Release(p) => {
            let status = if p.status == 0 {
                200
            } else {
                u16::try_from(p.status).context("invalid HTTP status code in Release")?
            };
            let s = require_session(session)?;
            let released =
                s.release_barrier(&p.name, p.node.as_deref(), status, p.content_type, p.body)?;
            let st = s.status()?;
            Ok(WorkerResp::Release(ReleaseResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
                released: released as u64,
            }))
        }
        WorkerOp::Signals(p) => {
            let s = require_session(session)?;
            Ok(WorkerResp::Json(
                json!({ "signals": s.signals(p.since) }).to_string(),
            ))
        }
        WorkerOp::WaitExit(p) => {
            let timeout_ns = p.timeout_ms.map(|m| m.saturating_mul(1_000_000));
            let wall = p.wall_timeout_ms.map(Duration::from_millis);
            let s = require_session(session)?;
            let res = s.wait_exit_with_deadlock(
                p.node.as_deref(),
                timeout_ns,
                wall,
                p.detect_deadlock,
            )?;
            Ok(WorkerResp::Json(serde_json::to_string(&res)?))
        }
        WorkerOp::Partition(p) => {
            let s = require_session(session)?;
            let b = if p.has_b { Some(p.b.as_slice()) } else { None };
            let blocked = s.partition(&p.a, b, p.symmetric)?;
            let st = s.status()?;
            Ok(WorkerResp::Partition(PartitionResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
                blocked_links: blocked as u64,
            }))
        }
        WorkerOp::Heal(p) => {
            let s = require_session(session)?;
            let a = if p.has_a { Some(p.a.as_slice()) } else { None };
            let b = if p.has_b { Some(p.b.as_slice()) } else { None };
            s.heal(a, b)?;
            let st = s.status()?;
            Ok(WorkerResp::ClusterTime(ClusterTimeResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
            }))
        }
        WorkerOp::SetLink(p) => {
            let latency_ns = p
                .latency_us
                .map(|u| u.saturating_mul(1_000))
                .or_else(|| p.latency_ms.map(|m| m.saturating_mul(1_000_000)));
            let jitter_ns = p
                .jitter_us
                .map(|u| u.saturating_mul(1_000))
                .or_else(|| p.jitter_ms.map(|m| m.saturating_mul(1_000_000)));
            let s = require_session(session)?;
            s.set_link(
                &p.from,
                &p.to,
                latency_ns,
                jitter_ns,
                p.drop_ppm,
                p.duplicate_ppm,
                p.bidirectional,
            )?;
            let st = s.status()?;
            Ok(WorkerResp::ClusterTime(ClusterTimeResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
            }))
        }
        WorkerOp::Crash(p) => {
            let s = require_session(session)?;
            let boot_count = s.crash(&p.node)?;
            let st = s.status()?;
            Ok(WorkerResp::BootCount(BootCountResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
                boot_count,
            }))
        }
        WorkerOp::Restart(p) => {
            let s = require_session(session)?;
            let boot_count = s.restart(&p.node)?;
            let st = s.status()?;
            Ok(WorkerResp::BootCount(BootCountResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
                boot_count,
            }))
        }
        WorkerOp::Coverage(p) => {
            let s = require_session(session)?;
            let mut nodes = serde_json::Map::new();
            for (name, cov) in s.coverage()? {
                if p.node.as_ref().is_some_and(|n| *n != name) {
                    continue;
                }
                // Each module's key, as hex, with its counters and how many
                // of its edges were taken.
                let modules: Vec<_> = cov
                    .edges
                    .iter()
                    .map(|(key, counters)| {
                        json!({
                            "key": format!("{key:016x}"),
                            "edges": counters.len(),
                            "taken": counters.iter().filter(|c| **c != 0).count(),
                        })
                    })
                    .collect();
                nodes.insert(
                    name,
                    json!({
                        "probes": cov.probes(),
                        "max_probes": cov.max_probes(),
                        "buggify_sites": cov.buggify_sites(),
                        "buggify": cov.buggify,
                        "features": crate::coverage::features(0, &cov).len(),
                        "edges_taken": cov.edges_reached(),
                        "modules": modules,
                        "syscalls_reached": cov.syscalls_reached(),
                        "syscalls": cov.syscalls.formatted(),
                        "syscalls_dropped": cov.syscalls.total_dropped(),
                        "stats": cov.stats,
                    }),
                );
            }
            if let Some(n) = &p.node
                && !nodes.contains_key(n)
            {
                bail!("node {n:?} has no coverage region");
            }
            Ok(WorkerResp::Json(json!({ "nodes": nodes }).to_string()))
        }
        WorkerOp::DiskStats(p) => {
            let s = require_session(session)?;
            let stats = s.disk_stats(&p.node)?;
            Ok(WorkerResp::Json(
                json!({ "node": p.node, "disk": stats }).to_string(),
            ))
        }
        WorkerOp::SetDiskFaults(p) => {
            let s = require_session(session)?;
            let cfg = DiskFaultConfig {
                seed: p.seed,
                read_latency_us: p.read_latency_us,
                write_latency_us: p.write_latency_us,
                flush_latency_us: p.flush_latency_us,
                jitter_us: p.jitter_us,
                partial_flush_on_crash_ppm: p.partial_flush_on_crash_ppm,
                torn_write_on_crash_ppm: p.torn_write_on_crash_ppm,
                io_error_ppm: p.io_error_ppm,
            };
            s.set_disk_faults(&p.node, cfg)?;
            let st = s.status()?;
            Ok(WorkerResp::ClusterTime(ClusterTimeResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
            }))
        }
        WorkerOp::ClogLink(p) => {
            let duration_ns = p
                .duration_ns
                .or_else(|| p.duration_us.map(|u| u.saturating_mul(1_000)))
                .or_else(|| p.duration_ms.map(|m| m.saturating_mul(1_000_000)))
                .context("ClogLink requires duration_ms, duration_us, or duration_ns")?;
            let s = require_session(session)?;
            let until_ns = s.clog_link(&p.from, &p.to, duration_ns, p.bidirectional)?;
            let st = s.status()?;
            Ok(WorkerResp::Until(UntilResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
                until_ns,
            }))
        }
        WorkerOp::UnclogLink(p) => {
            let s = require_session(session)?;
            s.unclog_link(&p.from, &p.to, p.bidirectional)?;
            let st = s.status()?;
            Ok(WorkerResp::ClusterTime(ClusterTimeResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
            }))
        }
        WorkerOp::ClogNode(p) => {
            let duration_ns = p
                .duration_ns
                .or_else(|| p.duration_us.map(|u| u.saturating_mul(1_000)))
                .or_else(|| p.duration_ms.map(|m| m.saturating_mul(1_000_000)))
                .context("ClogNode requires duration_ms, duration_us, or duration_ns")?;
            let mode = match p.mode.as_str() {
                "" | "all" => ClogMode::All,
                "send" => ClogMode::Send,
                "recv" => ClogMode::Recv,
                other => bail!("unknown clog mode {other:?} (expected all, send, or recv)"),
            };
            let s = require_session(session)?;
            let until_ns = s.clog_node(&p.node, duration_ns, mode)?;
            let st = s.status()?;
            Ok(WorkerResp::Until(UntilResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
                until_ns,
            }))
        }
        WorkerOp::Unclog(p) => {
            let s = require_session(session)?;
            s.unclog(p.node.as_deref())?;
            let st = s.status()?;
            Ok(WorkerResp::ClusterTime(ClusterTimeResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
            }))
        }
        WorkerOp::Pause(p) => {
            let s = require_session(session)?;
            s.pause(&p.node)?;
            let st = s.status()?;
            Ok(WorkerResp::ClusterTime(ClusterTimeResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
            }))
        }
        WorkerOp::Resume(p) => {
            let s = require_session(session)?;
            s.resume(&p.node)?;
            let st = s.status()?;
            Ok(WorkerResp::ClusterTime(ClusterTimeResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
            }))
        }
        WorkerOp::StepClock(p) => {
            let delta_ns = p
                .delta_ns
                .or_else(|| p.delta_us.map(|u| u.saturating_mul(1_000)))
                .or_else(|| p.delta_ms.map(|m| m.saturating_mul(1_000_000)))
                .context("StepClock requires delta_ms, delta_us, or delta_ns")?;
            let s = require_session(session)?;
            s.step_clock(&p.node, delta_ns)?;
            let st = s.status()?;
            Ok(WorkerResp::ClusterTime(ClusterTimeResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
            }))
        }
        WorkerOp::SetClockDrift(p) => {
            let s = require_session(session)?;
            s.set_clock_drift(&p.node, p.drift_ppm)?;
            let st = s.status()?;
            Ok(WorkerResp::ClusterTime(ClusterTimeResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
            }))
        }
        WorkerOp::SetNemesis(p) => {
            let s = require_session(session)?;
            s.set_nemesis(p.enabled)?;
            let st = s.status()?;
            Ok(WorkerResp::Toggle(ToggleResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
                enabled: st.nemesis_enabled,
            }))
        }
        WorkerOp::SetBuggify(p) => {
            let s = require_session(session)?;
            s.set_buggify(p.enabled)?;
            let st = s.status()?;
            Ok(WorkerResp::Toggle(ToggleResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
                enabled: st.buggify_enabled,
            }))
        }
        WorkerOp::Probes(p) => {
            let probes = if p.cluster.is_some() || session.is_none() {
                let run = resolve_cluster_run(
                    p.cluster.as_deref(),
                    last_finished_dir,
                    defaults,
                    "Probes",
                )?;
                run.manifest.probes.into_iter().collect()
            } else {
                let s = require_session(session)?;
                s.probes()?.into_iter().collect()
            };
            Ok(WorkerResp::Probes(ProbesResponse { probes }))
        }
        WorkerOp::BuggifySites(p) => {
            let sites = if p.cluster.is_some() || session.is_none() {
                let run = resolve_cluster_run(
                    p.cluster.as_deref(),
                    last_finished_dir,
                    defaults,
                    "BuggifySites",
                )?;
                run.manifest.buggify_sites.into_iter().collect()
            } else {
                let s = require_session(session)?;
                s.buggify_sites()?.into_iter().collect()
            };
            Ok(WorkerResp::BuggifySites(BuggifySitesResponse { sites }))
        }
        WorkerOp::SendInput(p) => {
            let s = require_session(session)?;
            s.send_input(&p.node, p.data)?;
            let st = s.status()?;
            Ok(WorkerResp::ClusterTime(ClusterTimeResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
            }))
        }
        WorkerOp::SendHid(p) => {
            let events: Vec<HidEvent> = p
                .events
                .into_iter()
                .map(|ev| HidEvent {
                    kind: ev.event_type as u16,
                    code: ev.code as u16,
                    value: ev.value,
                })
                .collect();
            let s = require_session(session)?;
            s.send_hid(&p.node, events)?;
            let st = s.status()?;
            Ok(WorkerResp::ClusterTime(ClusterTimeResponse {
                cluster_ns: st.cluster_ns,
                cluster_step: st.cluster_step,
            }))
        }
        WorkerOp::Logs(p) => {
            let since = usize::try_from(p.since).unwrap_or(usize::MAX);
            if p.cluster.is_some() || session.is_none() {
                let run = resolve_cluster_run(
                    p.cluster.as_deref(),
                    last_finished_dir,
                    defaults,
                    "Logs",
                )?;
                let node_run = run.node_run(&p.node)?;
                let mut all_lines = Vec::new();
                node_run.output_lines(p.step, &mut |line| {
                    all_lines.push(line.text.to_string());
                })?;
                let next_offset = all_lines.len();
                let start = since.min(next_offset);
                return Ok(WorkerResp::Logs(LogsResponse {
                    lines: all_lines[start..].to_vec(),
                    next_offset: next_offset as u64,
                }));
            }
            let stream = match p.stream.as_deref() {
                Some(st) => LogStream::parse(st)?,
                None => LogStream::Output,
            };
            let s = require_session(session)?;
            let (lines, next_offset) = s.logs(&p.node, stream, since)?;
            Ok(WorkerResp::Logs(LogsResponse {
                lines,
                next_offset: next_offset as u64,
            }))
        }
        WorkerOp::NetEvents(p) => {
            let since = usize::try_from(p.since).unwrap_or(usize::MAX);
            let (raw_events, next_offset, node_names): (Vec<NetEvent>, usize, Vec<String>) =
                if p.cluster.is_some() || session.is_none() {
                    let run = resolve_cluster_run(
                        p.cluster.as_deref(),
                        last_finished_dir,
                        defaults,
                        "NetEvents",
                    )?;
                    let all = run.net_events()?;
                    let total = all.len();
                    let start = since.min(total);
                    let names = run.manifest.nodes.iter().map(|n| n.name.clone()).collect();
                    (all[start..].to_vec(), total, names)
                } else {
                    let s = require_session(session)?;
                    let (events, next) = s.net_events(since);
                    (events, next, s.node_names().to_vec())
                };
            let filtered = filter_net_events(
                &raw_events,
                &node_names,
                p.node.as_deref(),
                p.faults,
                p.drops,
                p.from_ms,
                p.to_ms,
            )?;
            Ok(WorkerResp::Json(
                json!({ "events": filtered, "next_offset": next_offset }).to_string(),
            ))
        }
        WorkerOp::Ps(p) => {
            let val = if p.cluster.is_some() || session.is_none() {
                let run = resolve_cluster_run(
                    p.cluster.as_deref(),
                    last_finished_dir,
                    defaults,
                    "Ps",
                )?;
                let node_run = run.node_run(&p.node)?;
                let trace = node_run.trace()?;
                processes_json(trace, p.step, p.all)
            } else {
                let s = require_session(session)?;
                let trace = s.node_trace(&p.node)?;
                processes_json(&trace, p.step, p.all)
            };
            Ok(WorkerResp::Json(val.to_string()))
        }
        WorkerOp::Events(p) => {
            let from = p.from_step.unwrap_or(0);
            let to = p.to_step.unwrap_or(u64::MAX);
            let val = if p.cluster.is_some() || session.is_none() {
                let run = resolve_cluster_run(
                    p.cluster.as_deref(),
                    last_finished_dir,
                    defaults,
                    "Events",
                )?;
                let node_run = run.node_run(&p.node)?;
                let trace = node_run.trace()?;
                let events: Vec<_> = trace
                    .events
                    .iter()
                    .filter(|e| (from..=to).contains(&e.step))
                    .collect();
                json!({ "events": events })
            } else {
                let s = require_session(session)?;
                let trace = s.node_trace(&p.node)?;
                let events: Vec<_> = trace
                    .events
                    .iter()
                    .filter(|e| (from..=to).contains(&e.step))
                    .collect();
                json!({ "events": events })
            };
            Ok(WorkerResp::Json(val.to_string()))
        }
        WorkerOp::Cat(p) => {
            let insp = if p.cluster.is_some() || p.step.is_some() || session.is_none() {
                let run = resolve_cluster_run(
                    p.cluster.as_deref(),
                    last_finished_dir,
                    defaults,
                    "Cat",
                )?;
                let target_step = match p.step {
                    Some(st) => st,
                    None => run.node_run(&p.node)?.trace()?.last_step(),
                };
                let (mut machine, actual_step) =
                    run.seek_node(&defaults.home, &p.node, target_step)?;
                cat_on_machine(&mut machine, actual_step, p.pid, &p.path)?
            } else {
                let s = require_session(session)?;
                s.cat_inspection(&p.node, &p.path, p.pid)?
            };
            if let Some(out) = p.out_path {
                let resolved = resolve_path(PathBuf::from(out), defaults);
                match insp {
                    Inspection::Contents(bytes) => {
                        if let Some(parent) = resolved.parent()
                            && !parent.as_os_str().is_empty()
                        {
                            std::fs::create_dir_all(parent)?;
                        }
                        std::fs::write(&resolved, &bytes)
                            .with_context(|| format!("writing {}", resolved.display()))?;
                        Ok(WorkerResp::Cat(CatResponse {
                            found: true,
                            content: Vec::new(),
                            error: String::new(),
                            path: resolved.display().to_string(),
                            bytes_written: bytes.len() as u64,
                        }))
                    }
                    Inspection::NotFound(msg) | Inspection::Failed(msg) => {
                        Ok(WorkerResp::Cat(CatResponse {
                            found: false,
                            content: Vec::new(),
                            error: msg,
                            path: String::new(),
                            bytes_written: 0,
                        }))
                    }
                }
            } else {
                match insp {
                    Inspection::Contents(bytes) => Ok(WorkerResp::Cat(CatResponse {
                        found: true,
                        bytes_written: bytes.len() as u64,
                        content: bytes,
                        error: String::new(),
                        path: String::new(),
                    })),
                    Inspection::NotFound(msg) | Inspection::Failed(msg) => {
                        Ok(WorkerResp::Cat(CatResponse {
                            found: false,
                            content: Vec::new(),
                            error: msg,
                            path: String::new(),
                            bytes_written: 0,
                        }))
                    }
                }
            }
        }
        WorkerOp::Files(p) => {
            let val = if p.cluster.is_some() || p.step.is_some() || session.is_none() {
                let run = resolve_cluster_run(
                    p.cluster.as_deref(),
                    last_finished_dir,
                    defaults,
                    "Files",
                )?;
                let target_step = match p.step {
                    Some(st) => st,
                    None => run.node_run(&p.node)?.trace()?.last_step(),
                };
                let (mut machine, actual_step) =
                    run.seek_node(&defaults.home, &p.node, target_step)?;
                let insp = list_on_machine(&mut machine, actual_step, p.pid, &p.path)?;
                serde_json::to_string(&files_result_from_inspection(&p.path, insp)?)?
            } else {
                let s = require_session(session)?;
                serde_json::to_string(&s.files(&p.node, &p.path, p.pid)?)?
            };
            Ok(WorkerResp::Json(val))
        }
        WorkerOp::Screenshot(p) => {
            let resolved = resolve_path(PathBuf::from(p.path), defaults);
            let s = require_session(session)?;
            let res = s.screenshot(&p.node, &resolved, p.timestamp, p.show_input)?;
            Ok(WorkerResp::Json(serde_json::to_string(&res)?))
        }
        WorkerOp::ExportVideo(p) => {
            let resolved = resolve_path(PathBuf::from(p.path), defaults);
            let opts = crate::cluster::VideoExportOptions {
                fps: p.fps.unwrap_or(30),
                from_ms: p.from_ms,
                to_ms: p.to_ms,
                timestamp_overlay: p.timestamp,
                input_overlay: p.show_input,
            };
            let run = resolve_cluster_run(
                p.cluster.as_deref(),
                last_finished_dir,
                defaults,
                "ExportVideo",
            )?;
            let stats = run.export_video(&defaults.home, &p.node, &resolved, &opts)?;
            Ok(WorkerResp::Json(
                json!({
                    "path": resolved.display().to_string(),
                    "frames": stats.frames,
                    "width": stats.width,
                    "height": stats.height,
                    "fps": stats.fps,
                    "from_ns": stats.from_ns,
                    "to_ns": stats.to_ns,
                    "non_blank_frames": stats.non_blank_frames,
                })
                .to_string(),
            ))
        }
        WorkerOp::ExportFrames(p) => {
            let run = resolve_cluster_run(
                p.cluster.as_deref(),
                last_finished_dir,
                defaults,
                "ExportFrames",
            )?;
            let stats = run.export_frame_strip(
                &defaults.home,
                &p.node,
                p.fps.unwrap_or(crate::frame_strip::DEFAULT_STRIP_FPS),
                p.max_width
                    .unwrap_or(crate::frame_strip::DEFAULT_STRIP_MAX_WIDTH),
                p.show_input,
            )?;
            Ok(WorkerResp::Json(serde_json::to_string(&stats)?))
        }
        WorkerOp::ExportPcap(p) => {
            let resolved = resolve_path(PathBuf::from(p.path), defaults);
            if let Some(parent) = resolved.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            let run = resolve_cluster_run(
                p.cluster.as_deref(),
                last_finished_dir,
                defaults,
                "ExportPcap",
            )?;
            let file = std::fs::File::create(&resolved)
                .with_context(|| format!("creating {}", resolved.display()))?;
            let mut out = std::io::BufWriter::new(file);
            let stats = run.export_pcap(
                &defaults.home,
                &mut out,
                p.from_ms,
                p.to_ms,
                p.node.as_deref(),
            )?;
            Ok(WorkerResp::Json(
                json!({
                    "path": resolved.display().to_string(),
                    "packets": stats.packets,
                    "bytes": stats.bytes,
                    "from_ns": stats.from_ns,
                    "to_ns": stats.to_ns,
                })
                .to_string(),
            ))
        }
        WorkerOp::RunSpec(p) => {
            if session.is_some() {
                bail!(
                    "a cluster session is already active on this server; call Finish before calling RunSpec, or connect to a dedicated server"
                );
            }
            let resolved = resolve_path(PathBuf::from(p.path), defaults);
            let spec_file = parse_spec_file(&resolved)?;
            let spec_dir = resolved
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| defaults.workdir.clone());
            let spec_source = std::fs::read_to_string(&resolved)
                .with_context(|| format!("reading {}", resolved.display()))?;
            let take_kf = env_bool("REWIND_KEYFRAMES")
                .or(p.keyframes)
                .unwrap_or(true);
            let kf_mode = if take_kf {
                Keyframes::Take
            } else {
                Keyframes::Skip
            };
            let opts = ClusterRunOptions {
                seed: env_u64("REWIND_SEED").or(p.seed).unwrap_or(0),
                schedule: env_u64("REWIND_SCHEDULE").or(p.schedule).unwrap_or(0),
                fault_window_from_ns: env_u64("REWIND_FAULT_FROM_MS")
                    .map_or(0, |m| m.saturating_mul(1_000_000)),
                fault_window_until_ns: env_u64("REWIND_FAULT_UNTIL_MS")
                    .map_or(u64::MAX, |m| m.saturating_mul(1_000_000)),
                epoch: p.epoch,
                cpu: defaults.cpu,
                clock: defaults.clock,
                mem_mib_override: p.mem_mib,
                cores_override: p.cores,
                max_virtual_ms_override: p.max_virtual_ms,
                nemesis_enabled: env_bool("REWIND_NEMESIS")
                    .or(p.nemesis_enabled)
                    .unwrap_or(false),
                buggify_enabled: env_bool("REWIND_BUGGIFY")
                    .or(p.buggify)
                    .unwrap_or(false),
                jitter_ns: None,
                link_overrides: Vec::new(),
                keyframes: kf_mode,
                echo: p.echo,
                wall_timeout: p.wall_timeout_ms.map(Duration::from_millis),
                parent: None,
            };
            let prepared = prepare_cluster(
                &defaults.home,
                &defaults.guest,
                &spec_file,
                &spec_dir,
                &spec_source,
                &opts,
            )?;
            let run =
                ClusterRun::record(&defaults.home, &prepared, kf_mode, p.echo, opts.wall_timeout)?;
            let outcome = run.manifest.outcome.clone();
            *last_finished_dir = Some(run.dir);
            Ok(WorkerResp::Json(
                json!({
                    "id": run.manifest.id.as_str(),
                    "name": run.manifest.name,
                    "verdict": if run.manifest.verdict.passed() { "passed" } else { "failed" },
                    "trace_hash": run.manifest.trace_hash,
                    "outcome": outcome,
                })
                .to_string(),
            ))
        }
        WorkerOp::ListClusters => {
            let runs = ClusterRun::list(&defaults.home)?;
            let clusters: Vec<_> = runs.into_iter().map(|r| r.manifest).collect();
            Ok(WorkerResp::Json(json!({ "clusters": clusters }).to_string()))
        }
        WorkerOp::ShowCluster(p) => {
            let run = resolve_cluster_run(
                p.cluster.as_deref(),
                last_finished_dir,
                defaults,
                "ShowCluster",
            )?;
            Ok(WorkerResp::Json(serde_json::to_string(&run.manifest)?))
        }
        WorkerOp::RemoveClusters(p) => {
            if p.clusters.is_empty() {
                bail!("RemoveClusters requires at least one cluster id");
            }
            let removed = ClusterRun::remove_many(&defaults.home, &p.clusters)?;
            if let Some(last_dir) = last_finished_dir.as_deref()
                && removed
                    .iter()
                    .any(|id| defaults.home.clusters().join(id) == last_dir)
            {
                *last_finished_dir = None;
            }
            Ok(WorkerResp::RemoveClusters(RemoveClustersResponse {
                removed,
            }))
        }
        WorkerOp::PruneClusters(p) => {
            let older_than = match p.older_than_secs {
                Some(0) => bail!("older_than_secs must be greater than zero"),
                Some(secs) => Some(Duration::from_secs(secs)),
                None => None,
            };
            let keep = p
                .keep
                .map(|k| usize::try_from(k).context("keep overflows usize"))
                .transpose()?;
            let verdict = p
                .verdict
                .as_deref()
                .map(|v| match v.to_ascii_lowercase().as_str() {
                    "passed" => Ok(ClusterVerdictFilter::Passed),
                    "failed" => Ok(ClusterVerdictFilter::Failed),
                    "unfinished" => Ok(ClusterVerdictFilter::Unfinished),
                    other => bail!(
                        "unknown verdict filter {other:?} (expected passed, failed, or unfinished)"
                    ),
                })
                .transpose()?;
            let filter = ClusterPruneFilter {
                older_than,
                keep,
                name: p.name,
                verdict,
                invalid: p.invalid,
            };
            let report = prune_clusters(&defaults.home, &filter, p.dry_run)?;
            if !p.dry_run
                && let Some(last_dir) = last_finished_dir.as_deref()
                && report
                    .removed
                    .iter()
                    .any(|r| defaults.home.clusters().join(&r.id) == last_dir)
            {
                *last_finished_dir = None;
            }
            Ok(WorkerResp::Json(serde_json::to_string(&report)?))
        }
        WorkerOp::Replay(p) => {
            let compare = match p.machine.as_deref().unwrap_or("every") {
                "every" => CompareMachine::Every,
                "last" => CompareMachine::Last,
                "none" | "never" => CompareMachine::Never,
                other => {
                    bail!("unknown machine check mode {other:?} (expected every, last, or none)")
                }
            };
            let run = resolve_cluster_run(
                p.cluster.as_deref(),
                last_finished_dir,
                defaults,
                "Replay",
            )?;
            let replayed = run.replay(&defaults.home, compare)?;
            Ok(WorkerResp::Json(
                json!({
                    "cluster": run.manifest.id.as_str(),
                    "identical": replayed.identical,
                    "total_events": replayed.total_events,
                    "net_events": replayed.net_events,
                    "keyframes_compared": replayed.keyframes_compared,
                    "node_diffs": replayed.node_diffs,
                    "net_diff": replayed.net_diff,
                    "machine_diff": replayed.machine_diff,
                })
                .to_string(),
            ))
        }
        WorkerOp::Fork(p) => {
            let kf_mode = if p.keyframes.unwrap_or(true) {
                Keyframes::Take
            } else {
                Keyframes::Skip
            };
            let parent = resolve_cluster_run(
                p.cluster.as_deref(),
                last_finished_dir,
                defaults,
                "Fork",
            )?;
            let forked = parent.fork(
                &defaults.home,
                p.at_ms,
                p.schedule,
                p.seed,
                kf_mode,
                p.echo,
            )?;
            let outcome = forked.manifest.outcome.clone();
            Ok(WorkerResp::Json(
                json!({
                    "id": forked.manifest.id.as_str(),
                    "name": forked.manifest.name,
                    "verdict": if forked.manifest.verdict.passed() { "passed" } else { "failed" },
                    "trace_hash": forked.manifest.trace_hash,
                    "outcome": outcome,
                    "parent": forked.manifest.parent,
                })
                .to_string(),
            ))
        }
        WorkerOp::Snapshot(p) => {
            let s = require_session(session)?;
            let (snapshot, cluster_ns, cluster_step) = s.snapshot(p.name)?;
            Ok(WorkerResp::Snapshot(SnapshotResponse {
                snapshot,
                cluster_ns,
                cluster_step,
            }))
        }
        WorkerOp::SaveSnapshot(p) => {
            let resolved = resolve_path(PathBuf::from(p.path), defaults);
            let s = require_session(session)?;
            let (snapshot, cluster_ns, cluster_step) = s.save_snapshot(p.name, &resolved)?;
            Ok(WorkerResp::SaveSnapshot(SaveSnapshotResponse {
                snapshot,
                path: resolved.display().to_string(),
                cluster_ns,
                cluster_step,
            }))
        }
        WorkerOp::Restore(p) => {
            let s = require_session(session)?;
            let (cluster_ns, cluster_step) = s.restore(&p.snapshot)?;
            Ok(WorkerResp::Snapshot(SnapshotResponse {
                snapshot: p.snapshot,
                cluster_ns,
                cluster_step,
            }))
        }
        WorkerOp::Checkpoint(p) => {
            let s = require_session(session)?;
            let (checkpoint, cluster_ns, cluster_step) = s.checkpoint(p.name)?;
            Ok(WorkerResp::Checkpoint(CheckpointResponse {
                checkpoint,
                cluster_ns,
                cluster_step,
            }))
        }
        WorkerOp::Rewind(p) => {
            let branch: Option<BranchConfig> = match p.branch_json {
                Some(ref raw) if !raw.trim().is_empty() => {
                    Some(serde_json::from_str(raw).context("invalid branch_json for Rewind")?)
                }
                _ => None,
            };
            let s = require_session(session)?;
            let (cluster_ns, cluster_step, pages_rewritten) =
                s.rewind(&p.checkpoint, branch.as_ref())?;
            Ok(WorkerResp::Rewind(RewindResponse {
                checkpoint: p.checkpoint,
                cluster_ns,
                cluster_step,
                pages_rewritten: pages_rewritten as u64,
            }))
        }
        WorkerOp::Explore(p) => {
            let params: ExploreParams = serde_json::from_str(&p.params_json)
                .context("invalid params_json for Explore")?;
            let (spec_file, spec_dir, spec_source) = if let Some(spec_path) = params.spec_path {
                let resolved = resolve_path(spec_path, defaults);
                let spec_file = parse_spec_file(&resolved)?;
                let spec_dir = resolved
                    .parent()
                    .filter(|d| !d.as_os_str().is_empty())
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| defaults.workdir.clone());
                let spec_source = std::fs::read_to_string(&resolved)
                    .with_context(|| format!("reading {}", resolved.display()))?;
                (spec_file, spec_dir, spec_source)
            } else {
                if params.nodes.is_empty() {
                    bail!("Explore requires either `spec_path` or at least one inline node");
                }
                let mut network = params.network;
                network.links.extend(params.links);
                let spec = ClusterSpecFile {
                    name: params.name,
                    mem_mib: params.mem_mib,
                    cores: params.cores,
                    stop_when: params.stop_when,
                    max_virtual_ms: params.max_virtual_ms,
                    slice_us: params.slice_us,
                    packages: params.packages,
                    network,
                    faults: params.faults,
                    nemesis: params.nemesis,
                    nodes: params.nodes.into_iter().map(node_start_to_spec).collect(),
                };
                let src = serde_json::to_string(&spec)?;
                (spec, defaults.workdir.clone(), src)
            };
            let default_jobs = crate::explore::default_explore_jobs(spec_file.nodes.len());
            let jobs = params.jobs.unwrap_or(default_jobs).max(1);
            let jitter_ns = params
                .jitter_us
                .map(|u| u.saturating_mul(1_000))
                .or_else(|| params.jitter_ms.map(|m| m.saturating_mul(1_000_000)));
            let sancov_filter = crate::explore::SancovFilter::from_scope_and_nodes(
                params.sancov.as_deref(),
                params.sancov_nodes,
            )?;
            let opts = ExploreSpecOptions {
                mode: params.mode,
                warm_ms: params.warm_ms,
                warm_until_signal: params.warm_until_signal,
                quiesce_ms: params.quiesce_ms,
                warm_cache: params.warm_cache,
                branches: params.branches.max(1),
                time_budget: params.time_budget_ms.map(Duration::from_millis),
                sample_ms: params.sample_ms,
                edge_buckets: params.edge_buckets,
                sancov_filter,
                seed: params.seed,
                jobs,
                epoch: params.epoch,
                cpu: defaults.cpu,
                clock: defaults.clock,
                mem_mib_override: params.mem_mib,
                cores_override: params.cores,
                max_virtual_ms_override: params.max_virtual_ms,
                nemesis_enabled: params.nemesis_enabled,
                buggify_enabled: params.buggify,
                jitter_ns,
                link_overrides: params.link_overrides,
                disk_faults: params.disk_faults.filter(DiskFaultConfig::is_active),
                run_all: params.all,
                max_failure_groups: params.max_failure_groups,
                abort_on_systematic_failure: params.abort_on_systematic_failure,
                record_failure: params.record_failure,
                minimize: params.minimize,
                minimize_out: params.minimize_out.map(|p| resolve_path(p, defaults)),
                wall_timeout: params.wall_timeout_ms.map(Duration::from_millis),
                sites_from: params
                    .sites_from
                    .into_iter()
                    .map(|p| resolve_path(p, defaults))
                    .collect(),
            };
            let report = explore_cluster_spec(
                &defaults.home,
                &defaults.guest,
                &spec_file,
                &spec_dir,
                &spec_source,
                &opts,
                |_| {},
            )?;
            Ok(WorkerResp::Json(serde_json::to_string(&report)?))
        }
        WorkerOp::Finish(p) => {
            let verdict_override = match p.verdict.as_deref() {
                Some("passed" | "pass") => Some(true),
                Some("failed" | "fail") => Some(false),
                Some(other) => {
                    bail!("unknown verdict {other:?} (expected \"passed\" or \"failed\")")
                }
                None => None,
            };
            let s = require_session(session)?;
            let run = s.finish(verdict_override, p.reason)?;
            let outcome = run.manifest.outcome.clone();
            *last_finished_dir = Some(run.dir);
            *session = None;
            Ok(WorkerResp::Json(
                json!({
                    "id": run.manifest.id.as_str(),
                    "name": run.manifest.name,
                    "verdict": if run.manifest.verdict.passed() { "passed" } else { "failed" },
                    "trace_hash": run.manifest.trace_hash,
                    "outcome": outcome,
                })
                .to_string(),
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// Tonic gRPC Service Implementation
// ---------------------------------------------------------------------------

struct ClusterGrpcService {
    defaults: ServeDefaults,
    worker_tx: std_mpsc::Sender<WorkerTask>,
    inspections: Arc<InspectionRegistry>,
    shutdown: Arc<watch::Sender<bool>>,
}

impl ClusterGrpcService {
    async fn call_worker(&self, op: WorkerOp) -> std::result::Result<WorkerResp, Status> {
        let (tx, rx) = oneshot::channel();
        self.worker_tx
            .send(WorkerTask { op, reply: tx })
            .map_err(|_| Status::unavailable("cluster session worker has exited"))?;
        let res = rx
            .await
            .map_err(|_| Status::internal("cluster session worker dropped reply"))?;
        res.map_err(|e| Status::failed_precondition(format!("{e:#}")))
    }

    async fn call_json(&self, op: WorkerOp) -> std::result::Result<Response<JsonResponse>, Status> {
        match self.call_worker(op).await? {
            WorkerResp::Json(json) => Ok(Response::new(JsonResponse { json })),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn call_time(
        &self,
        op: WorkerOp,
    ) -> std::result::Result<Response<ClusterTimeResponse>, Status> {
        match self.call_worker(op).await? {
            WorkerResp::ClusterTime(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }
}

type TunnelStream = Pin<Box<dyn Stream<Item = std::result::Result<TunnelChunk, Status>> + Send>>;

#[tonic::async_trait]
impl ClusterService for ClusterGrpcService {
    type TunnelStream = TunnelStream;

    async fn ping(
        &self,
        _req: Request<PingRequest>,
    ) -> std::result::Result<Response<PingResponse>, Status> {
        Ok(Response::new(PingResponse {
            ok: true,
            version: crate::VERSION.to_string(),
        }))
    }

    async fn shutdown(
        &self,
        _req: Request<ShutdownRequest>,
    ) -> std::result::Result<Response<ShutdownResponse>, Status> {
        let _ = self.call_worker(WorkerOp::Shutdown).await;
        self.inspections.stop_all();
        let _ = self.shutdown.send(true);
        Ok(Response::new(ShutdownResponse { ok: true }))
    }

    async fn start(
        &self,
        req: Request<StartRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::Start(req.into_inner())).await
    }

    async fn start_from_snapshot(
        &self,
        req: Request<StartFromSnapshotRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::StartFromSnapshot(req.into_inner()))
            .await
    }

    async fn status(
        &self,
        _req: Request<Empty>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::Status).await
    }

    async fn advance(
        &self,
        req: Request<AdvanceRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::Advance(req.into_inner())).await
    }

    async fn wait_signal(
        &self,
        req: Request<WaitSignalRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::WaitSignal(req.into_inner())).await
    }

    async fn wait_probe(
        &self,
        req: Request<WaitProbeRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::WaitProbe(req.into_inner())).await
    }

    async fn release(
        &self,
        req: Request<ReleaseRequest>,
    ) -> std::result::Result<Response<ReleaseResponse>, Status> {
        match self.call_worker(WorkerOp::Release(req.into_inner())).await? {
            WorkerResp::Release(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn signals(
        &self,
        req: Request<SignalsRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::Signals(req.into_inner())).await
    }

    async fn wait_exit(
        &self,
        req: Request<WaitExitRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::WaitExit(req.into_inner())).await
    }

    async fn finish(
        &self,
        req: Request<FinishRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::Finish(req.into_inner())).await
    }

    async fn partition(
        &self,
        req: Request<PartitionRequest>,
    ) -> std::result::Result<Response<PartitionResponse>, Status> {
        match self
            .call_worker(WorkerOp::Partition(req.into_inner()))
            .await?
        {
            WorkerResp::Partition(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn heal(
        &self,
        req: Request<HealRequest>,
    ) -> std::result::Result<Response<ClusterTimeResponse>, Status> {
        self.call_time(WorkerOp::Heal(req.into_inner())).await
    }

    async fn set_link(
        &self,
        req: Request<SetLinkRequest>,
    ) -> std::result::Result<Response<ClusterTimeResponse>, Status> {
        self.call_time(WorkerOp::SetLink(req.into_inner())).await
    }

    async fn clog_link(
        &self,
        req: Request<ClogLinkRequest>,
    ) -> std::result::Result<Response<UntilResponse>, Status> {
        match self
            .call_worker(WorkerOp::ClogLink(req.into_inner()))
            .await?
        {
            WorkerResp::Until(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn unclog_link(
        &self,
        req: Request<UnclogLinkRequest>,
    ) -> std::result::Result<Response<ClusterTimeResponse>, Status> {
        self.call_time(WorkerOp::UnclogLink(req.into_inner())).await
    }

    async fn clog_node(
        &self,
        req: Request<ClogNodeRequest>,
    ) -> std::result::Result<Response<UntilResponse>, Status> {
        match self
            .call_worker(WorkerOp::ClogNode(req.into_inner()))
            .await?
        {
            WorkerResp::Until(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn unclog(
        &self,
        req: Request<OptionalNodeRequest>,
    ) -> std::result::Result<Response<ClusterTimeResponse>, Status> {
        self.call_time(WorkerOp::Unclog(req.into_inner())).await
    }

    async fn set_nemesis(
        &self,
        req: Request<ToggleRequest>,
    ) -> std::result::Result<Response<ToggleResponse>, Status> {
        match self
            .call_worker(WorkerOp::SetNemesis(req.into_inner()))
            .await?
        {
            WorkerResp::Toggle(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn set_buggify(
        &self,
        req: Request<ToggleRequest>,
    ) -> std::result::Result<Response<ToggleResponse>, Status> {
        match self
            .call_worker(WorkerOp::SetBuggify(req.into_inner()))
            .await?
        {
            WorkerResp::Toggle(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn probes(
        &self,
        req: Request<OptionalClusterRequest>,
    ) -> std::result::Result<Response<ProbesResponse>, Status> {
        match self.call_worker(WorkerOp::Probes(req.into_inner())).await? {
            WorkerResp::Probes(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn buggify_sites(
        &self,
        req: Request<OptionalClusterRequest>,
    ) -> std::result::Result<Response<BuggifySitesResponse>, Status> {
        match self
            .call_worker(WorkerOp::BuggifySites(req.into_inner()))
            .await?
        {
            WorkerResp::BuggifySites(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn net_events(
        &self,
        req: Request<NetEventsRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::NetEvents(req.into_inner())).await
    }

    async fn crash(
        &self,
        req: Request<NodeRequest>,
    ) -> std::result::Result<Response<BootCountResponse>, Status> {
        match self.call_worker(WorkerOp::Crash(req.into_inner())).await? {
            WorkerResp::BootCount(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn restart(
        &self,
        req: Request<NodeRequest>,
    ) -> std::result::Result<Response<BootCountResponse>, Status> {
        match self
            .call_worker(WorkerOp::Restart(req.into_inner()))
            .await?
        {
            WorkerResp::BootCount(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn pause(
        &self,
        req: Request<NodeRequest>,
    ) -> std::result::Result<Response<ClusterTimeResponse>, Status> {
        self.call_time(WorkerOp::Pause(req.into_inner())).await
    }

    async fn resume(
        &self,
        req: Request<NodeRequest>,
    ) -> std::result::Result<Response<ClusterTimeResponse>, Status> {
        self.call_time(WorkerOp::Resume(req.into_inner())).await
    }

    async fn step_clock(
        &self,
        req: Request<StepClockRequest>,
    ) -> std::result::Result<Response<ClusterTimeResponse>, Status> {
        self.call_time(WorkerOp::StepClock(req.into_inner())).await
    }

    async fn set_clock_drift(
        &self,
        req: Request<SetClockDriftRequest>,
    ) -> std::result::Result<Response<ClusterTimeResponse>, Status> {
        self.call_time(WorkerOp::SetClockDrift(req.into_inner()))
            .await
    }

    async fn disk_stats(
        &self,
        req: Request<NodeRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::DiskStats(req.into_inner())).await
    }

    async fn coverage(
        &self,
        req: Request<OptionalNodeRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::Coverage(req.into_inner())).await
    }

    async fn set_disk_faults(
        &self,
        req: Request<SetDiskFaultsRequest>,
    ) -> std::result::Result<Response<ClusterTimeResponse>, Status> {
        self.call_time(WorkerOp::SetDiskFaults(req.into_inner()))
            .await
    }

    async fn send_input(
        &self,
        req: Request<SendInputRequest>,
    ) -> std::result::Result<Response<ClusterTimeResponse>, Status> {
        self.call_time(WorkerOp::SendInput(req.into_inner())).await
    }

    async fn send_hid(
        &self,
        req: Request<SendHidRequest>,
    ) -> std::result::Result<Response<ClusterTimeResponse>, Status> {
        self.call_time(WorkerOp::SendHid(req.into_inner())).await
    }

    async fn logs(
        &self,
        req: Request<LogsRequest>,
    ) -> std::result::Result<Response<LogsResponse>, Status> {
        match self.call_worker(WorkerOp::Logs(req.into_inner())).await? {
            WorkerResp::Logs(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn ps(
        &self,
        req: Request<PsRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::Ps(req.into_inner())).await
    }

    async fn events(
        &self,
        req: Request<EventsRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::Events(req.into_inner())).await
    }

    async fn cat(
        &self,
        req: Request<CatRequest>,
    ) -> std::result::Result<Response<CatResponse>, Status> {
        match self.call_worker(WorkerOp::Cat(req.into_inner())).await? {
            WorkerResp::Cat(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn files(
        &self,
        req: Request<FilesRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::Files(req.into_inner())).await
    }

    async fn screenshot(
        &self,
        req: Request<ScreenshotRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::Screenshot(req.into_inner())).await
    }

    async fn snapshot(
        &self,
        req: Request<SnapshotRequest>,
    ) -> std::result::Result<Response<SnapshotResponse>, Status> {
        match self
            .call_worker(WorkerOp::Snapshot(req.into_inner()))
            .await?
        {
            WorkerResp::Snapshot(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn save_snapshot(
        &self,
        req: Request<SaveSnapshotRequest>,
    ) -> std::result::Result<Response<SaveSnapshotResponse>, Status> {
        match self
            .call_worker(WorkerOp::SaveSnapshot(req.into_inner()))
            .await?
        {
            WorkerResp::SaveSnapshot(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn restore(
        &self,
        req: Request<RestoreRequest>,
    ) -> std::result::Result<Response<SnapshotResponse>, Status> {
        match self
            .call_worker(WorkerOp::Restore(req.into_inner()))
            .await?
        {
            WorkerResp::Snapshot(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn checkpoint(
        &self,
        req: Request<CheckpointRequest>,
    ) -> std::result::Result<Response<CheckpointResponse>, Status> {
        match self
            .call_worker(WorkerOp::Checkpoint(req.into_inner()))
            .await?
        {
            WorkerResp::Checkpoint(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn rewind(
        &self,
        req: Request<RewindRequest>,
    ) -> std::result::Result<Response<RewindResponse>, Status> {
        match self.call_worker(WorkerOp::Rewind(req.into_inner())).await? {
            WorkerResp::Rewind(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn run_spec(
        &self,
        req: Request<RunSpecRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::RunSpec(req.into_inner())).await
    }

    async fn explore(
        &self,
        req: Request<ExploreRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::Explore(req.into_inner())).await
    }

    async fn list_clusters(
        &self,
        _req: Request<Empty>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::ListClusters).await
    }

    async fn show_cluster(
        &self,
        req: Request<OptionalClusterRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::ShowCluster(req.into_inner()))
            .await
    }

    async fn remove_clusters(
        &self,
        req: Request<RemoveClustersRequest>,
    ) -> std::result::Result<Response<RemoveClustersResponse>, Status> {
        match self
            .call_worker(WorkerOp::RemoveClusters(req.into_inner()))
            .await?
        {
            WorkerResp::RemoveClusters(r) => Ok(Response::new(r)),
            _ => Err(Status::internal("unexpected worker response variant")),
        }
    }

    async fn prune_clusters(
        &self,
        req: Request<PruneClustersRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::PruneClusters(req.into_inner()))
            .await
    }

    async fn replay(
        &self,
        req: Request<ReplayRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::Replay(req.into_inner())).await
    }

    async fn fork(
        &self,
        req: Request<ForkRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::Fork(req.into_inner())).await
    }

    async fn export_pcap(
        &self,
        req: Request<ExportPcapRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::ExportPcap(req.into_inner())).await
    }

    async fn export_video(
        &self,
        req: Request<ExportVideoRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::ExportVideo(req.into_inner()))
            .await
    }

    async fn export_frames(
        &self,
        req: Request<ExportFramesRequest>,
    ) -> std::result::Result<Response<JsonResponse>, Status> {
        self.call_json(WorkerOp::ExportFrames(req.into_inner()))
            .await
    }

    async fn open_inspection(
        &self,
        req: Request<OpenInspectionRequest>,
    ) -> std::result::Result<Response<OpenInspectionResponse>, Status> {
        let p = req.into_inner();
        let last_finished_dir = match self.call_worker(WorkerOp::LastFinishedDir).await? {
            WorkerResp::LastFinishedDir(d) => d,
            _ => None,
        };
        let bind_ip: IpAddr = match p.bind.as_deref() {
            Some(s) if !s.is_empty() => s
                .parse()
                .map_err(|e| Status::invalid_argument(format!("invalid bind IP {s:?}: {e}")))?,
            _ => IpAddr::V4(Ipv4Addr::LOCALHOST),
        };
        let mut specs = Vec::with_capacity(p.forwards.len());
        for f in p.forwards {
            let guest_port = u16::try_from(f.guest_port)
                .ok()
                .filter(|&gp| gp > 0)
                .ok_or_else(|| {
                    Status::invalid_argument(format!("invalid guest_port {}", f.guest_port))
                })?;
            let host_port = u16::try_from(f.host_port).map_err(|_| {
                Status::invalid_argument(format!("invalid host_port {}", f.host_port))
            })?;
            specs.push(ForwardSpec {
                node: f.node,
                guest_port,
                host_port,
            });
        }

        let defaults = self.defaults.clone();
        let at_ms = p.at_ms;
        let cluster_query = p.cluster;

        let (incoming_tx, incoming_rx) = std_mpsc::channel::<IncomingChannel>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<crate::forward::ForwardReady>>();

        // Prepare and run the forked cluster on the SAME OS thread so
        // thread-affine hypervisor handles (such as macOS HVF vCPUs) never
        // migrate across threads.
        let thread = std::thread::Builder::new()
            .name(format!("rewind-inspect-{}", at_ms))
            .spawn(move || {
                let prepared = (|| -> Result<_> {
                    let run = resolve_cluster_run(
                        cluster_query.as_deref(),
                        &last_finished_dir,
                        &defaults,
                        "OpenInspection",
                    )?;
                    run.prepare_forward(
                        &defaults.home,
                        at_ms,
                        Some(incoming_rx),
                        bind_ip,
                        &specs,
                    )
                })();
                match prepared {
                    Ok((mut cluster, mut bridge, ready)) => {
                        let cluster_id = ready.cluster.clone();
                        if ready_tx.send(Ok(ready)).is_err() {
                            return;
                        }
                        if let Err(err) = run_forward_loop(&mut cluster, &mut bridge, stop_bg) {
                            eprintln!("rewind inspection {cluster_id} loop error: {err:#}");
                        }
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                    }
                }
            })
            .map_err(|e| Status::internal(format!("spawning inspection thread: {e}")))?;

        let ready = match ready_rx.await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(Status::failed_precondition(format!("{e:#}")));
            }
            Err(_) => {
                let _ = thread.join();
                return Err(Status::internal("inspection thread exited before ready"));
            }
        };

        let id = self.inspections.insert(InspectionHandle {
            nodes: ready.nodes.clone(),
            incoming_tx,
            stop,
            thread: Some(thread),
        });

        let forwards = ready
            .forwards
            .into_iter()
            .map(|f| BoundForwardMsg {
                node: f.node,
                guest_ip: f.guest_ip,
                guest_port: u32::from(f.guest_port),
                host: f.host,
                host_port: u32::from(f.host_port),
                url: f.url,
            })
            .collect();

        Ok(Response::new(OpenInspectionResponse {
            id,
            cluster: ready.cluster,
            at_ms: ready.at_ms,
            read_only_fork: ready.read_only_fork,
            nodes: ready.nodes,
            forwards,
        }))
    }

    async fn close_inspection(
        &self,
        req: Request<CloseInspectionRequest>,
    ) -> std::result::Result<Response<CloseInspectionResponse>, Status> {
        let id = req.into_inner().id;
        let registry = Arc::clone(&self.inspections);
        let stopped = tokio::task::spawn_blocking(move || registry.stop(id))
            .await
            .map_err(|e| Status::internal(format!("close inspection panicked: {e}")))?;
        Ok(Response::new(CloseInspectionResponse { id, stopped }))
    }

    async fn tunnel(
        &self,
        req: Request<Streaming<TunnelChunk>>,
    ) -> std::result::Result<Response<Self::TunnelStream>, Status> {
        let mut inbound = req.into_inner();
        let first = inbound
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("Tunnel stream closed before TunnelOpen"))?;
        let open = first
            .open
            .ok_or_else(|| Status::invalid_argument("first TunnelChunk must set `open`"))?;
        let guest_port = u16::try_from(open.guest_port)
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| {
                Status::invalid_argument(format!("invalid guest_port {}", open.guest_port))
            })?;

        let (h2g_tx, h2g_rx) = std_mpsc::channel::<ChannelMsg>();
        let (g2h_tx, mut g2h_rx) = tokio_mpsc::unbounded_channel::<ChannelMsg>();

        self.inspections.attach_channel(
            open.inspection_id,
            &open.node,
            guest_port,
            h2g_rx,
            g2h_tx,
        )?;

        if !first.data.is_empty() {
            let _ = h2g_tx.send(ChannelMsg::Data(first.data));
        }
        if first.eof {
            let _ = h2g_tx.send(ChannelMsg::Eof);
        }

        // Pump remaining client -> guest chunks on a background task.
        tokio::spawn(async move {
            while let Ok(Some(chunk)) = inbound.message().await {
                if !chunk.data.is_empty() && h2g_tx.send(ChannelMsg::Data(chunk.data)).is_err() {
                    break;
                }
                if chunk.eof {
                    let _ = h2g_tx.send(ChannelMsg::Eof);
                    break;
                }
            }
            let _ = h2g_tx.send(ChannelMsg::Eof);
        });

        // Stream guest -> client chunks back over HTTP/2 gRPC.
        let (out_tx, out_rx) = tokio_mpsc::channel::<std::result::Result<TunnelChunk, Status>>(64);
        tokio::spawn(async move {
            while let Some(msg) = g2h_rx.recv().await {
                match msg {
                    ChannelMsg::Data(data) => {
                        if out_tx
                            .send(Ok(TunnelChunk {
                                open: None,
                                data,
                                eof: false,
                            }))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    ChannelMsg::Eof => {
                        let _ = out_tx
                            .send(Ok(TunnelChunk {
                                open: None,
                                data: Vec::new(),
                                eof: true,
                            }))
                            .await;
                        break;
                    }
                }
            }
        });

        let stream = tokio_stream::wrappers::ReceiverStream::new(out_rx);
        Ok(Response::new(Box::pin(stream)))
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn require_session(session: &mut Option<ClusterSession>) -> Result<&mut ClusterSession> {
    session
        .as_mut()
        .context("no active cluster session; call Start first")
}

fn resolve_path(path: PathBuf, defaults: &ServeDefaults) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        defaults.workdir.join(path)
    }
}

fn resolve_cluster_run(
    cluster: Option<&str>,
    last_finished_dir: &Option<PathBuf>,
    defaults: &ServeDefaults,
    method: &str,
) -> Result<ClusterRun> {
    if let Some(q) = cluster {
        ClusterRun::find(&defaults.home, q)
    } else {
        let dir = last_finished_dir
            .as_deref()
            .with_context(|| format!("call Finish() or pass `cluster` before {method}()"))?;
        ClusterRun::open(dir)
    }
}

fn net_event_ns(ev: &NetEvent) -> u64 {
    match ev {
        NetEvent::Tx { ns, .. }
        | NetEvent::Deliver { ns, .. }
        | NetEvent::Drop { ns, .. }
        | NetEvent::Duplicate { ns, .. }
        | NetEvent::Partition { ns, .. }
        | NetEvent::Heal { ns }
        | NetEvent::NodeCrash { ns, .. }
        | NetEvent::NodeRestart { ns, .. }
        | NetEvent::LinkUpdated { ns, .. }
        | NetEvent::Clog { ns, .. }
        | NetEvent::Unclog { ns, .. }
        | NetEvent::NodePause { ns, .. }
        | NetEvent::NodeResume { ns, .. }
        | NetEvent::ClockStep { ns, .. }
        | NetEvent::ClockDrift { ns, .. }
        | NetEvent::NemesisToggled { ns, .. }
        | NetEvent::BuggifyToggled { ns, .. }
        | NetEvent::DiskPowerLoss { ns, .. } => *ns,
    }
}

fn net_event_involves(ev: &NetEvent, node: usize) -> bool {
    match ev {
        NetEvent::Tx { src, .. } => *src == node,
        NetEvent::Deliver { src, dst, .. }
        | NetEvent::Drop { src, dst, .. }
        | NetEvent::Duplicate { src, dst, .. } => *src == node || *dst == node,
        NetEvent::LinkUpdated { from, to, .. } => *from == node || *to == node,
        NetEvent::Clog { from, to, .. } | NetEvent::Unclog { from, to, .. } => {
            from.is_none_or(|f| f == node) || to.is_some_and(|t| t == node)
        }
        NetEvent::NodeCrash { node: n, .. }
        | NetEvent::NodeRestart { node: n, .. }
        | NetEvent::NodePause { node: n, .. }
        | NetEvent::NodeResume { node: n, .. }
        | NetEvent::ClockStep { node: n, .. }
        | NetEvent::ClockDrift { node: n, .. }
        | NetEvent::DiskPowerLoss { node: n, .. } => *n == node,
        NetEvent::Partition { .. }
        | NetEvent::Heal { .. }
        | NetEvent::NemesisToggled { .. }
        | NetEvent::BuggifyToggled { .. } => true,
    }
}

fn filter_net_events(
    events: &[NetEvent],
    node_names: &[String],
    node: Option<&str>,
    faults: bool,
    drops: bool,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
) -> Result<Vec<NetEvent>> {
    let filter_node = match node {
        Some(name) => {
            let idx = node_names.iter().position(|n| n == name).with_context(|| {
                format!("unknown node {name:?} (nodes: {})", node_names.join(", "))
            })?;
            Some(idx)
        }
        None => None,
    };
    let from_ns = from_ms.map_or(0, |ms| ms.saturating_mul(1_000_000));
    let to_ns = to_ms.map_or(u64::MAX, |ms| ms.saturating_mul(1_000_000));
    Ok(events
        .iter()
        .filter(|ev| {
            let ns = net_event_ns(ev);
            if ns < from_ns || ns > to_ns {
                return false;
            }
            if drops && !matches!(ev, NetEvent::Drop { .. }) {
                return false;
            }
            if faults && matches!(ev, NetEvent::Tx { .. } | NetEvent::Deliver { .. }) {
                return false;
            }
            if let Some(target) = filter_node
                && !net_event_involves(ev, target)
            {
                return false;
            }
            true
        })
        .cloned()
        .collect())
}

fn processes_json(trace: &rewind_trace::Trace, step: Option<u64>, all: bool) -> Value {
    let at = step.unwrap_or_else(|| trace.last_step());
    let processes: Vec<Value> = trace
        .processes()
        .into_iter()
        .filter(|p| p.alive_at(at))
        .filter(|p| {
            all || (p.pid != rewind_trace::KTHREADD_PID && p.parent != rewind_trace::KTHREADD_PID)
        })
        .map(|p| p.as_of(at))
        .map(|p| {
            let threads: Vec<u32> = p
                .threads
                .iter()
                .filter(|(_, start, end)| *start <= at && end.is_none_or(|e| at < e))
                .map(|(tid, _, _)| *tid)
                .collect();
            json!({
                "pid": p.pid,
                "parent": p.parent,
                "argv": p.argv,
                "execd": p.execd,
                "threads": threads,
            })
        })
        .collect();
    json!({ "step": at, "processes": processes })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[tokio::test]
    async fn owned_unix_socket_enforces_mode_lock_and_preserves_regular_files() {
        let dir = PathBuf::from(format!("/tmp/rwd-sock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        // Group- or world-writable directories must be rejected BEFORE binding.
        let shared_dir = dir.join("shared");
        std::fs::create_dir(&shared_dir).unwrap();
        std::fs::set_permissions(&shared_dir, std::fs::Permissions::from_mode(0o770)).unwrap();
        let shared_sock = shared_dir.join("rewind.sock");
        let err = OwnedUnixSocket::bind(shared_sock.clone(), None).unwrap_err();
        assert!(
            err.to_string().contains("group- or world-writable"),
            "expected shared-dir rejection, got: {err:#}"
        );
        assert!(!shared_sock.exists(), "rejected bind must not publish socket");

        // Regular files must never be unlinked.
        let regular = dir.join("important.txt");
        std::fs::write(&regular, "keep me").unwrap();
        let err = OwnedUnixSocket::bind(regular.clone(), None).unwrap_err();
        assert!(
            err.to_string().contains("non-socket"),
            "unexpected error: {err:#}"
        );
        assert_eq!(std::fs::read_to_string(&regular).unwrap(), "keep me");

        // Overlong socket paths (> MAX_SUN_PATH_LEN) must be rejected before binding.
        let too_long = dir.join(format!("{}.sock", "a".repeat(120)));
        let err = OwnedUnixSocket::bind(too_long, None).unwrap_err();
        assert!(
            err.to_string().contains("too long"),
            "expected too-long error, got: {err:#}"
        );

        // Binding sets mode 0600 and prevents a concurrent second bind.
        let sock = dir.join("rewind.sock");
        {
            let (_listener, _owned) = OwnedUnixSocket::bind(sock.clone(), None).unwrap();
            let mode = std::fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            // Second concurrent bind must fail without unlinking the first socket.
            let second = OwnedUnixSocket::bind(sock.clone(), None);
            assert!(second.is_err());
            assert!(sock.exists());
        }
        assert!(!sock.exists(), "socket should be unlinked on drop");

        // Ephemeral sockets allocate an exclusive 0700 dir and clean it up on drop.
        let eph_dir;
        {
            let (eph_sock, _listener, _owned) =
                OwnedUnixSocket::bind_ephemeral_in(Path::new("/tmp")).unwrap();
            assert!(eph_sock.exists());
            eph_dir = eph_sock.parent().unwrap().to_path_buf();
            let dir_mode = std::fs::symlink_metadata(&eph_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
        }
        assert!(!eph_dir.exists(), "ephemeral socket dir + lock should be removed");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
