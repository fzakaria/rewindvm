//! VirtIO-MMIO v2 `virtio-gpu` 2D framebuffer device.
//!
//! Replaces the custom paravirtual framebuffer (`rewind-fb.patch` /
//! `simple-framebuffer`) with a standard VirtIO-MMIO v2 2D GPU (`DEVICE_ID = 16`).
//! Linux's mainline `virtio-gpu` DRM driver (plus `DRM_FBDEV_EMULATION`) exposes
//! `/dev/dri/card0` and `/dev/fb0`, and [`VirtioGpu::read_framebuffer`] returns
//! the active scanout in `XRGB8888` (`bgr0`) byte order for screenshots and
//! deterministic video capture.

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::FramebufferInfo;
use crate::memory::Mapping;

const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976;
const VIRTIO_MMIO_VERSION: u32 = 2;
const VIRTIO_ID_GPU: u32 = 16;
const VIRTIO_VENDOR_ID: u32 = 0x5257_4e44;

const VIRTIO_F_VERSION_1_HIGH: u32 = 1 << 0;

const QUEUE_NUM_MAX: u32 = 64;
const INT_VRING: u32 = 1 << 0;

const VRING_DESC_F_NEXT: u16 = 1 << 0;
const VRING_DESC_F_WRITE: u16 = 1 << 1;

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
const REG_SHM_LEN_LOW: u16 = 0x0b0;
const REG_SHM_LEN_HIGH: u16 = 0x0b4;
const REG_CONFIG_GENERATION: u16 = 0x0fc;
const REG_CONFIG_BASE: u16 = 0x100;

const CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const CMD_RESOURCE_UNREF: u32 = 0x0102;
const CMD_SET_SCANOUT: u32 = 0x0103;
const CMD_RESOURCE_FLUSH: u32 = 0x0104;
const CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;

const RESP_OK_NODATA: u32 = 0x1100;
const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const RESP_ERR_UNSPEC: u32 = 0x1200;

const GPU_CTRL_HDR_LEN: usize = 24;
const MAX_SCANOUT_BYTES: usize = 16 << 20;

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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct GpuResource {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    backing: Vec<(u64, u32)>,
}

/// Outcome of a `virtio-gpu` MMIO write.
#[derive(Clone, Debug, Default)]
pub struct GpuWriteOutcome {
    pub irq_level: bool,
    pub dirty_pages: Vec<usize>,
}

/// Complete serializable state of [`VirtioGpu`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtioGpuSnapshot {
    width: u32,
    height: u32,
    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    interrupt_status: u32,
    queues: Vec<VringState>,
    resources: BTreeMap<u32, GpuResource>,
    scanout_resource: u32,
    scanout_fb: Vec<u8>,
}

/// VirtIO-MMIO v2 `virtio-gpu` 2D device.
#[derive(Clone, Debug)]
pub struct VirtioGpu {
    width: u32,
    height: u32,
    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    interrupt_status: u32,
    /// Queue 0 = controlq, Queue 1 = cursorq.
    queues: [VringState; 2],
    resources: BTreeMap<u32, GpuResource>,
    scanout_resource: u32,
    scanout_fb: Vec<u8>,
}

impl Default for VirtioGpu {
    fn default() -> Self {
        Self::new(1280, 720)
    }
}

impl VirtioGpu {
    /// Creates a new `virtio-gpu` 2D device with the given display dimensions.
    pub fn new(width: u32, height: u32) -> Self {
        let len = (width as usize).saturating_mul(height as usize).saturating_mul(4);
        Self {
            width,
            height,
            status: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            interrupt_status: 0,
            queues: [VringState::default(), VringState::default()],
            resources: BTreeMap::new(),
            scanout_resource: 0,
            scanout_fb: vec![0u8; len],
        }
    }

    /// Captures a deterministic snapshot of the device state.
    pub fn snapshot(&self) -> VirtioGpuSnapshot {
        VirtioGpuSnapshot {
            width: self.width,
            height: self.height,
            status: self.status,
            device_features_sel: self.device_features_sel,
            driver_features_sel: self.driver_features_sel,
            driver_features: self.driver_features,
            queue_sel: self.queue_sel,
            interrupt_status: self.interrupt_status,
            queues: self.queues.to_vec(),
            resources: self.resources.clone(),
            scanout_resource: self.scanout_resource,
            scanout_fb: self.scanout_fb.clone(),
        }
    }

    /// Restores device state from a snapshot.
    pub fn restore(&mut self, snap: &VirtioGpuSnapshot) {
        self.width = snap.width;
        self.height = snap.height;
        self.status = snap.status;
        self.device_features_sel = snap.device_features_sel;
        self.driver_features_sel = snap.driver_features_sel;
        self.driver_features = snap.driver_features;
        self.queue_sel = snap.queue_sel;
        self.interrupt_status = snap.interrupt_status;
        for (dst, src) in self.queues.iter_mut().zip(snap.queues.iter()) {
            *dst = src.clone();
        }
        self.resources = snap.resources.clone();
        self.scanout_resource = snap.scanout_resource;
        self.scanout_fb = snap.scanout_fb.clone();
    }

