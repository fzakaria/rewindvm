//! VirtIO-MMIO v2 `virtio-vsock` device for deterministic guest-to-host control.
//!
//! Exposes `AF_VSOCK` stream connections from the guest (`CID 3`) to the host
//! coordinator (`VMADDR_CID_HOST = 2`, port `80`). Incoming HTTP/1.1 requests
//! (`/meta`, `/signal/<name>`, `/barrier/<name>`, `/buggify/<name>`) are
//! buffered per stream and emitted to [`crate::control::ControlPlane`] at the
//! end of the slice, so `Cluster` can dispatch them deterministically without
//! touching the guest IP/TCP stack or `virtio-net`.

use std::collections::{BTreeMap, VecDeque};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::memory::Mapping;
use crate::virtio_mmio::{
    INT_VRING, REG_CONFIG_BASE, REG_CONFIG_GENERATION, REG_DEVICE_FEATURES,
    REG_DEVICE_FEATURES_SEL, REG_DEVICE_ID, REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL,
    REG_INTERRUPT_ACK, REG_INTERRUPT_STATUS, REG_MAGIC, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW,
    REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW,
    REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_NUM_MAX, REG_QUEUE_READY, REG_QUEUE_SEL,
    REG_SHM_LEN_HIGH, REG_SHM_LEN_LOW, REG_STATUS, REG_VENDOR_ID, REG_VERSION, VIRTIO_F_VERSION_1_HIGH,
    VIRTIO_MMIO_MAGIC, VIRTIO_MMIO_VERSION, VIRTIO_VENDOR_ID, VringState, push_used,
    read_avail_head, read_avail_idx, read_chain_readable, restore_queues, set_high, set_low,
    walk_chain, writable_capacity, write_chain_exact,
};

const VIRTIO_ID_VSOCK: u32 = 19;
const VIRTIO_VSOCK_F_STREAM: u32 = 1 << 0;
const QUEUE_NUM_MAX: u32 = 64;

/// Host CID (`VMADDR_CID_HOST`).
pub const VSOCK_HOST_CID: u64 = 2;
/// Default guest CID (`guest_cid` in `virtio_vsock_config`).
pub const VSOCK_DEFAULT_GUEST_CID: u64 = 3;
/// Control plane port exposed on `VSOCK_HOST_CID`.
pub const VSOCK_CONTROL_PORT: u32 = 80;

const VSOCK_HDR_LEN: usize = 44;
const VSOCK_TYPE_STREAM: u16 = 1;

const VSOCK_OP_REQUEST: u16 = 1;
const VSOCK_OP_RESPONSE: u16 = 2;
const VSOCK_OP_RST: u16 = 3;
const VSOCK_OP_SHUTDOWN: u16 = 4;
const VSOCK_OP_RW: u16 = 5;
const VSOCK_OP_CREDIT_UPDATE: u16 = 6;
const VSOCK_OP_CREDIT_REQUEST: u16 = 7;

const VSOCK_SHUTDOWN_RCV: u32 = 1;
const VSOCK_SHUTDOWN_SEND: u32 = 2;

const HOST_BUF_ALLOC: u32 = 64 * 1024;
const MAX_REQ_BYTES: usize = 64 * 1024;
const MAX_TX_PACKET_BYTES: usize = VSOCK_HDR_LEN + MAX_REQ_BYTES;
const MAX_VSOCK_CONNS: usize = 256;
const MAX_RX_QUEUE_PACKETS: usize = 256;
const MAX_RX_QUEUE_BYTES: usize = 2 << 20;
const DEFAULT_PEER_BUF_ALLOC: u32 = 64 * 1024;
const MAX_RX_CHUNK: usize = 4096 - VSOCK_HDR_LEN;

const HTTP_413_RESPONSE: &[u8] =
    b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VsockHdr {
    src_cid: u64,
    dst_cid: u64,
    src_port: u32,
    dst_port: u32,
    len: u32,
    sock_type: u16,
    op: u16,
    flags: u32,
    buf_alloc: u32,
    fwd_cnt: u32,
}

impl VsockHdr {
    fn parse(buf: &[u8]) -> Option<Self> {
        if buf.len() < VSOCK_HDR_LEN {
            return None;
        }
        Some(Self {
            src_cid: u64::from_le_bytes(buf[0..8].try_into().ok()?),
            dst_cid: u64::from_le_bytes(buf[8..16].try_into().ok()?),
            src_port: u32::from_le_bytes(buf[16..20].try_into().ok()?),
            dst_port: u32::from_le_bytes(buf[20..24].try_into().ok()?),
            len: u32::from_le_bytes(buf[24..28].try_into().ok()?),
            sock_type: u16::from_le_bytes(buf[28..30].try_into().ok()?),
            op: u16::from_le_bytes(buf[30..32].try_into().ok()?),
            flags: u32::from_le_bytes(buf[32..36].try_into().ok()?),
            buf_alloc: u32::from_le_bytes(buf[36..40].try_into().ok()?),
            fwd_cnt: u32::from_le_bytes(buf[40..44].try_into().ok()?),
        })
    }

