//! Protocol-agnostic host-to-guest TCP bridging into an ephemeral, read-only
//! in-memory fork of any recorded Rewind cluster.
//!
//! Supports two complementary attachment modes on the exact same forked VM:
//! 1. **Zero-port in-process streams (`BridgeStream::Channel`)**:
//!    Fed directly by the `ClusterService.Tunnel` gRPC bidirectional stream so
//!    SDK callers can open raw full-duplex async streams to any `(node, port)`
//!    without binding any local TCP port.
//! 2. **Optional loopback TCP port forwards (`-L` / `--forward`)**:
//!    For external CLI tools (`ssh -p 2222`, `psql`, `chrome://inspect`, `curl`).
//!
//! The original recorded cluster on disk is never modified.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rewind_vmm::cluster::{Cluster, ClusterObserver, ClusterStop};
use rewind_vmm::control::{
    TCP_ACK, TCP_FIN, TCP_MSS, TCP_PSH, TCP_RST, TCP_SYN, build_tcp_frame,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc as tokio_mpsc;

const FIRST_EPHEMERAL_PORT: u16 = 40_000;
const LAST_EPHEMERAL_PORT: u16 = 64_999;
const HOST_RCV_WINDOW: u16 = 65_535;
const RETRANSMIT_NS: u64 = 200_000_000;
const SYN_MAX_RETRIES: u32 = 8;
const ACTIVE_SLICE_NS: u64 = 2_000_000;
const IDLE_SLICE_NS: u64 = 5_000_000;
const ACTIVE_WINDOW_MS: u64 = 150;
const MAX_RX_REORDER_SEGMENTS: usize = 256;

/// One requested host-to-guest TCP port forward.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardSpec {
    pub node: String,
    pub guest_port: u16,
    /// Host TCP port to listen on (`0` = let the OS choose a free port).
    #[serde(default)]
    pub host_port: u16,
}

impl ForwardSpec {
    /// Parses `<node>:<guest_port>`, `<node>:<guest_port>=<host_port>`, or
    /// SSH `-L` style `<host_port>:<node>:<guest_port>`.
    pub fn parse(raw: &str) -> Result<ForwardSpec> {
        let s = raw.trim();
        if let Some((lhs, hp_str)) = s.split_once('=') {
            let (node, gp_str) = lhs.split_once(':').with_context(|| {
                format!("invalid forward spec {raw:?} (expected node:guest_port[=host_port])")
            })?;
            let guest_port: u16 = gp_str
                .parse()
                .with_context(|| format!("invalid guest port in {raw:?}"))?;
            let host_port: u16 = hp_str
                .parse()
                .with_context(|| format!("invalid host port in {raw:?}"))?;
            if node.is_empty() || guest_port == 0 {
                bail!("invalid forward spec {raw:?}");
            }
            return Ok(ForwardSpec {
                node: node.to_string(),
                guest_port,
                host_port,
            });
        }
        let parts: Vec<&str> = s.split(':').collect();
        match parts.as_slice() {
            [node, gp_str] => {
                let guest_port: u16 = gp_str
                    .parse()
                    .with_context(|| format!("invalid guest port in {raw:?}"))?;
                if node.is_empty() || guest_port == 0 {
                    bail!("invalid forward spec {raw:?}");
                }
                Ok(ForwardSpec {
                    node: (*node).to_string(),
                    guest_port,
                    host_port: 0,
                })
            }
            [hp_str, node, gp_str] => {
                let host_port: u16 = hp_str
                    .parse()
                    .with_context(|| format!("invalid host port in {raw:?}"))?;
                let guest_port: u16 = gp_str
                    .parse()
                    .with_context(|| format!("invalid guest port in {raw:?}"))?;
                if node.is_empty() || guest_port == 0 {
                    bail!("invalid forward spec {raw:?}");
                }
                Ok(ForwardSpec {
                    node: (*node).to_string(),
                    guest_port,
                    host_port,
                })
            }
            _ => bail!(
                "invalid forward spec {raw:?} (expected node:guest_port[=host_port] or host_port:node:guest_port)"
            ),
        }
    }
}

/// Static address metadata for one node inside the forked cluster.
#[derive(Clone, Debug)]
pub struct ClusterNodeTarget {
    pub name: String,
    pub node_idx: usize,
    pub guest_ip: [u8; 4],
    pub guest_mac: [u8; 6],
}