    /// Returns the active scanout geometry and `XRGB8888` (`bgr0`) pixels.
    pub fn read_framebuffer(&self) -> (FramebufferInfo, Vec<u8>) {
        let stride = self.width.saturating_mul(4);
        let size = stride.saturating_mul(self.height);
        (
            FramebufferInfo {
                addr: 0,
                width: self.width,
                height: self.height,
                stride,
                size,
            },
            self.scanout_fb.clone(),
        )
    }

    /// Reads a VirtIO-MMIO register at `offset`.
    pub fn read(&self, offset: u16, size: usize) -> u64 {
        if offset >= REG_CONFIG_BASE {
            let mut cfg = [0u8; 16];
            // events_read = 0, events_clear = 0, num_scanouts = 1, num_capsets = 0
            cfg[8..12].copy_from_slice(&1u32.to_le_bytes());
            let cfg_off = usize::from(offset - REG_CONFIG_BASE);
            let mut val = 0u64;
            for i in 0..size.min(8) {
                if let Some(&b) = cfg.get(cfg_off + i) {
                    val |= u64::from(b) << (i * 8);
                }
            }
            return val;
        }

        let val = match offset {
            REG_MAGIC => VIRTIO_MMIO_MAGIC,
            REG_VERSION => VIRTIO_MMIO_VERSION,
            REG_DEVICE_ID => VIRTIO_ID_GPU,
            REG_VENDOR_ID => VIRTIO_VENDOR_ID,
            REG_DEVICE_FEATURES => match self.device_features_sel {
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
        ram_base: u64,
        ram: &mut Mapping,
    ) -> Result<GpuWriteOutcome> {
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
                if v < 2 {
                    self.process_queue(v as usize, ram_base, ram, &mut dirty_pages)?;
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
        Ok(GpuWriteOutcome {
            irq_level: self.interrupt_status != 0,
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
        self.resources.clear();
        self.scanout_resource = 0;
        self.scanout_fb.fill(0);
    }

    fn process_queue(
        &mut self,
        qidx: usize,
        ram_base: u64,
        ram: &mut Mapping,
        dirty: &mut Vec<usize>,
    ) -> Result<()> {
        let q = &self.queues[qidx];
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
            if self.queues[qidx].next_avail == avail_idx {
                break;
            }
            let ring_slot = self.queues[qidx].next_avail % q_num;
            let head = read_u16(ram, ram_base, driver_addr + 4 + u64::from(ring_slot) * 2)?;
            self.queues[qidx].next_avail = self.queues[qidx].next_avail.wrapping_add(1);

            let req = read_desc_chain(ram, ram_base, desc_addr, q_num, head)?;
            let resp = if qidx == 0 {
                self.handle_control(&req, ram_base, ram)
            } else {
                ctrl_hdr(RESP_OK_NODATA)
            };
            let written = write_desc_chain(ram, ram_base, desc_addr, q_num, head, &resp, dirty)?;

            let used_idx = self.queues[qidx].next_used;
            let used_slot = used_idx % q_num;
            let elem_addr = device_addr + 4 + u64::from(used_slot) * 8;
            write_u32(ram, ram_base, elem_addr, u32::from(head), dirty)?;
            write_u32(ram, ram_base, elem_addr + 4, written as u32, dirty)?;
            let next_used = used_idx.wrapping_add(1);
            self.queues[qidx].next_used = next_used;
            write_u16(ram, ram_base, device_addr + 2, next_used, dirty)?;
            raised = true;
        }
        if raised {
            self.interrupt_status |= INT_VRING;
        }
        Ok(())
    }

    fn handle_control(&mut self, req: &[u8], ram_base: u64, ram: &Mapping) -> Vec<u8> {
        if req.len() < GPU_CTRL_HDR_LEN {
            return ctrl_hdr(RESP_ERR_UNSPEC);
        }
        let cmd = u32::from_le_bytes([req[0], req[1], req[2], req[3]]);
        match cmd {
            CMD_GET_DISPLAY_INFO => {
                // 24-byte ctrl_hdr + 16 * 24-byte display_one
                let mut out = vec![0u8; GPU_CTRL_HDR_LEN + 16 * 24];
                out[0..4].copy_from_slice(&RESP_OK_DISPLAY_INFO.to_le_bytes());
                let p = GPU_CTRL_HDR_LEN;
                // rect: x=0, y=0, width, height; enabled=1, flags=0
                out[p + 8..p + 12].copy_from_slice(&self.width.to_le_bytes());
                out[p + 12..p + 16].copy_from_slice(&self.height.to_le_bytes());
                out[p + 16..p + 20].copy_from_slice(&1u32.to_le_bytes());
                out
            }
            CMD_RESOURCE_CREATE_2D if req.len() >= GPU_CTRL_HDR_LEN + 16 => {
                let b = &req[GPU_CTRL_HDR_LEN..];
                let res_id = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                let width = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
                let height = u32::from_le_bytes([b[12], b[13], b[14], b[15]]);
                let size = (width as usize).saturating_mul(height as usize).saturating_mul(4);
                if res_id == 0 || size == 0 || size > MAX_SCANOUT_BYTES {
                    return ctrl_hdr(RESP_ERR_UNSPEC);
                }
                self.resources.insert(
                    res_id,
                    GpuResource {
                        width,
                        height,
                        pixels: vec![0u8; size],
                        backing: Vec::new(),
                    },
                );
                ctrl_hdr(RESP_OK_NODATA)
            }
            CMD_RESOURCE_UNREF if req.len() >= GPU_CTRL_HDR_LEN + 4 => {
                let res_id = u32::from_le_bytes([req[24], req[25], req[26], req[27]]);
                self.resources.remove(&res_id);
                if self.scanout_resource == res_id {
                    self.scanout_resource = 0;
                }
                ctrl_hdr(RESP_OK_NODATA)
            }
            CMD_SET_SCANOUT if req.len() >= GPU_CTRL_HDR_LEN + 24 => {
                let b = &req[GPU_CTRL_HDR_LEN..];
                let scanout_id = u32::from_le_bytes([b[16], b[17], b[18], b[19]]);
                let res_id = u32::from_le_bytes([b[20], b[21], b[22], b[23]]);
                if scanout_id == 0 {
                    self.scanout_resource = res_id;
                }
                ctrl_hdr(RESP_OK_NODATA)
            }
            CMD_RESOURCE_ATTACH_BACKING if req.len() >= GPU_CTRL_HDR_LEN + 8 => {
                let b = &req[GPU_CTRL_HDR_LEN..];
                let res_id = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                let nr_entries = u32::from_le_bytes([b[4], b[5], b[6], b[7]]) as usize;
                let entries_start = GPU_CTRL_HDR_LEN + 8;
                if req.len() < entries_start + nr_entries.saturating_mul(16) {
                    return ctrl_hdr(RESP_ERR_UNSPEC);
                }
                let Some(res) = self.resources.get_mut(&res_id) else {
                    return ctrl_hdr(RESP_ERR_UNSPEC);
                };
                res.backing.clear();
                for i in 0..nr_entries {
                    let e = &req[entries_start + i * 16..];
                    let addr = u64::from_le_bytes(e[0..8].try_into().unwrap_or([0; 8]));
                    let len = u32::from_le_bytes(e[8..12].try_into().unwrap_or([0; 4]));
                    res.backing.push((addr, len));
                }
                ctrl_hdr(RESP_OK_NODATA)
            }
            CMD_RESOURCE_DETACH_BACKING if req.len() >= GPU_CTRL_HDR_LEN + 4 => {
                let res_id = u32::from_le_bytes([req[24], req[25], req[26], req[27]]);
                if let Some(res) = self.resources.get_mut(&res_id) {
                    res.backing.clear();
                }
                ctrl_hdr(RESP_OK_NODATA)
            }
            CMD_TRANSFER_TO_HOST_2D if req.len() >= GPU_CTRL_HDR_LEN + 32 => {
                let b = &req[GPU_CTRL_HDR_LEN..];
                let rx = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                let ry = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
                let rw = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
                let rh = u32::from_le_bytes([b[12], b[13], b[14], b[15]]);
                let offset = u64::from_le_bytes([b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23]]);
                let res_id = u32::from_le_bytes([b[24], b[25], b[26], b[27]]);
                let Some(res) = self.resources.get_mut(&res_id) else {
                    return ctrl_hdr(RESP_ERR_UNSPEC);
                };
                transfer_2d(res, (rx, ry, rw, rh), offset, ram_base, ram);
                ctrl_hdr(RESP_OK_NODATA)
            }
            CMD_RESOURCE_FLUSH if req.len() >= GPU_CTRL_HDR_LEN + 24 => {
                let res_id = u32::from_le_bytes([req[40], req[41], req[42], req[43]]);
                if res_id == self.scanout_resource
                    && let Some(res) = self.resources.get(&res_id)
                    && res.pixels.len() == self.scanout_fb.len()
                {
                    self.scanout_fb.copy_from_slice(&res.pixels);
                }
                ctrl_hdr(RESP_OK_NODATA)
            }
            _ => ctrl_hdr(RESP_ERR_UNSPEC),
        }
    }
}

fn transfer_2d(
    res: &mut GpuResource,
    (rx, ry, rw, rh): (u32, u32, u32, u32),
    offset: u64,
    ram_base: u64,
    ram: &Mapping,
) {
    let stride = (res.width as usize) * 4;
    for row in 0..rh {
        let y = ry.saturating_add(row) as usize;
        if y >= res.height as usize {
            break;
        }
        let x = rx as usize;
        if x >= res.width as usize {
            continue;
        }
        let copy_px = (rw as usize).min(res.width as usize - x);
        let row_bytes = copy_px * 4;
        let dst_off = y * stride + x * 4;
        let src_off = offset as usize + (row as usize) * stride;
        read_backing(
            &res.backing,
            src_off,
            &mut res.pixels[dst_off..dst_off + row_bytes],
            ram_base,
            ram,
        );
    }
}

fn read_backing(
    backing: &[(u64, u32)],
    mut src_off: usize,
    dst: &mut [u8],
    ram_base: u64,
    ram: &Mapping,
) {
    let mut dst_off = 0usize;
    for &(addr, len) in backing {
        if dst_off >= dst.len() {
            break;
        }
        let seg_len = len as usize;
        if src_off >= seg_len {
            src_off -= seg_len;
            continue;
        }
        let take = (seg_len - src_off).min(dst.len() - dst_off);
        if let Ok(slice) = gpa_slice(ram, ram_base, addr + src_off as u64, take) {
            dst[dst_off..dst_off + take].copy_from_slice(slice);
        }
        dst_off += take;
        src_off = 0;
    }
}

fn ctrl_hdr(resp_type: u32) -> Vec<u8> {
    let mut out = vec![0u8; GPU_CTRL_HDR_LEN];
    out[0..4].copy_from_slice(&resp_type.to_le_bytes());
    out
}

fn set_low(
    queues: &mut [VringState; 2],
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
    queues: &mut [VringState; 2],
    sel: u32,
    field: impl FnOnce(&mut VringState) -> &mut u64,
    v: u32,
) {
    if let Some(q) = queues.get_mut(sel as usize) {
        let f = field(q);
        *f = (*f & 0xffff_ffff) | (u64::from(v) << 32);
    }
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

fn gpa_slice_mut(ram: &mut Mapping, ram_base: u64, gpa: u64, len: usize) -> Result<&mut [u8]> {
    let off = gpa
        .checked_sub(ram_base)
        .ok_or_else(|| anyhow::anyhow!("virtio-gpu GPA {gpa:#x} below ram_base {ram_base:#x}"))?;
    let off = usize::try_from(off)?;
    let end = off
        .checked_add(len)
        .ok_or_else(|| anyhow::anyhow!("virtio-gpu GPA range overflow"))?;
    let slice = ram.as_mut_slice();
    if end > slice.len() {
        bail!("virtio-gpu GPA {gpa:#x}+{len} out of RAM bounds");
    }
    Ok(&mut slice[off..end])
}

fn gpa_slice(ram: &Mapping, ram_base: u64, gpa: u64, len: usize) -> Result<&[u8]> {
    let off = gpa
        .checked_sub(ram_base)
        .ok_or_else(|| anyhow::anyhow!("virtio-gpu GPA {gpa:#x} below ram_base {ram_base:#x}"))?;
    let off = usize::try_from(off)?;
    let end = off
        .checked_add(len)
        .ok_or_else(|| anyhow::anyhow!("virtio-gpu GPA range overflow"))?;
    let slice = ram.as_slice();
    if end > slice.len() {
        bail!("virtio-gpu GPA {gpa:#x}+{len} out of RAM bounds");
    }
    Ok(&slice[off..end])
}

fn read_u16(ram: &Mapping, ram_base: u64, gpa: u64) -> Result<u16> {
    let b = gpa_slice(ram, ram_base, gpa, 2)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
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
    fn virtio_gpu_2d_scanout_and_snapshot() {
        let mut gpu = VirtioGpu::new(4, 2);
        assert_eq!(gpu.read(REG_DEVICE_ID, 4), u64::from(VIRTIO_ID_GPU));

        let ram = Mapping::anonymous(65536).unwrap();
        let info = gpu.handle_control(&ctrl_hdr(CMD_GET_DISPLAY_INFO), 0, &ram);
        assert_eq!(u32::from_le_bytes(info[0..4].try_into().unwrap()), RESP_OK_DISPLAY_INFO);
        assert_eq!(u32::from_le_bytes(info[32..36].try_into().unwrap()), 4);
        assert_eq!(u32::from_le_bytes(info[36..40].try_into().unwrap()), 2);

        let snap = gpu.snapshot();
        let mut gpu2 = VirtioGpu::default();
        gpu2.restore(&snap);
        assert_eq!(gpu2.snapshot(), snap);
    }
}
