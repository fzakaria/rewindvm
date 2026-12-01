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

const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976;
const VIRTIO_MMIO_VERSION: u32 = 2;
const VIRTIO_ID_VSOCK: u32 = 19;
const VIRTIO_VENDOR_ID: u32 = 0x5257_4e44;

const VIRTIO_VSOCK_F_STREAM: u32 = 1 << 0;
const VIRTIO_F_VERSION_1_HIGH: u32 = 1 << 0;

const QUEUE_NUM_MAX: u32 = 64;
const INT_VRING: u32 = 1 << 0;

const VRING_DESC_F_NEXT: u16 = 1 << 0;
const VRING_DESC_F_WRITE: u16 = 1 << 1;

// VirtIO-MMIO v2 register offsets.
const REG_MAGIC: u16 = 0x000;
const REG_VERSION: u16 = 0x004;
const REG_DEVICE_ID: u16 = 0x008;
const REG_VENDOR_ID: u16 = 0x00c;
const REG_DEVICE_FEATURES: u16 = 0x010;
const REG_DEVICE_FEATURES_SEL: u16 = 0x014;
const REG_DRIVER_FEATURES: u16 = 0x020;
const REG_DRIVER_FEATURES_SEL: u16 = 0x024;
const REG_QUEUE_SEL: u16 = 0x030;
const REG_QUEUE_NUM_MAX: u16 = 0x034;
const REG_QUEUE_NUM: u16 = 0x038;
const REG_QUEUE_READY: u16 = 0x044;
const REG_QUEUE_NOTIFY: u16 = 0x050;
const REG_INTERRUPT_STATUS: u16 = 0x060;
const REG_INTERRUPT_ACK: u16 = 0x064;
const REG_STATUS: u16 = 0x070;
const REG_QUEUE_DESC_LOW: u16 = 0x080;
const REG_QUEUE_DESC_HIGH: u16 = 0x084;
const REG_QUEUE_DRIVER_LOW: u16 = 0x090;
const REG_QUEUE_DRIVER_HIGH: u16 = 0x094;
const REG_QUEUE_DEVICE_LOW: u16 = 0x0a0;
const REG_QUEUE_DEVICE_HIGH: u16 = 0x0a4;
const REG_CONFIG_GENERATION: u16 = 0x0fc;
const REG_CONFIG_BASE: u16 = 0x100;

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
const DEFAULT_PEER_BUF_ALLOC: u32 = 64 * 1024;
const MAX_RX_CHUNK: usize = 4096;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct VringState {
    num: u32,
    ready: bool,
    desc_addr: u64,
    driver_addr: u64,
    device_addr: u64,
    next_avail: u16,
    next_used: u16,
}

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
}