    fn encode(&self) -> [u8; VSOCK_HDR_LEN] {
        let mut out = [0u8; VSOCK_HDR_LEN];
        out[0..8].copy_from_slice(&self.src_cid.to_le_bytes());
        out[8..16].copy_from_slice(&self.dst_cid.to_le_bytes());
        out[16..20].copy_from_slice(&self.src_port.to_le_bytes());
        out[20..24].copy_from_slice(&self.dst_port.to_le_bytes());
        out[24..28].copy_from_slice(&self.len.to_le_bytes());
        out[28..30].copy_from_slice(&self.sock_type.to_le_bytes());
        out[30..32].copy_from_slice(&self.op.to_le_bytes());
        out[32..36].copy_from_slice(&self.flags.to_le_bytes());
        out[36..40].copy_from_slice(&self.buf_alloc.to_le_bytes());
        out[40..44].copy_from_slice(&self.fwd_cnt.to_le_bytes());
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct VsockPacket {
    src_cid: u64,
    dst_cid: u64,
    src_port: u32,
    dst_port: u32,
    op: u16,
    flags: u32,
    buf_alloc: u32,
    fwd_cnt: u32,
    payload: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct VsockConn {
    conn_id: u64,
    peer_cid: u64,
    peer_port: u32,
    local_port: u32,
    rx_buf: Vec<u8>,
    request_dispatched: bool,
    tx_buf: Vec<u8>,
    tx_offset: usize,
    host_fwd_cnt: u32,
    peer_buf_alloc: u32,
    peer_fwd_cnt: u32,
    tx_cnt: u32,
    host_shutdown_sent: bool,
    peer_shutdown: u32,
}

/// Complete serializable state of [`VirtioVsock`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtioVsockSnapshot {
    guest_cid: u64,
    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    interrupt_status: u32,
    queues: Vec<VringState>,
    next_conn_id: u64,
    conns: BTreeMap<u32, VsockConn>,
    conn_ports: BTreeMap<u64, u32>,
    rx_queue: VecDeque<VsockPacket>,
    pending_http_requests: Vec<(u64, u64, Vec<u8>)>,
    closed_conns: Vec<u64>,
}

impl VirtioVsockSnapshot {
    /// Validates serialized vsock state bounds (shared across restore and GC).
    pub fn validate(&self) -> Result<()> {
        if self.conns.len() > MAX_VSOCK_CONNS {
            bail!(
                "virtio-vsock snapshot conn count ({}) exceeds limit ({MAX_VSOCK_CONNS})",
                self.conns.len()
            );
        }
        if self.rx_queue.len() > MAX_RX_QUEUE_PACKETS * 2 {
            bail!(
                "virtio-vsock snapshot rx_queue packet count ({}) exceeds limit",
                self.rx_queue.len()
            );
        }
        let total_bytes: usize = self
            .rx_queue
            .iter()
            .fold(0usize, |acc, p| acc.saturating_add(VSOCK_HDR_LEN + p.payload.len()));
        if total_bytes > MAX_RX_QUEUE_BYTES * 2 {
            bail!("virtio-vsock snapshot rx_queue bytes ({total_bytes}) exceeds limit");
        }
        Ok(())
    }
}

/// Outcome of a `virtio-vsock` MMIO write or host response push.
#[derive(Clone, Debug, Default)]
pub struct VsockWriteOutcome {
    pub irq_level: bool,
    pub woke: bool,
    pub dirty_pages: Vec<usize>,
}

/// VirtIO-MMIO v2 `virtio-vsock` device.
#[derive(Clone, Debug)]
pub struct VirtioVsock {
    guest_cid: u64,
    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    interrupt_status: u32,
    /// Queue 0 = rx, Queue 1 = tx, Queue 2 = event.
    queues: [VringState; 3],
    next_conn_id: u64,
    conns: BTreeMap<u32, VsockConn>,
    conn_ports: BTreeMap<u64, u32>,
    rx_queue: VecDeque<VsockPacket>,
    pending_http_requests: Vec<(u64, u64, Vec<u8>)>,
    closed_conns: Vec<u64>,
}

impl Default for VirtioVsock {
    fn default() -> Self {
        Self::new(VSOCK_DEFAULT_GUEST_CID)
    }
}

impl VirtioVsock {
    /// Creates a new `virtio-vsock` device with the given `guest_cid`.
    pub fn new(guest_cid: u64) -> Self {
        Self {
            guest_cid,
            status: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            interrupt_status: 0,
            queues: [
                VringState::default(),
                VringState::default(),
                VringState::default(),
            ],
            next_conn_id: 0,
            conns: BTreeMap::new(),
            conn_ports: BTreeMap::new(),
            rx_queue: VecDeque::new(),
            pending_http_requests: Vec::new(),
            closed_conns: Vec::new(),
        }
    }

    /// Captures a deterministic snapshot of the device state.
    pub fn snapshot(&self) -> VirtioVsockSnapshot {
        VirtioVsockSnapshot {
            guest_cid: self.guest_cid,
            status: self.status,
            device_features_sel: self.device_features_sel,
            driver_features_sel: self.driver_features_sel,
            driver_features: self.driver_features,
            queue_sel: self.queue_sel,
            interrupt_status: self.interrupt_status,
            queues: self.queues.to_vec(),
            next_conn_id: self.next_conn_id,
            conns: self.conns.clone(),
            conn_ports: self.conn_ports.clone(),
            rx_queue: self.rx_queue.clone(),
            pending_http_requests: self.pending_http_requests.clone(),
            closed_conns: self.closed_conns.clone(),
        }
    }

    /// Restores device state from a snapshot.
    pub fn restore(&mut self, snap: &VirtioVsockSnapshot) {
        self.guest_cid = if snap.guest_cid == 0 {
            VSOCK_DEFAULT_GUEST_CID
        } else {
            snap.guest_cid
        };
        self.status = snap.status;
        self.device_features_sel = snap.device_features_sel;
        self.driver_features_sel = snap.driver_features_sel;
        self.driver_features = snap.driver_features;
        self.queue_sel = snap.queue_sel;
        self.interrupt_status = snap.interrupt_status;
        restore_queues(&mut self.queues, &snap.queues);
        self.next_conn_id = snap.next_conn_id;
        self.conns = snap.conns.clone();
        self.conn_ports = snap.conn_ports.clone();
        self.rx_queue = snap.rx_queue.clone();
        self.pending_http_requests = snap.pending_http_requests.clone();
        self.closed_conns = snap.closed_conns.clone();
    }

    /// Returns whether the VirtIO-MMIO interrupt line is currently asserted.
    pub fn irq_pending(&self) -> bool {
        self.interrupt_status != 0
    }

    /// Resets volatile device state while keeping the configured `guest_cid`.
    pub fn reset(&mut self) {
        self.status = 0;
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.queue_sel = 0;
        self.interrupt_status = 0;
        for q in &mut self.queues {
            q.reset();
        }
        for conn in self.conns.values() {
            self.closed_conns.push(conn.conn_id);
        }
        self.conns.clear();
        self.conn_ports.clear();
        self.rx_queue.clear();
        self.pending_http_requests.clear();
    }

    /// Drains all completed HTTP requests emitted during the slice.
    pub fn take_http_requests(&mut self) -> Vec<(u64, u64, Vec<u8>)> {
        std::mem::take(&mut self.pending_http_requests)
    }

    /// Drains connection IDs closed via `VSOCK_OP_RST` or device reset so
    /// [`crate::control::ControlPlane`] can prune any orphaned barrier waiters.
    pub fn take_closed_conns(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.closed_conns)
    }

    /// Queues an HTTP response for `conn_id` and flushes packets into the
    /// guest `rx` ring if descriptors are available.
    pub fn push_http_response(
        &mut self,
        conn_id: u64,
        resp_bytes: Vec<u8>,
        ram_base: u64,
        ram: &mut Mapping,
    ) -> Result<VsockWriteOutcome> {
        let mut dirty_pages = Vec::new();
        let Some(&peer_port) = self.conn_ports.get(&conn_id) else {
            return Ok(VsockWriteOutcome {
                irq_level: self.irq_pending(),
                woke: false,
                dirty_pages,
            });
        };
        if let Some(conn) = self.conns.get_mut(&peer_port) {
            conn.tx_buf = resp_bytes;
            conn.tx_offset = 0;
        }
        self.queue_tx_chunks(peer_port);
        let delivered = self.flush_rx_ring(ram_base, ram, &mut dirty_pages)?;
        let irq = self.irq_pending();
        Ok(VsockWriteOutcome {
            irq_level: irq,
            woke: delivered || irq,
            dirty_pages,
        })
    }

    /// Reads a VirtIO-MMIO register at `offset`.
    pub fn read(&self, offset: u16, size: usize) -> u64 {
        if offset >= REG_CONFIG_BASE {
            let cfg_off = usize::from(offset - REG_CONFIG_BASE);
            let bytes = self.guest_cid.to_le_bytes();
            let mut val = 0u64;
            for i in 0..size.min(8) {
                if let Some(&b) = bytes.get(cfg_off + i) {
                    val |= u64::from(b) << (i * 8);
                }
            }
            return val;
        }

        let val = match offset {
            REG_MAGIC => VIRTIO_MMIO_MAGIC,
            REG_VERSION => VIRTIO_MMIO_VERSION,
            REG_DEVICE_ID => VIRTIO_ID_VSOCK,
            REG_VENDOR_ID => VIRTIO_VENDOR_ID,
            REG_DEVICE_FEATURES => match self.device_features_sel {
                0 => VIRTIO_VSOCK_F_STREAM,
                1 => VIRTIO_F_VERSION_1_HIGH,
                _ => 0,
            },
            REG_QUEUE_NUM_MAX => {
                if (self.queue_sel as usize) < self.queues.len() {
                    QUEUE_NUM_MAX
                } else {
                    0
                }
            }
            REG_QUEUE_READY => self
                .queues
                .get(self.queue_sel as usize)
                .map_or(0, |q| u32::from(q.ready)),
            REG_INTERRUPT_STATUS => self.interrupt_status,
            REG_STATUS => self.status,
            REG_SHM_LEN_LOW | REG_SHM_LEN_HIGH => u32::MAX,
            REG_CONFIG_GENERATION => 0,
            _ => 0,
        };
        u64::from(val)
    }

    /// Writes `val` to MMIO register `offset` and processes any notified queue.
    pub fn write(
        &mut self,
        offset: u16,
        val: u64,
        now_ns: u64,
        ram_base: u64,
        ram: &mut Mapping,
    ) -> Result<VsockWriteOutcome> {
        let mut dirty_pages = Vec::new();
        let v = val as u32;
        match offset {
            REG_DEVICE_FEATURES_SEL => self.device_features_sel = v,
            REG_DRIVER_FEATURES => {
                if self.driver_features_sel == 0 {
                    self.driver_features =
                        (self.driver_features & !0xffff_ffff) | u64::from(v);
                } else if self.driver_features_sel == 1 {
                    self.driver_features =
                        (self.driver_features & 0xffff_ffff) | (u64::from(v) << 32);
                }
            }
            REG_DRIVER_FEATURES_SEL => self.driver_features_sel = v,
            REG_QUEUE_SEL => self.queue_sel = v,
            REG_QUEUE_NUM => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.num = v.min(QUEUE_NUM_MAX);
                }
            }
            REG_QUEUE_READY => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.ready = v != 0;
                }
            }
            REG_QUEUE_DESC_LOW => set_low(&mut self.queues, self.queue_sel, |q| &mut q.desc_addr, v),
            REG_QUEUE_DESC_HIGH => {
                set_high(&mut self.queues, self.queue_sel, |q| &mut q.desc_addr, v);
            }
            REG_QUEUE_DRIVER_LOW => {
                set_low(&mut self.queues, self.queue_sel, |q| &mut q.driver_addr, v);
            }
            REG_QUEUE_DRIVER_HIGH => {
                set_high(&mut self.queues, self.queue_sel, |q| &mut q.driver_addr, v);
            }
            REG_QUEUE_DEVICE_LOW => {
                set_low(&mut self.queues, self.queue_sel, |q| &mut q.device_addr, v);
            }
            REG_QUEUE_DEVICE_HIGH => {
                set_high(&mut self.queues, self.queue_sel, |q| &mut q.device_addr, v);
            }
            REG_QUEUE_NOTIFY => match v {
                0 => {
                    self.flush_rx_ring(ram_base, ram, &mut dirty_pages)?;
                    if self.rx_has_tx_headroom() {
                        self.process_tx(now_ns, ram_base, ram, &mut dirty_pages)?;
                        self.flush_rx_ring(ram_base, ram, &mut dirty_pages)?;
                    }
                }
                1 => {
                    self.process_tx(now_ns, ram_base, ram, &mut dirty_pages)?;
                    self.flush_rx_ring(ram_base, ram, &mut dirty_pages)?;
                }
                _ => {}
            },
            REG_INTERRUPT_ACK => {
                self.interrupt_status &= !v;
            }
            REG_STATUS => {
                if v == 0 {
                    self.reset();
                } else {
                    self.status = v;
                }
            }
            _ => {}
        }
        Ok(VsockWriteOutcome {
            irq_level: self.irq_pending(),
            woke: false,
            dirty_pages,
        })
    }

    fn rx_queue_bytes(&self) -> usize {
        self.rx_queue
            .iter()
            .fold(0usize, |acc, p| acc.saturating_add(VSOCK_HDR_LEN + p.payload.len()))
    }

    fn rx_has_tx_headroom(&self) -> bool {
        self.rx_queue.len() < MAX_RX_QUEUE_PACKETS && self.rx_queue_bytes() < MAX_RX_QUEUE_BYTES
    }

    fn process_tx(
        &mut self,
        now_ns: u64,
        ram_base: u64,
        ram: &mut Mapping,
        dirty: &mut Vec<usize>,
    ) -> Result<()> {
        if !self.queues[1].is_valid(QUEUE_NUM_MAX) {
            return Ok(());
        }
        let max_steps = self.queues[1].num;
        let mut raised = false;
        for _ in 0..max_steps {
            if !self.rx_has_tx_headroom() {
                break;
            }
            let avail_idx = read_avail_idx(&self.queues[1], QUEUE_NUM_MAX, ram_base, ram)?;
            if self.queues[1].next_avail == avail_idx {
                break;
            }
            let head = read_avail_head(
                &self.queues[1],
                QUEUE_NUM_MAX,
                self.queues[1].next_avail,
                ram_base,
                ram,
            )?;
            let chain = walk_chain(&self.queues[1], QUEUE_NUM_MAX, head, ram_base, ram)?;
            let pkt = read_chain_readable(&chain, MAX_TX_PACKET_BYTES, ram_base, ram)?;
            self.queues[1].next_avail = self.queues[1].next_avail.wrapping_add(1);
            self.handle_tx_packet(now_ns, &pkt);
            push_used(&mut self.queues[1], QUEUE_NUM_MAX, head, 0, ram_base, ram, dirty)?;
            raised = true;
        }
        if raised {
            self.interrupt_status |= INT_VRING;
        }
        Ok(())
    }

    fn handle_tx_packet(&mut self, now_ns: u64, raw: &[u8]) {
        let Some(hdr) = VsockHdr::parse(raw) else {
            return;
        };
        if hdr.sock_type != VSOCK_TYPE_STREAM {
            self.push_rst(&hdr);
            return;
        }
        let payload_len = (hdr.len as usize).min(raw.len().saturating_sub(VSOCK_HDR_LEN));
        let payload = &raw[VSOCK_HDR_LEN..VSOCK_HDR_LEN + payload_len];

        match hdr.op {
            VSOCK_OP_REQUEST => {
                if hdr.dst_cid != VSOCK_HOST_CID || hdr.dst_port != VSOCK_CONTROL_PORT {
                    self.push_rst(&hdr);
                    return;
                }
                if !self.conns.contains_key(&hdr.src_port) && self.conns.len() >= MAX_VSOCK_CONNS {
                    self.push_rst(&hdr);
                    return;
                }
                self.next_conn_id = self.next_conn_id.wrapping_add(1);
                let conn_id = self.next_conn_id;
                if let Some(old) = self.conns.remove(&hdr.src_port) {
                    self.conn_ports.remove(&old.conn_id);
                    self.closed_conns.push(old.conn_id);
                }
                self.conn_ports.insert(conn_id, hdr.src_port);
                self.conns.insert(
                    hdr.src_port,
                    VsockConn {
                        conn_id,
                        peer_cid: hdr.src_cid,
                        peer_port: hdr.src_port,
                        local_port: VSOCK_CONTROL_PORT,
                        rx_buf: Vec::new(),
                        request_dispatched: false,
                        tx_buf: Vec::new(),
                        tx_offset: 0,
                        host_fwd_cnt: 0,
                        peer_buf_alloc: if hdr.buf_alloc == 0 {
                            DEFAULT_PEER_BUF_ALLOC
                        } else {
                            hdr.buf_alloc
                        },
                        peer_fwd_cnt: hdr.fwd_cnt,
                        tx_cnt: 0,
                        host_shutdown_sent: false,
                        peer_shutdown: 0,
                    },
                );
                self.rx_queue.push_back(VsockPacket {
                    src_cid: VSOCK_HOST_CID,
                    dst_cid: hdr.src_cid,
                    src_port: VSOCK_CONTROL_PORT,
                    dst_port: hdr.src_port,
                    op: VSOCK_OP_RESPONSE,
                    flags: 0,
                    buf_alloc: HOST_BUF_ALLOC,
                    fwd_cnt: 0,
                    payload: Vec::new(),
                });
            }
            VSOCK_OP_RW => {
                let Some(conn) = self.conns.get_mut(&hdr.src_port) else {
                    self.push_rst(&hdr);
                    return;
                };
                conn.peer_buf_alloc = hdr.buf_alloc;
                conn.peer_fwd_cnt = hdr.fwd_cnt;
                conn.host_fwd_cnt = conn.host_fwd_cnt.wrapping_add(payload.len() as u32);
                if !conn.request_dispatched && !payload.is_empty() {
                    if conn.rx_buf.len().saturating_add(payload.len()) > MAX_REQ_BYTES {
                        conn.request_dispatched = true;
                        conn.rx_buf.clear();
                        conn.tx_buf = HTTP_413_RESPONSE.to_vec();
                        conn.tx_offset = 0;
                    } else {
                        conn.rx_buf.extend_from_slice(payload);
                        if is_http_request_complete(&conn.rx_buf) {
                            conn.request_dispatched = true;
                            let req = std::mem::take(&mut conn.rx_buf);
                            self.pending_http_requests
                                .push((now_ns, conn.conn_id, req));
                        }
                    }
                }
                self.queue_tx_chunks(hdr.src_port);
            }
            VSOCK_OP_CREDIT_UPDATE => {
                if let Some(conn) = self.conns.get_mut(&hdr.src_port) {
                    conn.peer_buf_alloc = hdr.buf_alloc;
                    conn.peer_fwd_cnt = hdr.fwd_cnt;
                }
                self.queue_tx_chunks(hdr.src_port);
            }
            VSOCK_OP_CREDIT_REQUEST => {
                if let Some(conn) = self.conns.get(&hdr.src_port) {
                    self.rx_queue.push_back(VsockPacket {
                        src_cid: VSOCK_HOST_CID,
                        dst_cid: conn.peer_cid,
                        src_port: conn.local_port,
                        dst_port: conn.peer_port,
                        op: VSOCK_OP_CREDIT_UPDATE,
                        flags: 0,
                        buf_alloc: HOST_BUF_ALLOC,
                        fwd_cnt: conn.host_fwd_cnt,
                        payload: Vec::new(),
                    });
                } else {
                    self.push_rst(&hdr);
                }
            }
            VSOCK_OP_SHUTDOWN => {
                let remove = if let Some(conn) = self.conns.get_mut(&hdr.src_port) {
                    conn.peer_shutdown |= hdr.flags;
                    conn.host_shutdown_sent && (conn.peer_shutdown & VSOCK_SHUTDOWN_SEND) != 0
                } else {
                    false
                };
                if remove && let Some(conn) = self.conns.remove(&hdr.src_port) {
                    self.conn_ports.remove(&conn.conn_id);
                }
            }
            VSOCK_OP_RST => {
                if let Some(conn) = self.conns.remove(&hdr.src_port) {
                    self.conn_ports.remove(&conn.conn_id);
                    self.pending_http_requests
                        .retain(|&(_, cid, _)| cid != conn.conn_id);
                    self.closed_conns.push(conn.conn_id);
                }
            }
            _ => {}
        }
    }

    fn push_rst(&mut self, hdr: &VsockHdr) {
        self.rx_queue.push_back(VsockPacket {
            src_cid: hdr.dst_cid,
            dst_cid: hdr.src_cid,
            src_port: hdr.dst_port,
            dst_port: hdr.src_port,
            op: VSOCK_OP_RST,
            flags: 0,
            buf_alloc: HOST_BUF_ALLOC,
            fwd_cnt: 0,
            payload: Vec::new(),
        });
    }

    fn queue_tx_chunks(&mut self, peer_port: u32) {
        while self.rx_has_tx_headroom() {
            let Some(conn) = self.conns.get_mut(&peer_port) else {
                return;
            };
            if conn.tx_offset >= conn.tx_buf.len() {
                break;
            }
            let in_flight = conn.tx_cnt.wrapping_sub(conn.peer_fwd_cnt);
            let avail = conn.peer_buf_alloc.saturating_sub(in_flight) as usize;
            if avail == 0 {
                break;
            }
            let rem = conn.tx_buf.len() - conn.tx_offset;
            let chunk_len = rem.min(avail).min(MAX_RX_CHUNK);
            let payload = conn.tx_buf[conn.tx_offset..conn.tx_offset + chunk_len].to_vec();
            conn.tx_offset += chunk_len;
            conn.tx_cnt = conn.tx_cnt.wrapping_add(chunk_len as u32);
            let pkt = VsockPacket {
                src_cid: VSOCK_HOST_CID,
                dst_cid: conn.peer_cid,
                src_port: conn.local_port,
                dst_port: conn.peer_port,
                op: VSOCK_OP_RW,
                flags: 0,
                buf_alloc: HOST_BUF_ALLOC,
                fwd_cnt: conn.host_fwd_cnt,
                payload,
            };
            self.rx_queue.push_back(pkt);
        }
        if !self.rx_has_tx_headroom() {
            return;
        }
        let Some(conn) = self.conns.get_mut(&peer_port) else {
            return;
        };
        if conn.request_dispatched
            && !conn.tx_buf.is_empty()
            && conn.tx_offset == conn.tx_buf.len()
            && !conn.host_shutdown_sent
        {
            conn.host_shutdown_sent = true;
            let pkt = VsockPacket {
                src_cid: VSOCK_HOST_CID,
                dst_cid: conn.peer_cid,
                src_port: conn.local_port,
                dst_port: conn.peer_port,
                op: VSOCK_OP_SHUTDOWN,
                flags: VSOCK_SHUTDOWN_RCV | VSOCK_SHUTDOWN_SEND,
                buf_alloc: HOST_BUF_ALLOC,
                fwd_cnt: conn.host_fwd_cnt,
                payload: Vec::new(),
            };
            self.rx_queue.push_back(pkt);
        }
    }

    fn pump_pending_tx_chunks(&mut self) {
        if !self.rx_has_tx_headroom() {
            return;
        }
        let ports: Vec<u32> = self
            .conns
            .iter()
            .filter_map(|(&port, c)| {
                let pending_data = c.tx_offset < c.tx_buf.len();
                let pending_fin = c.request_dispatched
                    && !c.tx_buf.is_empty()
                    && c.tx_offset == c.tx_buf.len()
                    && !c.host_shutdown_sent;
                (pending_data || pending_fin).then_some(port)
            })
            .collect();
        for port in ports {
            if !self.rx_has_tx_headroom() {
                break;
            }
            self.queue_tx_chunks(port);
        }
    }

    fn flush_rx_ring(
        &mut self,
        ram_base: u64,
        ram: &mut Mapping,
        dirty: &mut Vec<usize>,
    ) -> Result<bool> {
        self.pump_pending_tx_chunks();
        if !self.queues[0].is_valid(QUEUE_NUM_MAX) || self.rx_queue.is_empty() {
            return Ok(false);
        }
        let max_steps = self.queues[0].num;
        let mut raised = false;

        for _ in 0..max_steps {
            self.pump_pending_tx_chunks();
            if self.rx_queue.is_empty() {
                break;
            }
            let avail_idx = read_avail_idx(&self.queues[0], QUEUE_NUM_MAX, ram_base, ram)?;
            if self.queues[0].next_avail == avail_idx {
                break;
            }
            let head = read_avail_head(
                &self.queues[0],
                QUEUE_NUM_MAX,
                self.queues[0].next_avail,
                ram_base,
                ram,
            )?;
            let chain = walk_chain(&self.queues[0], QUEUE_NUM_MAX, head, ram_base, ram)?;
            let cap = writable_capacity(&chain, ram_base, ram)?;

            // Check whether the posted RX buffer can fit the packet (fragmenting
            // `VSOCK_OP_RW` payloads if needed) BEFORE writing any guest RAM.
            let min_need = {
                let pkt = &self.rx_queue[0];
                if pkt.op == VSOCK_OP_RW && !pkt.payload.is_empty() {
                    VSOCK_HDR_LEN + 1
                } else {
                    VSOCK_HDR_LEN + pkt.payload.len()
                }
            };
            if cap < min_need {
                // Undersized RX descriptor: complete with 0 bytes so queue advances.
                self.queues[0].next_avail = self.queues[0].next_avail.wrapping_add(1);
                push_used(&mut self.queues[0], QUEUE_NUM_MAX, head, 0, ram_base, ram, dirty)?;
                raised = true;
                continue;
            }

            let (hdr, payload_chunk) = {
                let pkt = &mut self.rx_queue[0];
                let take = if pkt.op == VSOCK_OP_RW {
                    pkt.payload.len().min(cap - VSOCK_HDR_LEN)
                } else {
                    pkt.payload.len()
                };
                let chunk: Vec<u8> = pkt.payload.drain(..take).collect();
                let h = VsockHdr {
                    src_cid: pkt.src_cid,
                    dst_cid: pkt.dst_cid,
                    src_port: pkt.src_port,
                    dst_port: pkt.dst_port,
                    len: chunk.len() as u32,
                    sock_type: VSOCK_TYPE_STREAM,
                    op: pkt.op,
                    flags: pkt.flags,
                    buf_alloc: pkt.buf_alloc,
                    fwd_cnt: pkt.fwd_cnt,
                };
                (h, chunk)
            };

            let total_len = VSOCK_HDR_LEN + payload_chunk.len();
            let mut raw = Vec::with_capacity(total_len);
            raw.extend_from_slice(&hdr.encode());
            raw.extend_from_slice(&payload_chunk);

            let ok = write_chain_exact(&chain, &raw, ram_base, ram, dirty)?;
            debug_assert!(ok);
            if self.rx_queue[0].payload.is_empty() {
                self.rx_queue.pop_front();
            }
            self.queues[0].next_avail = self.queues[0].next_avail.wrapping_add(1);
            push_used(
                &mut self.queues[0],
                QUEUE_NUM_MAX,
                head,
                total_len as u32,
                ram_base,
                ram,
                dirty,
            )?;
            raised = true;
        }
        if raised {
            self.interrupt_status |= INT_VRING;
        }
        Ok(raised)
    }
}