/// Resolved target inside a cluster for one `ForwardSpec`.
#[derive(Clone, Debug)]
pub struct ResolvedForwardTarget {
    pub node: String,
    pub node_idx: usize,
    pub guest_ip: [u8; 4],
    pub guest_mac: [u8; 6],
    pub guest_port: u16,
    pub host_port: u16,
}

/// One bound host TCP listener ready to accept external clients.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundForward {
    pub node: String,
    pub guest_ip: String,
    pub guest_port: u16,
    pub host: String,
    pub host_port: u16,
    pub url: String,
}

/// Ready announcement emitted once the read-only fork is restored and its
/// stream endpoint and/or TCP listeners are bound.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardReady {
    pub cluster: String,
    pub at_ms: u64,
    pub read_only_fork: bool,
    pub nodes: Vec<String>,
    pub forwards: Vec<BoundForward>,
}

/// One byte chunk or EOF marker traveling over an in-process gRPC tunnel channel.
#[derive(Debug)]
pub enum ChannelMsg {
    Data(Vec<u8>),
    Eof,
}

/// Request from the gRPC `Tunnel` handler to attach a new full-duplex stream
/// to `(node, guest_port)` on a running [`HostTcpBridge`].
#[derive(Debug)]
pub struct IncomingChannel {
    pub node: String,
    pub guest_port: u16,
    pub host_to_guest: std_mpsc::Receiver<ChannelMsg>,
    pub guest_to_host: tokio_mpsc::UnboundedSender<ChannelMsg>,
}

enum BridgeStream {
    Tcp(TcpStream),
    Channel {
        rx: std_mpsc::Receiver<ChannelMsg>,
        tx: Option<tokio_mpsc::UnboundedSender<ChannelMsg>>,
    },
}

impl BridgeStream {
    fn shutdown(&mut self, how: Shutdown) {
        match self {
            BridgeStream::Tcp(s) => {
                let _ = s.shutdown(how);
            }
            BridgeStream::Channel { tx, .. } => {
                if matches!(how, Shutdown::Write | Shutdown::Both)
                    && let Some(sender) = tx.take()
                {
                    let _ = sender.send(ChannelMsg::Eof);
                }
            }
        }
    }
}

struct BoundListener {
    target: ResolvedForwardTarget,
    listener: TcpListener,
    bound: BoundForward,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnState {
    SynSent { retries: u32 },
    Established,
    FinSent,
    Closed,
}

struct ProxyConn {
    host_port: u16,
    node_idx: usize,
    guest_ip: [u8; 4],
    guest_mac: [u8; 6],
    guest_port: u16,
    stream: BridgeStream,
    state: ConnState,
    tx_una: u32,
    tx_next: u32,
    tx_buf: VecDeque<u8>,
    guest_wnd: u32,
    host_eof: bool,
    fin_queued: bool,
    guest_next_seq: u32,
    rx_reorder: BTreeMap<u32, Vec<u8>>,
    to_host: VecDeque<u8>,
    guest_fin: bool,
    host_write_closed: bool,
    last_tx_ns: u64,
}

impl ProxyConn {
    fn new(
        host_port: u16,
        target: &ResolvedForwardTarget,
        stream: BridgeStream,
        isn: u32,
        now_ns: u64,
    ) -> ProxyConn {
        ProxyConn {
            host_port,
            node_idx: target.node_idx,
            guest_ip: target.guest_ip,
            guest_mac: target.guest_mac,
            guest_port: target.guest_port,
            stream,
            state: ConnState::SynSent { retries: 0 },
            tx_una: isn,
            tx_next: isn.wrapping_add(1),
            tx_buf: VecDeque::new(),
            guest_wnd: u32::from(HOST_RCV_WINDOW),
            host_eof: false,
            fin_queued: false,
            guest_next_seq: 0,
            rx_reorder: BTreeMap::new(),
            to_host: VecDeque::new(),
            guest_fin: false,
            host_write_closed: false,
            last_tx_ns: now_ns,
        }
    }

    fn is_done(&self) -> bool {
        self.state == ConnState::Closed
            || (self.host_write_closed
                && self.guest_fin
                && self.fin_queued
                && self.tx_buf.is_empty()
                && self.tx_una == self.tx_next)
    }