/// Outcome of a `virtio-vsock` MMIO write or host response push.
#[derive(Clone, Debug, Default)]
pub struct VsockWriteOutcome {
    pub irq_level: bool,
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
        for (dst, src) in self.queues.iter_mut().zip(snap.queues.iter()) {
            *dst = src.clone();
        }
        self.next_conn_id = snap.next_conn_id;
        self.conns = snap.conns.clone();
        self.conn_ports = snap.conn_ports.clone();
        self.rx_queue = snap.rx_queue.clone();
        self.pending_http_requests = snap.pending_http_requests.clone();
    }

    /// Returns whether the VirtIO-MMIO interrupt line is currently asserted.
    pub fn irq_pending(&self) -> bool {
        self.interrupt_status != 0
    }

    /// Drains all completed HTTP requests emitted during the slice.
    pub fn take_http_requests(&mut self) -> Vec<(u64, u64, Vec<u8>)> {
        std::mem::take(&mut self.pending_http_requests)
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
            return Ok(VsockWriteOutcome::default());
        };
        if let Some(conn) = self.conns.get_mut(&peer_port) {
            conn.tx_buf = resp_bytes;
            conn.tx_offset = 0;
        }
        self.queue_tx_chunks(peer_port);
        let was_pending = self.irq_pending();
        self.flush_rx_ring(ram_base, ram, &mut dirty_pages)?;
        Ok(VsockWriteOutcome {
            irq_level: !was_pending && self.irq_pending(),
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
            REG_QUEUE_NOTIFY => {
                if v == 1 {
                    self.process_tx(now_ns, ram_base, ram, &mut dirty_pages)?;
                    self.flush_rx_ring(ram_base, ram, &mut dirty_pages)?;
                } else if v == 0 {
                    self.flush_rx_ring(ram_base, ram, &mut dirty_pages)?;
                }
            }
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
            dirty_pages,
        })
    }

    fn reset(&mut self) {
        self.status = 0;
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.queue_sel = 0;
        self.interrupt_status = 0;
        for q in &mut self.queues {
            *q = VringState::default();
        }
        self.conns.clear();
        self.conn_ports.clear();
        self.rx_queue.clear();
        self.pending_http_requests.clear();
    }

    fn process_tx(
        &mut self,
        now_ns: u64,
        ram_base: u64,
        ram: &mut Mapping,
        dirty: &mut Vec<usize>,
    ) -> Result<()> {
        let q = &self.queues[1];
        if !q.ready || q.num == 0 {
            return Ok(());
        }
        let q_num = q.num as u16;
        let desc_addr = q.desc_addr;
        let driver_addr = q.driver_addr;
        let device_addr = q.device_addr;

        let mut raised = false;
        loop {
            let avail_idx = read_u16(ram, ram_base, driver_addr + 2)?;
            if self.queues[1].next_avail == avail_idx {
                break;
            }
            let ring_slot = self.queues[1].next_avail % q_num;
            let head = read_u16(ram, ram_base, driver_addr + 4 + u64::from(ring_slot) * 2)?;
            self.queues[1].next_avail = self.queues[1].next_avail.wrapping_add(1);

            let pkt = read_desc_chain(ram, ram_base, desc_addr, q_num, head)?;
            self.handle_tx_packet(now_ns, &pkt);

            let used_idx = self.queues[1].next_used;
            let used_slot = used_idx % q_num;
            let elem_addr = device_addr + 4 + u64::from(used_slot) * 8;
            write_u32(ram, ram_base, elem_addr, u32::from(head), dirty)?;
            write_u32(ram, ram_base, elem_addr + 4, 0, dirty)?;
            let next_used = used_idx.wrapping_add(1);
            self.queues[1].next_used = next_used;
            write_u16(ram, ram_base, device_addr + 2, next_used, dirty)?;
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
        let payload_len = hdr.len as usize;
        let payload = raw
            .get(VSOCK_HDR_LEN..VSOCK_HDR_LEN.saturating_add(payload_len))
            .unwrap_or(&[]);

        if hdr.sock_type != VSOCK_TYPE_STREAM
            || hdr.dst_cid != VSOCK_HOST_CID
            || hdr.dst_port != VSOCK_CONTROL_PORT
        {
            if hdr.op != VSOCK_OP_RST {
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
            return;
        }

        match hdr.op {
            VSOCK_OP_REQUEST => {
                self.next_conn_id += 1;
                let conn_id = self.next_conn_id;
                if let Some(old) = self.conns.remove(&hdr.src_port) {
                    self.conn_ports.remove(&old.conn_id);
                }
                self.conn_ports.insert(conn_id, hdr.src_port);
                self.conns.insert(
                    hdr.src_port,
                    VsockConn {
                        conn_id,
                        peer_cid: hdr.src_cid,
                        peer_port: hdr.src_port,
                        local_port: hdr.dst_port,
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
                    let room = MAX_REQ_BYTES.saturating_sub(conn.rx_buf.len());
                    let take = payload.len().min(room);
                    conn.rx_buf.extend_from_slice(&payload[..take]);
                    if is_http_request_complete(&conn.rx_buf) {
                        conn.request_dispatched = true;
                        let req = std::mem::take(&mut conn.rx_buf);
                        self.pending_http_requests
                            .push((now_ns, conn.conn_id, req));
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
        let Some(conn) = self.conns.get_mut(&peer_port) else {
            return;
        };
        while conn.tx_offset < conn.tx_buf.len() {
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
            self.rx_queue.push_back(VsockPacket {
                src_cid: VSOCK_HOST_CID,
                dst_cid: conn.peer_cid,
                src_port: conn.local_port,
                dst_port: conn.peer_port,
                op: VSOCK_OP_RW,
                flags: 0,
                buf_alloc: HOST_BUF_ALLOC,
                fwd_cnt: conn.host_fwd_cnt,
                payload,
            });
        }
        if conn.request_dispatched
            && !conn.tx_buf.is_empty()
            && conn.tx_offset == conn.tx_buf.len()
            && !conn.host_shutdown_sent
        {
            conn.host_shutdown_sent = true;
            self.rx_queue.push_back(VsockPacket {
                src_cid: VSOCK_HOST_CID,
                dst_cid: conn.peer_cid,
                src_port: conn.local_port,
                dst_port: conn.peer_port,
                op: VSOCK_OP_SHUTDOWN,
                flags: VSOCK_SHUTDOWN_RCV | VSOCK_SHUTDOWN_SEND,
                buf_alloc: HOST_BUF_ALLOC,
                fwd_cnt: conn.host_fwd_cnt,
                payload: Vec::new(),
            });
        }
    }

    fn flush_rx_ring(
        &mut self,
        ram_base: u64,
        ram: &mut Mapping,
        dirty: &mut Vec<usize>,
    ) -> Result<()> {
        let q = &self.queues[0];
        if !q.ready || q.num == 0 || self.rx_queue.is_empty() {
            return Ok(());
        }
        let q_num = q.num as u16;
        let desc_addr = q.desc_addr;
        let driver_addr = q.driver_addr;
        let device_addr = q.device_addr;

        let mut raised = false;
        while let Some(pkt) = self.rx_queue.front() {
            let avail_idx = read_u16(ram, ram_base, driver_addr + 2)?;
            if self.queues[0].next_avail == avail_idx {
                break;
            }
            let ring_slot = self.queues[0].next_avail % q_num;
            let head = read_u16(ram, ram_base, driver_addr + 4 + u64::from(ring_slot) * 2)?;

            let total_len = VSOCK_HDR_LEN + pkt.payload.len();
            let hdr = VsockHdr {
                src_cid: pkt.src_cid,
                dst_cid: pkt.dst_cid,
                src_port: pkt.src_port,
                dst_port: pkt.dst_port,
                len: pkt.payload.len() as u32,
                sock_type: VSOCK_TYPE_STREAM,
                op: pkt.op,
                flags: pkt.flags,
                buf_alloc: pkt.buf_alloc,
                fwd_cnt: pkt.fwd_cnt,
            };
            let mut raw = Vec::with_capacity(total_len);
            raw.extend_from_slice(&hdr.encode());
            raw.extend_from_slice(&pkt.payload);

            let written = write_desc_chain(ram, ram_base, desc_addr, q_num, head, &raw, dirty)?;
            if written < total_len {
                break;
            }
            self.rx_queue.pop_front();
            self.queues[0].next_avail = self.queues[0].next_avail.wrapping_add(1);

            let used_idx = self.queues[0].next_used;
            let used_slot = used_idx % q_num;
            let elem_addr = device_addr + 4 + u64::from(used_slot) * 8;
            write_u32(ram, ram_base, elem_addr, u32::from(head), dirty)?;
            write_u32(ram, ram_base, elem_addr + 4, written as u32, dirty)?;
            let next_used = used_idx.wrapping_add(1);
            self.queues[0].next_used = next_used;
            write_u16(ram, ram_base, device_addr + 2, next_used, dirty)?;
            raised = true;
        }
        if raised {
            self.interrupt_status |= INT_VRING;
        }
        Ok(())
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
    buf.len() >= body_start + content_len
}

fn set_low(
    queues: &mut [VringState; 3],
    sel: u32,
    field: impl FnOnce(&mut VringState) -> &mut u64,
    v: u32,
) {
    if let Some(q) = queues.get_mut(sel as usize) {
        let f = field(q);
        *f = (*f & !0xffff_ffff) | u64::from(v);
    }
}

fn set_high(
    queues: &mut [VringState; 3],
    sel: u32,
    field: impl FnOnce(&mut VringState) -> &mut u64,
    v: u32,
) {
    if let Some(q) = queues.get_mut(sel as usize) {
        let f = field(q);
        *f = (*f & 0xffff_ffff) | (u64::from(v) << 32);
    }
}

fn gpa_slice_mut(
    ram: &mut Mapping,
    ram_base: u64,
    gpa: u64,
    len: usize,
) -> Result<&mut [u8]> {
    let off = gpa
        .checked_sub(ram_base)
        .ok_or_else(|| anyhow::anyhow!("virtio-vsock GPA {gpa:#x} below ram_base {ram_base:#x}"))?;
    let off = usize::try_from(off)?;
    let end = off
        .checked_add(len)
        .ok_or_else(|| anyhow::anyhow!("virtio-vsock GPA range overflow"))?;
    let slice = ram.as_mut_slice();
    if end > slice.len() {
        bail!("virtio-vsock GPA {gpa:#x}+{len} out of RAM bounds");
    }
    Ok(&mut slice[off..end])
}

fn gpa_slice(ram: &Mapping, ram_base: u64, gpa: u64, len: usize) -> Result<&[u8]> {
    let off = gpa
        .checked_sub(ram_base)
        .ok_or_else(|| anyhow::anyhow!("virtio-vsock GPA {gpa:#x} below ram_base {ram_base:#x}"))?;
    let off = usize::try_from(off)?;
    let end = off
        .checked_add(len)
        .ok_or_else(|| anyhow::anyhow!("virtio-vsock GPA range overflow"))?;
    let slice = ram.as_slice();
    if end > slice.len() {
        bail!("virtio-vsock GPA {gpa:#x}+{len} out of RAM bounds");
    }
    Ok(&slice[off..end])
}

fn read_u16(ram: &Mapping, ram_base: u64, gpa: u64) -> Result<u16> {
    let b = gpa_slice(ram, ram_base, gpa, 2)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn record_dirty(dirty: &mut Vec<usize>, ram_base: u64, gpa: u64, len: usize) {
    if len == 0 {
        return;
    }
    let off = (gpa - ram_base) as usize;
    let first = off / 4096;
    let last = (off + len - 1) / 4096;
    dirty.extend(first..=last);
}

fn write_u16(
    ram: &mut Mapping,
    ram_base: u64,
    gpa: u64,
    v: u16,
    dirty: &mut Vec<usize>,
) -> Result<()> {
    gpa_slice_mut(ram, ram_base, gpa, 2)?.copy_from_slice(&v.to_le_bytes());
    record_dirty(dirty, ram_base, gpa, 2);
    Ok(())
}

fn write_u32(
    ram: &mut Mapping,
    ram_base: u64,
    gpa: u64,
    v: u32,
    dirty: &mut Vec<usize>,
) -> Result<()> {
    gpa_slice_mut(ram, ram_base, gpa, 4)?.copy_from_slice(&v.to_le_bytes());
    record_dirty(dirty, ram_base, gpa, 4);
    Ok(())
}

struct Desc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

fn read_desc(ram: &Mapping, ram_base: u64, desc_addr: u64, idx: u16) -> Result<Desc> {
    let b = gpa_slice(ram, ram_base, desc_addr + u64::from(idx) * 16, 16)?;
    Ok(Desc {
        addr: u64::from_le_bytes(b[0..8].try_into()?),
        len: u32::from_le_bytes(b[8..12].try_into()?),
        flags: u16::from_le_bytes(b[12..14].try_into()?),
        next: u16::from_le_bytes(b[14..16].try_into()?),
    })
}

fn read_desc_chain(
    ram: &Mapping,
    ram_base: u64,
    desc_addr: u64,
    q_num: u16,
    head: u16,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut idx = head;
    for _ in 0..q_num {
        let d = read_desc(ram, ram_base, desc_addr, idx)?;
        if (d.flags & VRING_DESC_F_WRITE) == 0 && d.len > 0 {
            out.extend_from_slice(gpa_slice(ram, ram_base, d.addr, d.len as usize)?);
        }
        if (d.flags & VRING_DESC_F_NEXT) == 0 {
            break;
        }
        idx = d.next;
    }
    Ok(out)
}

fn write_desc_chain(
    ram: &mut Mapping,
    ram_base: u64,
    desc_addr: u64,
    q_num: u16,
    head: u16,
    data: &[u8],
    dirty: &mut Vec<usize>,
) -> Result<usize> {
    let mut off = 0usize;
    let mut idx = head;
    for _ in 0..q_num {
        let d = read_desc(ram, ram_base, desc_addr, idx)?;
        if (d.flags & VRING_DESC_F_WRITE) != 0 && d.len > 0 && off < data.len() {
            let take = (d.len as usize).min(data.len() - off);
            gpa_slice_mut(ram, ram_base, d.addr, take)?
                .copy_from_slice(&data[off..off + take]);
            record_dirty(dirty, ram_base, d.addr, take);
            off += take;
        }
        if (d.flags & VRING_DESC_F_NEXT) == 0 {
            break;
        }
        idx = d.next;
    }
    Ok(off)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vsock_http_request_response_roundtrip() {
        let mut dev = VirtioVsock::new(3);
        assert_eq!(dev.read(REG_MAGIC, 4), u64::from(VIRTIO_MMIO_MAGIC));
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
}