fn is_http_request_complete(buf: &[u8]) -> bool {
    let Some(hdr_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let body_start = hdr_end + 4;
    let hdr_str = String::from_utf8_lossy(&buf[..hdr_end]);
    let mut content_len = 0usize;
    for line in hdr_str.split("\r\n").skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
            && let Ok(n) = v.trim().parse::<usize>()
        {
            content_len = n;
        }
    }
    body_start
        .checked_add(content_len)
        .is_some_and(|need| buf.len() >= need)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_mmio::VRING_DESC_F_WRITE;

    #[test]
    fn vsock_http_request_response_roundtrip() {
        let mut dev = VirtioVsock::default();
        assert_eq!(dev.read(REG_MAGIC, 4), u64::from(VIRTIO_MMIO_MAGIC));
        assert_eq!(dev.read(REG_VERSION, 4), 2);
        assert_eq!(dev.read(REG_DEVICE_ID, 4), u64::from(VIRTIO_ID_VSOCK));
        assert_eq!(dev.read(REG_CONFIG_BASE, 8), 3);

        let req_hdr = VsockHdr {
            src_cid: 3,
            dst_cid: VSOCK_HOST_CID,
            src_port: 10001,
            dst_port: VSOCK_CONTROL_PORT,
            len: 0,
            sock_type: VSOCK_TYPE_STREAM,
            op: VSOCK_OP_REQUEST,
            flags: 0,
            buf_alloc: 65536,
            fwd_cnt: 0,
        };
        dev.handle_tx_packet(100, &req_hdr.encode());
        assert_eq!(dev.rx_queue.len(), 1);
        assert_eq!(dev.rx_queue.pop_front().unwrap().op, VSOCK_OP_RESPONSE);

        let body = b"GET /meta HTTP/1.1\r\nHost: rewind\r\n\r\n";
        let rw_hdr = VsockHdr {
            src_cid: 3,
            dst_cid: VSOCK_HOST_CID,
            src_port: 10001,
            dst_port: VSOCK_CONTROL_PORT,
            len: body.len() as u32,
            sock_type: VSOCK_TYPE_STREAM,
            op: VSOCK_OP_RW,
            flags: 0,
            buf_alloc: 65536,
            fwd_cnt: 0,
        };
        let mut pkt = rw_hdr.encode().to_vec();
        pkt.extend_from_slice(body);
        dev.handle_tx_packet(200, &pkt);
        let reqs = dev.take_http_requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].0, 200);
        assert_eq!(reqs[0].2, body);

        let snap = dev.snapshot();
        let mut dev2 = VirtioVsock::default();
        dev2.restore(&snap);
        let mut ram = Mapping::anonymous(4096).unwrap();
        let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec();
        dev2.push_http_response(reqs[0].1, resp.clone(), 0, &mut ram)
            .unwrap();
        assert_eq!(dev2.rx_queue.len(), 2);
        assert_eq!(dev2.rx_queue[0].op, VSOCK_OP_RW);
        assert_eq!(dev2.rx_queue[0].payload, resp);
        assert_eq!(dev2.rx_queue[1].op, VSOCK_OP_SHUTDOWN);
    }

    #[test]
    fn short_rx_buffer_fragments_without_wedging_and_overflow_content_length_safe() {
        let mut dev = VirtioVsock::default();
        let mut ram = Mapping::anonymous(65536).unwrap();

        // Configure RX queue (queue 0) with eight small 128-byte buffers (smaller than 44 + 300).
        dev.write(REG_QUEUE_SEL, 0, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_NUM, 8, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_DESC_LOW, 0x1000, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_DRIVER_LOW, 0x2000, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_DEVICE_LOW, 0x3000, 0, 0, &mut ram).unwrap();
        dev.write(REG_QUEUE_READY, 1, 0, 0, &mut ram).unwrap();

        let s = ram.as_mut_slice();
        for i in 0..8u16 {
            let doff = 0x1000 + usize::from(i) * 16;
            let buf = 0x4000u64 + u64::from(i) * 128;
            s[doff..doff + 8].copy_from_slice(&buf.to_le_bytes());
            s[doff + 8..doff + 12].copy_from_slice(&128u32.to_le_bytes());
            s[doff + 12..doff + 14].copy_from_slice(&VRING_DESC_F_WRITE.to_le_bytes());
            let aoff = 0x2004 + usize::from(i) * 2;
            s[aoff..aoff + 2].copy_from_slice(&i.to_le_bytes());
        }
        s[0x2002..0x2004].copy_from_slice(&8u16.to_le_bytes());

        // Open connection 1 and push a 300-byte HTTP response (larger than 128-byte RX buffer).
        let req_hdr = VsockHdr {
            src_cid: 3,
            dst_cid: VSOCK_HOST_CID,
            src_port: 10002,
            dst_port: VSOCK_CONTROL_PORT,
            len: 0,
            sock_type: VSOCK_TYPE_STREAM,
            op: VSOCK_OP_REQUEST,
            flags: 0,
            buf_alloc: 65536,
            fwd_cnt: 0,
        };
        dev.handle_tx_packet(100, &req_hdr.encode());
        let conn_id = dev.conns.values().next().unwrap().conn_id;
        let big_resp = vec![b'X'; 300];
        let out = dev
            .push_http_response(conn_id, big_resp, 0, &mut ram)
            .unwrap();
        assert!(out.woke);
        assert!(out.irq_level);
        assert!(
            dev.rx_queue.is_empty(),
            "RX queue wedged instead of fragmenting to fit 128-byte RX buffers: {} left",
            dev.rx_queue.len()
        );

        // Huge Content-Length must not panic.
        assert!(!is_http_request_complete(
            b"POST /x HTTP/1.1\r\nContent-Length: 18446744073709551615\r\n\r\n"
        ));

        // Oversized request (> MAX_REQ_BYTES) emits 413 instead of hanging.
        let req_hdr2 = VsockHdr {
            src_port: 10003,
            ..req_hdr
        };
        dev.handle_tx_packet(110, &req_hdr2.encode());
        let _ = dev.rx_queue.pop_front(); // RESPONSE
        let chunk = vec![b'A'; 40_000];
        let rw_hdr = VsockHdr {
            src_port: 10003,
            op: VSOCK_OP_RW,
            len: chunk.len() as u32,
            ..req_hdr2
        };
        let mut pkt = rw_hdr.encode().to_vec();
        pkt.extend_from_slice(&chunk);
        dev.handle_tx_packet(111, &pkt);
        dev.handle_tx_packet(112, &pkt); // 80_000 > 65_536 -> 413!
        assert!(
            dev.rx_queue
                .iter()
                .any(|p| p.op == VSOCK_OP_RW && p.payload.starts_with(b"HTTP/1.1 413"))
        );

        // VSOCK_OP_RST reports closed_conns so ControlPlane prunes vsock_barriers.
        let rst_hdr = VsockHdr {
            src_port: 10003,
            op: VSOCK_OP_RST,
            len: 0,
            ..req_hdr2
        };
        dev.handle_tx_packet(113, &rst_hdr.encode());
        assert!(!dev.take_closed_conns().is_empty());
    }

    #[test]
    fn virtio_vsock_bounds_rx_queue_and_applies_tx_backpressure() {
        let mut ram = Mapping::anonymous(256 * 1024).unwrap();
        let mut dev = VirtioVsock::default();

        // Configure TX queue (queue 1) with 64 descriptors, RX queue (queue 0) with 64 descriptors.
        for (q, desc, avail, used) in [
            (0u32, 0x1000u64, 0x2000u64, 0x3000u64),
            (1u32, 0x4000u64, 0x5000u64, 0x6000u64),
        ] {
            dev.write(REG_QUEUE_SEL, u64::from(q), 0, 0, &mut ram).unwrap();
            dev.write(REG_QUEUE_NUM, 64, 0, 0, &mut ram).unwrap();
            dev.write(REG_QUEUE_DESC_LOW, desc, 0, 0, &mut ram).unwrap();
            dev.write(REG_QUEUE_DRIVER_LOW, avail, 0, 0, &mut ram).unwrap();
            dev.write(REG_QUEUE_DEVICE_LOW, used, 0, 0, &mut ram).unwrap();
            dev.write(REG_QUEUE_READY, 1, 0, 0, &mut ram).unwrap();
        }

        // Write a bogus-port REQUEST packet into guest RAM at 0x10000 (triggers RST into rx_queue).
        let bad_req = VsockHdr {
            src_cid: VSOCK_DEFAULT_GUEST_CID,
            dst_cid: VSOCK_HOST_CID,
            src_port: 20000,
            dst_port: 9999,
            len: 0,
            sock_type: VSOCK_TYPE_STREAM,
            op: VSOCK_OP_REQUEST,
            flags: 0,
            buf_alloc: 65536,
            fwd_cnt: 0,
        }
        .encode();
        ram.as_mut_slice()[0x10000..0x10000 + VSOCK_HDR_LEN].copy_from_slice(&bad_req);

        // Flood 400 TX kicks without posting any RX buffers: rx_queue must stop at MAX_RX_QUEUE_PACKETS.
        let mut avail_idx = 0u16;
        for round in 0..8 {
            for i in 0..50u16 {
                let slot = (avail_idx % 64) as usize;
                let s = ram.as_mut_slice();
                let d_off = 0x4000 + slot * 16;
                s[d_off..d_off + 8].copy_from_slice(&0x10000u64.to_le_bytes());
                s[d_off + 8..d_off + 12].copy_from_slice(&(VSOCK_HDR_LEN as u32).to_le_bytes());
                s[d_off + 12..d_off + 14].copy_from_slice(&0u16.to_le_bytes());
                let a_off = 0x5000 + 4 + slot * 2;
                s[a_off..a_off + 2].copy_from_slice(&(slot as u16).to_le_bytes());
                avail_idx = avail_idx.wrapping_add(1);
                let _ = (round, i);
            }
            ram.as_mut_slice()[0x5002..0x5004].copy_from_slice(&avail_idx.to_le_bytes());
            dev.write(REG_QUEUE_NOTIFY, 1, 100 + round, 0, &mut ram).unwrap();
        }
        assert_eq!(
            dev.rx_queue.len(),
            MAX_RX_QUEUE_PACKETS,
            "rx_queue must be capped at MAX_RX_QUEUE_PACKETS under TX flood"
        );
        assert!(
            dev.queues[1].next_avail < avail_idx,
            "excess TX descriptors must remain unconsumed as VirtIO backpressure"
        );
        assert!(dev.snapshot().validate().is_ok());

        // Posting RX descriptors and kicking queue 0 drains rx_queue and resumes TX.
        let before_tx = dev.queues[1].next_avail;
        let s = ram.as_mut_slice();
        for i in 0..16u16 {
            let d_off = 0x1000 + (i as usize) * 16;
            let buf = 0x20000 + u64::from(i) * 128;
            s[d_off..d_off + 8].copy_from_slice(&buf.to_le_bytes());
            s[d_off + 8..d_off + 12].copy_from_slice(&128u32.to_le_bytes());
            s[d_off + 12..d_off + 14].copy_from_slice(&VRING_DESC_F_WRITE.to_le_bytes());
            let a_off = 0x2000 + 4 + (i as usize) * 2;
            s[a_off..a_off + 2].copy_from_slice(&i.to_le_bytes());
        }
        s[0x2002..0x2004].copy_from_slice(&16u16.to_le_bytes());
        dev.write(REG_QUEUE_NOTIFY, 0, 200, 0, &mut ram).unwrap();
        assert!(
            dev.queues[1].next_avail > before_tx,
            "backpressured TX descriptors must resume once RX drains"
        );
    }
}