    fn poll_host_read(&mut self) -> bool {
        if self.host_eof || self.state == ConnState::Closed {
            return false;
        }
        if self.tx_buf.len() >= 256 * 1024 {
            return false;
        }
        let mut activity = false;
        match &mut self.stream {
            BridgeStream::Tcp(sock) => {
                let mut scratch = [0u8; 16 * 1024];
                loop {
                    match sock.read(&mut scratch) {
                        Ok(0) => {
                            self.host_eof = true;
                            activity = true;
                            break;
                        }
                        Ok(n) => {
                            self.tx_buf.extend(&scratch[..n]);
                            activity = true;
                            if self.tx_buf.len() >= 256 * 1024 {
                                break;
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(_) => {
                            self.state = ConnState::Closed;
                            activity = true;
                            break;
                        }
                    }
                }
            }
            BridgeStream::Channel { rx, .. } => loop {
                match rx.try_recv() {
                    Ok(ChannelMsg::Data(bytes)) => {
                        if !bytes.is_empty() {
                            self.tx_buf.extend(bytes);
                            activity = true;
                            if self.tx_buf.len() >= 256 * 1024 {
                                break;
                            }
                        }
                    }
                    Ok(ChannelMsg::Eof) => {
                        self.host_eof = true;
                        activity = true;
                        break;
                    }
                    Err(std_mpsc::TryRecvError::Empty) => break,
                    Err(std_mpsc::TryRecvError::Disconnected) => {
                        self.host_eof = true;
                        activity = true;
                        break;
                    }
                }
            },
        }
        activity
    }

    fn poll_host_write(&mut self) -> bool {
        let mut activity = false;
        match &mut self.stream {
            BridgeStream::Tcp(sock) => {
                while !self.to_host.is_empty() {
                    let (front, _) = self.to_host.as_slices();
                    match sock.write(front) {
                        Ok(0) => {
                            self.state = ConnState::Closed;
                            return true;
                        }
                        Ok(n) => {
                            self.to_host.drain(..n);
                            activity = true;
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(_) => {
                            self.state = ConnState::Closed;
                            return true;
                        }
                    }
                }
            }
            BridgeStream::Channel { tx, .. } => {
                if !self.to_host.is_empty() {
                    let bytes: Vec<u8> = self.to_host.drain(..).collect();
                    if let Some(sender) = tx.as_ref() {
                        if sender.send(ChannelMsg::Data(bytes)).is_err() {
                            self.state = ConnState::Closed;
                            return true;
                        }
                        activity = true;
                    } else {
                        self.state = ConnState::Closed;
                        return true;
                    }
                }
            }
        }
        if self.guest_fin && self.to_host.is_empty() && !self.host_write_closed {
            self.stream.shutdown(Shutdown::Write);
            self.host_write_closed = true;
            activity = true;
        }
        activity
    }

    fn ingest_guest_data(&mut self, mut seq: u32, mut payload: &[u8], fin: bool) {
        if !payload.is_empty() {
            let diff = seq.wrapping_sub(self.guest_next_seq) as i32;
            if diff < 0 {
                let skip = (-diff) as usize;
                if skip >= payload.len() {
                    payload = &[];
                } else {
                    payload = &payload[skip..];
                    seq = self.guest_next_seq;
                }
            }
            if !payload.is_empty() {
                if seq == self.guest_next_seq {
                    self.to_host.extend(payload);
                    self.guest_next_seq = self.guest_next_seq.wrapping_add(payload.len() as u32);
                    loop {
                        let next_key = self
                            .rx_reorder
                            .keys()
                            .next()
                            .copied()
                            .filter(|&k| (k.wrapping_sub(self.guest_next_seq) as i32) <= 0);
                        let Some(k) = next_key else {
                            break;
                        };
                        let Some(seg) = self.rx_reorder.remove(&k) else {
                            break;
                        };
                        let overlap = self.guest_next_seq.wrapping_sub(k) as usize;
                        if overlap < seg.len() {
                            let tail = &seg[overlap..];
                            self.to_host.extend(tail);
                            self.guest_next_seq =
                                self.guest_next_seq.wrapping_add(tail.len() as u32);
                        }
                    }
                } else if self.rx_reorder.len() < MAX_RX_REORDER_SEGMENTS {
                    self.rx_reorder
                        .entry(seq)
                        .and_modify(|existing| {
                            if payload.len() > existing.len() {
                                *existing = payload.to_vec();
                            }
                        })
                        .or_insert_with(|| payload.to_vec());
                }
            }
        }
        if fin && !self.guest_fin {
            let fin_seq = seq.wrapping_add(payload.len() as u32);
            if fin_seq == self.guest_next_seq {
                self.guest_fin = true;
                self.guest_next_seq = self.guest_next_seq.wrapping_add(1);
            }
        }
    }
}

/// Userspace host-to-guest TCP proxy bridging both zero-port in-process gRPC
/// tunnel channels and optional host `TcpListener` port forwards onto a forked
/// [`Cluster`]'s L2 virtual switch.
pub struct HostTcpBridge {
    ctrl_ip: [u8; 4],
    nodes: Vec<ClusterNodeTarget>,
    incoming_channels: Option<std_mpsc::Receiver<IncomingChannel>>,
    listeners: Vec<BoundListener>,
    conns: HashMap<u16, ProxyConn>,
    next_port: u16,
    next_ip_id: u16,
    next_isn: u32,
}

impl std::fmt::Debug for HostTcpBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostTcpBridge")
            .field("ctrl_ip", &self.ctrl_ip)
            .field("nodes", &self.nodes.len())
            .field("has_channel_rx", &self.incoming_channels.is_some())
            .field("listeners", &self.listeners.len())
            .field("active_conns", &self.conns.len())
            .finish()
    }
}

impl HostTcpBridge {
    /// Binds an optional in-process channel receiver (for gRPC `Tunnel`
    /// streams) and any requested host TCP listeners.
    pub fn bind(
        ctrl_ip: [u8; 4],
        nodes: Vec<ClusterNodeTarget>,
        incoming_channels: Option<std_mpsc::Receiver<IncomingChannel>>,
        bind_ip: IpAddr,
        targets: Vec<ResolvedForwardTarget>,
    ) -> Result<HostTcpBridge> {
        if incoming_channels.is_none() && targets.is_empty() {
            bail!("at least one channel receiver or --forward listener is required");
        }

        let mut listeners = Vec::with_capacity(targets.len());
        for target in targets {
            let addr = SocketAddr::new(bind_ip, target.host_port);
            let listener = TcpListener::bind(addr)
                .with_context(|| format!("binding host forward listener on {addr}"))?;
            listener
                .set_nonblocking(true)
                .context("setting forward listener non-blocking")?;
            let actual = listener.local_addr()?;
            let host = actual.ip().to_string();
            let host_port = actual.port();
            let guest_ip = Ipv4Addr::from(target.guest_ip).to_string();
            let url = format!("http://{host}:{host_port}");
            let bound = BoundForward {
                node: target.node.clone(),
                guest_ip,
                guest_port: target.guest_port,
                host,
                host_port,
                url,
            };
            listeners.push(BoundListener {
                target,
                listener,
                bound,
            });
        }
        Ok(HostTcpBridge {
            ctrl_ip,
            nodes,
            incoming_channels,
            listeners,
            conns: HashMap::new(),
            next_port: FIRST_EPHEMERAL_PORT,
            next_ip_id: 1,
            next_isn: 0x6100_0000,
        })
    }

    pub fn bound_forwards(&self) -> Vec<BoundForward> {
        self.listeners.iter().map(|l| l.bound.clone()).collect()
    }

    fn alloc_port(&mut self) -> Option<u16> {
        let span = usize::from(LAST_EPHEMERAL_PORT - FIRST_EPHEMERAL_PORT) + 1;
        for _ in 0..span {
            let p = self.next_port;
            self.next_port = if p >= LAST_EPHEMERAL_PORT {
                FIRST_EPHEMERAL_PORT
            } else {
                p + 1
            };
            if !self.conns.contains_key(&p) {
                return Some(p);
            }
        }
        None
    }

    fn next_ip_id(&mut self) -> u16 {
        self.next_ip_id = self.next_ip_id.wrapping_add(1);
        self.next_ip_id
    }

    fn resolve_node(&self, node_name: &str, guest_port: u16) -> Option<ResolvedForwardTarget> {
        let node = self.nodes.iter().find(|n| n.name == node_name)?;
        Some(ResolvedForwardTarget {
            node: node.name.clone(),
            node_idx: node.node_idx,
            guest_ip: node.guest_ip,
            guest_mac: node.guest_mac,
            guest_port,
            host_port: 0,
        })
    }

    fn attach_stream(
        &mut self,
        cluster: &mut Cluster,
        now_ns: u64,
        target: &ResolvedForwardTarget,
        stream: BridgeStream,
    ) -> bool {
        let Some(host_port) = self.alloc_port() else {
            return false;
        };
        let isn = self.next_isn;
        self.next_isn = self.next_isn.wrapping_add(0x0010_0001);
        let conn = ProxyConn::new(host_port, target, stream, isn, now_ns);
        let ip_id = self.next_ip_id();
        let mss_opt = [0x02u8, 0x04, (TCP_MSS >> 8) as u8, (TCP_MSS & 0xff) as u8];
        let syn = build_tcp_frame(
            conn.guest_mac,
            self.ctrl_ip,
            conn.guest_ip,
            host_port,
            conn.guest_port,
            isn,
            0,
            TCP_SYN,
            HOST_RCV_WINDOW,
            &mss_opt,
            &[],
            ip_id,
        );
        cluster.inject_host_frame(conn.node_idx, syn);
        self.conns.insert(host_port, conn);
        true
    }

    /// Polls incoming gRPC tunnel channels, TCP listeners, active streams, and
    /// guest frames; returns `true` if any network activity occurred.
    pub fn tick(&mut self, cluster: &mut Cluster) -> bool {
        let now_ns = cluster.cluster_ns();
        let mut activity = false;

        // 1a. Accept newly attached in-process gRPC tunnel streams.
        let mut new_channels = Vec::new();
        if let Some(rx) = &self.incoming_channels {
            while let Ok(ch) = rx.try_recv() {
                new_channels.push(ch);
            }
        }
        for ch in new_channels {
            if let Some(target) = self.resolve_node(&ch.node, ch.guest_port) {
                let stream = BridgeStream::Channel {
                    rx: ch.host_to_guest,
                    tx: Some(ch.guest_to_host),
                };
                if self.attach_stream(cluster, now_ns, &target, stream) {
                    activity = true;
                }
            } else {
                let _ = ch.guest_to_host.send(ChannelMsg::Eof);
            }
        }

        // 1b. Accept any newly arrived host TCP clients on `-L` listeners.
        let mut accepted = Vec::new();
        for l in &self.listeners {
            loop {
                match l.listener.accept() {
                    Ok((stream, _peer)) => {
                        let _ = stream.set_nonblocking(true);
                        let _ = stream.set_nodelay(true);
                        accepted.push((l.target.clone(), stream));
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
        for (target, stream) in accepted {
            if self.attach_stream(cluster, now_ns, &target, BridgeStream::Tcp(stream)) {
                activity = true;
            }
        }

        // 2. Process all guest→host Ethernet frames captured by the switch bridge.
        let rx_frames = cluster.drain_host_rx();
        if !rx_frames.is_empty() {
            activity = true;
        }
        for (_rx_ns, src_node, frame) in rx_frames {
            self.on_guest_frame(cluster, now_ns, src_node, &frame);
        }

        // 3. Poll host streams (read/write), transmit unsent TCP segments, and
        //    check retransmit timers.
        let ports: Vec<u16> = self.conns.keys().copied().collect();
        let mut to_remove = Vec::new();
        for port in ports {
            let mut outbound: Vec<(usize, Vec<u8>)> = Vec::new();
            let mut should_remove = false;
            let ctrl_ip = self.ctrl_ip;

            let mut ip_id = self.next_ip_id;
            if let Some(conn) = self.conns.get_mut(&port) {
                if conn.poll_host_read() {
                    activity = true;
                }
                if conn.poll_host_write() {
                    activity = true;
                }

                match conn.state {
                    ConnState::SynSent { retries } => {
                        if now_ns.saturating_sub(conn.last_tx_ns) >= RETRANSMIT_NS {
                            if retries >= SYN_MAX_RETRIES {
                                conn.stream.shutdown(Shutdown::Both);
                                conn.state = ConnState::Closed;
                            } else {
                                conn.state = ConnState::SynSent {
                                    retries: retries + 1,
                                };
                                conn.last_tx_ns = now_ns;
                                ip_id = ip_id.wrapping_add(1);
                                let mss_opt = [
                                    0x02u8,
                                    0x04,
                                    (TCP_MSS >> 8) as u8,
                                    (TCP_MSS & 0xff) as u8,
                                ];
                                let syn = build_tcp_frame(
                                    conn.guest_mac,
                                    ctrl_ip,
                                    conn.guest_ip,
                                    conn.host_port,
                                    conn.guest_port,
                                    conn.tx_una,
                                    0,
                                    TCP_SYN,
                                    HOST_RCV_WINDOW,
                                    &mss_opt,
                                    &[],
                                    ip_id,
                                );
                                outbound.push((conn.node_idx, syn));
                                activity = true;
                            }
                        }
                    }
                    ConnState::Established | ConnState::FinSent => {
                        let effective_wnd = (conn.guest_wnd as usize).max(TCP_MSS);
                        loop {
                            let unsent_off = conn.tx_next.wrapping_sub(conn.tx_una) as usize;
                            if unsent_off >= effective_wnd || unsent_off >= conn.tx_buf.len() {
                                break;
                            }
                            let avail = conn.tx_buf.len() - unsent_off;
                            let wnd_rem = effective_wnd.saturating_sub(unsent_off);
                            let chunk_len = avail.min(TCP_MSS).min(wnd_rem);
                            if chunk_len == 0 {
                                break;
                            }
                            let mut chunk = Vec::with_capacity(chunk_len);
                            for i in 0..chunk_len {
                                chunk.push(conn.tx_buf[unsent_off + i]);
                            }
                            ip_id = ip_id.wrapping_add(1);
                            let frame = build_tcp_frame(
                                conn.guest_mac,
                                ctrl_ip,
                                conn.guest_ip,
                                conn.host_port,
                                conn.guest_port,
                                conn.tx_next,
                                conn.guest_next_seq,
                                TCP_PSH | TCP_ACK,
                                HOST_RCV_WINDOW,
                                &[],
                                &chunk,
                                ip_id,
                            );
                            conn.tx_next = conn.tx_next.wrapping_add(chunk_len as u32);
                            conn.last_tx_ns = now_ns;
                            outbound.push((conn.node_idx, frame));
                            activity = true;
                        }

                        if conn.host_eof
                            && !conn.fin_queued
                            && (conn.tx_next.wrapping_sub(conn.tx_una) as usize) == conn.tx_buf.len()
                        {
                            ip_id = ip_id.wrapping_add(1);
                            let fin = build_tcp_frame(
                                conn.guest_mac,
                                ctrl_ip,
                                conn.guest_ip,
                                conn.host_port,
                                conn.guest_port,
                                conn.tx_next,
                                conn.guest_next_seq,
                                TCP_FIN | TCP_ACK,
                                HOST_RCV_WINDOW,
                                &[],
                                &[],
                                ip_id,
                            );
                            conn.tx_next = conn.tx_next.wrapping_add(1);
                            conn.fin_queued = true;
                            conn.state = ConnState::FinSent;
                            conn.last_tx_ns = now_ns;
                            outbound.push((conn.node_idx, fin));
                            activity = true;
                        }

                        if conn.tx_next != conn.tx_una
                            && now_ns.saturating_sub(conn.last_tx_ns) >= RETRANSMIT_NS
                        {
                            let len = conn.tx_buf.len().min(TCP_MSS);
                            let mut chunk = Vec::with_capacity(len);
                            for i in 0..len {
                                chunk.push(conn.tx_buf[i]);
                            }
                            let flags = if len == 0 && conn.fin_queued {
                                TCP_FIN | TCP_ACK
                            } else {
                                TCP_PSH | TCP_ACK
                            };
                            ip_id = ip_id.wrapping_add(1);
                            let frame = build_tcp_frame(
                                conn.guest_mac,
                                ctrl_ip,
                                conn.guest_ip,
                                conn.host_port,
                                conn.guest_port,
                                conn.tx_una,
                                conn.guest_next_seq,
                                flags,
                                HOST_RCV_WINDOW,
                                &[],
                                &chunk,
                                ip_id,
                            );
                            conn.last_tx_ns = now_ns;
                            outbound.push((conn.node_idx, frame));
                            activity = true;
                        }
                    }
                    ConnState::Closed => {
                        ip_id = ip_id.wrapping_add(1);
                        let rst = build_tcp_frame(
                            conn.guest_mac,
                            ctrl_ip,
                            conn.guest_ip,
                            conn.host_port,
                            conn.guest_port,
                            conn.tx_next,
                            conn.guest_next_seq,
                            TCP_RST | TCP_ACK,
                            0,
                            &[],
                            &[],
                            ip_id,
                        );
                        outbound.push((conn.node_idx, rst));
                    }
                }

                if conn.is_done() {
                    should_remove = true;
                }
            }
            self.next_ip_id = ip_id;
            for (dst, frame) in outbound {
                cluster.inject_host_frame(dst, frame);
            }
            if should_remove {
                to_remove.push(port);
            }
        }
        for port in to_remove {
            self.conns.remove(&port);
        }
        activity
    }

    fn on_guest_frame(&mut self, cluster: &mut Cluster, now_ns: u64, src_node: usize, frame: &[u8]) {
        if frame.len() < 14 + 20 {
            return;
        }
        let ip = &frame[14..];
        let ihl = ((ip[0] & 0x0f) as usize) * 4;
        let total_len = u16::from_be_bytes([ip[2], ip[3]]) as usize;
        if ihl < 20 || total_len < ihl + 20 || total_len > ip.len() {
            return;
        }
        let tcp = &ip[ihl..total_len];
        let src_port = u16::from_be_bytes([tcp[0], tcp[1]]);
        let dst_port = u16::from_be_bytes([tcp[2], tcp[3]]);
        let seq = u32::from_be_bytes([tcp[4], tcp[5], tcp[6], tcp[7]]);
        let ack = u32::from_be_bytes([tcp[8], tcp[9], tcp[10], tcp[11]]);
        let data_off = ((tcp[12] >> 4) as usize) * 4;
        let flags = tcp[13];
        let wnd = u32::from(u16::from_be_bytes([tcp[14], tcp[15]]));
        if data_off < 20 || data_off > tcp.len() {
            return;
        }
        let payload = &tcp[data_off..];

        let Some(conn) = self.conns.get_mut(&dst_port) else {
            return;
        };
        if conn.node_idx != src_node || conn.guest_port != src_port {
            return;
        }

        if (flags & TCP_RST) != 0 {
            conn.stream.shutdown(Shutdown::Both);
            conn.state = ConnState::Closed;
            return;
        }

        conn.guest_wnd = wnd;

        match conn.state {
            ConnState::SynSent { .. } => {
                if (flags & (TCP_SYN | TCP_ACK)) == (TCP_SYN | TCP_ACK) && ack == conn.tx_next {
                    conn.tx_una = ack;
                    conn.guest_next_seq = seq.wrapping_add(1);
                    conn.state = ConnState::Established;
                    conn.last_tx_ns = now_ns;
                    let guest_mac = conn.guest_mac;
                    let guest_ip = conn.guest_ip;
                    let host_port = conn.host_port;
                    let guest_port = conn.guest_port;
                    let tx_next = conn.tx_next;
                    let guest_next_seq = conn.guest_next_seq;
                    let node_idx = conn.node_idx;
                    let ip_id = self.next_ip_id();
                    let ack_frame = build_tcp_frame(
                        guest_mac,
                        self.ctrl_ip,
                        guest_ip,
                        host_port,
                        guest_port,
                        tx_next,
                        guest_next_seq,
                        TCP_ACK,
                        HOST_RCV_WINDOW,
                        &[],
                        &[],
                        ip_id,
                    );
                    cluster.inject_host_frame(node_idx, ack_frame);
                }
            }
            ConnState::Established | ConnState::FinSent => {
                if (flags & TCP_ACK) != 0 {
                    let acked = ack.wrapping_sub(conn.tx_una) as usize;
                    let max_in_flight = conn.tx_next.wrapping_sub(conn.tx_una) as usize;
                    if acked > 0 && acked <= max_in_flight {
                        let data_acked = acked.min(conn.tx_buf.len());
                        conn.tx_buf.drain(..data_acked);
                        conn.tx_una = ack;
                        conn.last_tx_ns = now_ns;
                    }
                }

                let fin = (flags & TCP_FIN) != 0;
                if !payload.is_empty() || fin {
                    conn.ingest_guest_data(seq, payload, fin);
                    let _ = conn.poll_host_write();
                    let guest_mac = conn.guest_mac;
                    let guest_ip = conn.guest_ip;
                    let host_port = conn.host_port;
                    let guest_port = conn.guest_port;
                    let tx_next = conn.tx_next;
                    let guest_next_seq = conn.guest_next_seq;
                    let node_idx = conn.node_idx;
                    let ip_id = self.next_ip_id();
                    let ack_frame = build_tcp_frame(
                        guest_mac,
                        self.ctrl_ip,
                        guest_ip,
                        host_port,
                        guest_port,
                        tx_next,
                        guest_next_seq,
                        TCP_ACK,
                        HOST_RCV_WINDOW,
                        &[],
                        &[],
                        ip_id,
                    );
                    cluster.inject_host_frame(node_idx, ack_frame);
                }
            }
            ConnState::Closed => {}
        }
    }
}

struct NoopObserver;
impl ClusterObserver for NoopObserver {}

/// Runs the live host-to-guest TCP forwarder event loop until `stop` becomes
/// `true` or the forked cluster halts.
pub fn run_forward_loop(
    cluster: &mut Cluster,
    bridge: &mut HostTcpBridge,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let mut noop = NoopObserver;
    let mut last_activity = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        let active_now = bridge.tick(cluster);
        if active_now {
            last_activity = Instant::now();
        }
        let hot = last_activity.elapsed() < Duration::from_millis(ACTIVE_WINDOW_MS);
        let slice_ns = if hot { ACTIVE_SLICE_NS } else { IDLE_SLICE_NS };
        let target_ns = cluster.cluster_ns().saturating_add(slice_ns);
        let out = cluster.run(&mut noop, Some(target_ns), None)?;
        if bridge.tick(cluster) {
            last_activity = Instant::now();
        }
        match out.stop {
            ClusterStop::Completed => break,
            ClusterStop::Stalled => {
                std::thread::sleep(Duration::from_millis(if hot { 1 } else { 5 }));
            }
            ClusterStop::Paused | ClusterStop::MaxVirtualTime | ClusterStop::TimedOut => {
                if !hot {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_forward_spec_variants() {
        assert_eq!(
            ForwardSpec::parse("desktop:9222").unwrap(),
            ForwardSpec {
                node: "desktop".into(),
                guest_port: 9222,
                host_port: 0,
            }
        );
        assert_eq!(
            ForwardSpec::parse("desktop:9222=19222").unwrap(),
            ForwardSpec {
                node: "desktop".into(),
                guest_port: 9222,
                host_port: 19222,
            }
        );
        assert_eq!(
            ForwardSpec::parse("2222:n1:22").unwrap(),
            ForwardSpec {
                node: "n1".into(),
                guest_port: 22,
                host_port: 2222,
            }
        );
    }

    #[test]
    fn reassembles_out_of_order_and_overlapping_guest_segments() {
        let (_h2g_tx, h2g_rx) = std_mpsc::channel();
        let (g2h_tx, mut g2h_rx) = tokio_mpsc::unbounded_channel();

        let target = ResolvedForwardTarget {
            node: "desktop".into(),
            node_idx: 0,
            guest_ip: [10, 0, 0, 1],
            guest_mac: [0x52, 0x54, 0, 0, 0, 1],
            guest_port: 9222,
            host_port: 0,
        };
        let mut conn = ProxyConn::new(
            40000,
            &target,
            BridgeStream::Channel {
                rx: h2g_rx,
                tx: Some(g2h_tx),
            },
            1000,
            0,
        );
        conn.state = ConnState::Established;
        conn.guest_next_seq = 500;

        conn.ingest_guest_data(505, b"world", false);
        assert!(conn.to_host.is_empty());
        assert_eq!(conn.guest_next_seq, 500);

        conn.ingest_guest_data(500, b"hello", false);
        assert!(conn.poll_host_write());
        match g2h_rx.try_recv().unwrap() {
            ChannelMsg::Data(d) => assert_eq!(d, b"helloworld"),
            ChannelMsg::Eof => panic!("unexpected EOF"),
        }
        assert_eq!(conn.guest_next_seq, 510);

        conn.ingest_guest_data(508, b"ld!", true);
        assert!(conn.poll_host_write());
        match g2h_rx.try_recv().unwrap() {
            ChannelMsg::Data(d) => assert_eq!(d, b"!"),
            ChannelMsg::Eof => panic!("unexpected EOF"),
        }
        assert!(matches!(g2h_rx.try_recv().unwrap(), ChannelMsg::Eof));
        assert!(conn.guest_fin);
        assert_eq!(conn.guest_next_seq, 512);
    }
}
