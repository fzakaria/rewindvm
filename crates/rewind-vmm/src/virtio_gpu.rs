//! VirtIO-MMIO v2 `virtio-gpu` 2D framebuffer device.
//!
//! Replaces the custom paravirtual framebuffer (`rewind-fb.patch` /
//! `simple-framebuffer`) with a standard VirtIO-MMIO v2 2D GPU (`DEVICE_ID = 16`).
//! Linux's mainline `virtio-gpu` DRM driver (plus `DRM_FBDEV_EMULATION`) exposes
//! `/dev/dri/card0` and `/dev/fb0`, and [`VirtioGpu::read_framebuffer`] returns
//! the active scanout in `XRGB8888` (`bgr0`) byte order for screenshots and
//! deterministic video capture.

use std::collections::BTreeMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::FramebufferInfo;
use crate::memory::Mapping;
use crate::virtio_mmio::{
    INT_VRING, REG_CONFIG_BASE, REG_CONFIG_GENERATION, REG_DEVICE_FEATURES,
    REG_DEVICE_FEATURES_SEL, REG_DEVICE_ID, REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL,
    REG_INTERRUPT_ACK, REG_INTERRUPT_STATUS, REG_MAGIC, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW,
    REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW,
    REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_NUM_MAX, REG_QUEUE_READY, REG_QUEUE_SEL,
    REG_SHM_LEN_HIGH, REG_SHM_LEN_LOW, REG_STATUS, REG_VENDOR_ID, REG_VERSION, VIRTIO_F_VERSION_1_HIGH,
    VIRTIO_MMIO_MAGIC, VIRTIO_MMIO_VERSION, VIRTIO_VENDOR_ID, VringState, gpa_slice, push_used,
    read_avail_head, read_avail_idx, read_chain_readable, restore_queues, set_high, set_low,
    validate_gpa_range, walk_chain, write_chain_prefix,
};

const VIRTIO_ID_GPU: u32 = 16;
const QUEUE_NUM_MAX: u32 = 64;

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
const RESP_ERR_OUT_OF_MEMORY: u32 = 0x1201;

const VIRTIO_GPU_FLAG_FENCE: u32 = 1 << 0;

const GPU_CTRL_HDR_LEN: usize = 24;
const MAX_SCANOUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_CTRL_REQ_BYTES: usize = 1024 * 1024;
const MAX_RESOURCES: usize = 64;
const MAX_TOTAL_RESOURCE_BYTES: usize = 64 * 1024 * 1024;
const MAX_BACKING_ENTRIES: usize = 4096;

/// Outcome of a `VirtioGpu` MMIO write.
#[derive(Debug, Default)]
pub struct GpuWriteOutcome {
    pub irq_level: bool,
    pub dirty_pages: Vec<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuResource {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub backing: Vec<(u64, u32)>,
}

/// Serializable snapshot of [`VirtioGpu`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtioGpuSnapshot {
    pub width: u32,
    pub height: u32,
    pub status: u32,
    pub device_features_sel: u32,
    pub driver_features_sel: u32,
    pub driver_features: u64,
    pub queue_sel: u32,
    pub interrupt_status: u32,
    pub queues: Vec<VringState>,
    pub scanout_resource: u32,
    pub scanout_fb: Vec<u8>,
    pub resources: BTreeMap<u32, GpuResource>,
}

/// VirtIO-MMIO v2 2D GPU device (queue 0 = controlq, queue 1 = cursorq).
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
    queues: [VringState; 2],
    scanout_resource: u32,
    scanout_fb: Vec<u8>,
    resources: BTreeMap<u32, GpuResource>,
}

impl Default for VirtioGpu {
    fn default() -> Self {
        Self::new(1280, 720)
    }
}

impl VirtioGpu {
    pub fn new(width: u32, height: u32) -> Self {
        let fb_bytes = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4)
            .min(MAX_SCANOUT_BYTES);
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
            scanout_resource: 0,
            scanout_fb: vec![0u8; fb_bytes],
            resources: BTreeMap::new(),
        }
    }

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
            scanout_resource: self.scanout_resource,
            scanout_fb: self.scanout_fb.clone(),
            resources: self.resources.clone(),
        }
    }

    pub fn restore(&mut self, snap: &VirtioGpuSnapshot) {
        self.width = snap.width;
        self.height = snap.height;
        self.status = snap.status;
        self.device_features_sel = snap.device_features_sel;
        self.driver_features_sel = snap.driver_features_sel;
        self.driver_features = snap.driver_features;
        self.queue_sel = snap.queue_sel;
        self.interrupt_status = snap.interrupt_status;
        restore_queues(&mut self.queues, &snap.queues);
        self.scanout_resource = snap.scanout_resource;
        self.scanout_fb = snap.scanout_fb.clone();
        self.resources = snap.resources.clone();
    }

    pub fn irq_pending(&self) -> bool {
        self.interrupt_status != 0
    }

    /// Resets volatile GPU state while preserving configured display geometry.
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
        self.scanout_resource = 0;
        self.scanout_fb.fill(0);
        self.resources.clear();
    }

    /// Returns the active scanout metadata and `XRGB8888` (`bgr0`) pixel buffer.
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
                if v == 0 || v == 1 {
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

    fn process_queue(
        &mut self,
        q_idx: usize,
        ram_base: u64,
        ram: &mut Mapping,
        dirty: &mut Vec<usize>,
    ) -> Result<()> {
        if !self.queues[q_idx].is_valid(QUEUE_NUM_MAX) {
            return Ok(());
        }
        let max_steps = self.queues[q_idx].num;
        let mut raised = false;
        for _ in 0..max_steps {
            let avail_idx = read_avail_idx(&self.queues[q_idx], QUEUE_NUM_MAX, ram_base, ram)?;
            if self.queues[q_idx].next_avail == avail_idx {
                break;
            }
            let head = read_avail_head(
                &self.queues[q_idx],
                QUEUE_NUM_MAX,
                self.queues[q_idx].next_avail,
                ram_base,
                ram,
            )?;
            let chain = walk_chain(&self.queues[q_idx], QUEUE_NUM_MAX, head, ram_base, ram)?;
            let req = read_chain_readable(&chain, MAX_CTRL_REQ_BYTES, ram_base, ram)?;
            let resp = if q_idx == 0 {
                self.handle_control(&req, ram_base, ram)
            } else {
                // Cursor queue commands return OK_NODATA with preserved fence metadata.
                ctrl_hdr_for(&req, RESP_OK_NODATA)
            };
            let written = write_chain_prefix(&chain, &resp, ram_base, ram, dirty)?;
            self.queues[q_idx].next_avail = self.queues[q_idx].next_avail.wrapping_add(1);
            push_used(
                &mut self.queues[q_idx],
                QUEUE_NUM_MAX,
                head,
                written as u32,
                ram_base,
                ram,
                dirty,
            )?;
            raised = true;
        }
        if raised {
            self.interrupt_status |= INT_VRING;
        }
        Ok(())
    }

    fn total_resource_bytes(&self, excluding: u32) -> usize {
        self.resources
            .iter()
            .filter(|&(&id, _)| id != excluding)
            .fold(0usize, |acc, (_, r)| acc.saturating_add(r.pixels.len()))
    }

    fn handle_control(&mut self, req: &[u8], ram_base: u64, ram: &Mapping) -> Vec<u8> {
        if req.len() < GPU_CTRL_HDR_LEN {
            return ctrl_hdr_for(req, RESP_ERR_UNSPEC);
        }
        let cmd = u32::from_le_bytes([req[0], req[1], req[2], req[3]]);
        match cmd {
            CMD_GET_DISPLAY_INFO => {
                // 24-byte ctrl_hdr + 16 * 24-byte display_one
                let mut out = vec![0u8; GPU_CTRL_HDR_LEN + 16 * 24];
                let hdr = ctrl_hdr_for(req, RESP_OK_DISPLAY_INFO);
                out[..GPU_CTRL_HDR_LEN].copy_from_slice(&hdr);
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
                let Some(size) = (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|px| px.checked_mul(4))
                else {
                    return ctrl_hdr_for(req, RESP_ERR_OUT_OF_MEMORY);
                };
                if res_id == 0 || size == 0 || size > MAX_SCANOUT_BYTES {
                    return ctrl_hdr_for(req, RESP_ERR_UNSPEC);
                }
                if !self.resources.contains_key(&res_id) && self.resources.len() >= MAX_RESOURCES {
                    return ctrl_hdr_for(req, RESP_ERR_OUT_OF_MEMORY);
                }
                if self.total_resource_bytes(res_id).saturating_add(size) > MAX_TOTAL_RESOURCE_BYTES
                {
                    return ctrl_hdr_for(req, RESP_ERR_OUT_OF_MEMORY);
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
                ctrl_hdr_for(req, RESP_OK_NODATA)
            }
            CMD_RESOURCE_UNREF if req.len() >= GPU_CTRL_HDR_LEN + 4 => {
                let res_id = u32::from_le_bytes([req[24], req[25], req[26], req[27]]);
                self.resources.remove(&res_id);
                if self.scanout_resource == res_id {
                    self.scanout_resource = 0;
                }
                ctrl_hdr_for(req, RESP_OK_NODATA)
            }
            CMD_SET_SCANOUT if req.len() >= GPU_CTRL_HDR_LEN + 24 => {
                let b = &req[GPU_CTRL_HDR_LEN..];
                let scanout_id = u32::from_le_bytes([b[16], b[17], b[18], b[19]]);
                let res_id = u32::from_le_bytes([b[20], b[21], b[22], b[23]]);
                if scanout_id == 0 {
                    self.scanout_resource = res_id;
                }
                ctrl_hdr_for(req, RESP_OK_NODATA)
            }
            CMD_RESOURCE_ATTACH_BACKING if req.len() >= GPU_CTRL_HDR_LEN + 8 => {
                let b = &req[GPU_CTRL_HDR_LEN..];
                let res_id = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                let nr_entries = u32::from_le_bytes([b[4], b[5], b[6], b[7]]) as usize;
                if nr_entries > MAX_BACKING_ENTRIES {
                    return ctrl_hdr_for(req, RESP_ERR_OUT_OF_MEMORY);
                }
                let entries_start = GPU_CTRL_HDR_LEN + 8;
                let Some(entries_bytes) = nr_entries.checked_mul(16) else {
                    return ctrl_hdr_for(req, RESP_ERR_UNSPEC);
                };
                if req.len() < entries_start.saturating_add(entries_bytes) {
                    return ctrl_hdr_for(req, RESP_ERR_UNSPEC);
                }
                if !self.resources.contains_key(&res_id) {
                    return ctrl_hdr_for(req, RESP_ERR_UNSPEC);
                }
                // Stage and validate every backing entry against guest RAM
                // before mutating the resource.
                let ram_len = ram.as_slice().len();
                let mut staged = Vec::with_capacity(nr_entries);
                let mut total_len = 0u64;
                for i in 0..nr_entries {
                    let e = &req[entries_start + i * 16..];
                    let addr = u64::from_le_bytes(e[0..8].try_into().unwrap_or([0; 8]));
                    let len = u32::from_le_bytes(e[8..12].try_into().unwrap_or([0; 4]));
                    if len == 0 {
                        continue;
                    }
                    if validate_gpa_range(ram_len, ram_base, addr, len as usize).is_err() {
                        return ctrl_hdr_for(req, RESP_ERR_UNSPEC);
                    }
                    let Some(next_total) = total_len.checked_add(u64::from(len)) else {
                        return ctrl_hdr_for(req, RESP_ERR_UNSPEC);
                    };
                    total_len = next_total;
                    staged.push((addr, len));
                }
                if let Some(res) = self.resources.get_mut(&res_id) {
                    res.backing = staged;
                }
                ctrl_hdr_for(req, RESP_OK_NODATA)
            }
            CMD_RESOURCE_DETACH_BACKING if req.len() >= GPU_CTRL_HDR_LEN + 4 => {
                let res_id = u32::from_le_bytes([req[24], req[25], req[26], req[27]]);
                if let Some(res) = self.resources.get_mut(&res_id) {
                    res.backing.clear();
                }
                ctrl_hdr_for(req, RESP_OK_NODATA)
            }
            CMD_TRANSFER_TO_HOST_2D if req.len() >= GPU_CTRL_HDR_LEN + 32 => {
                let b = &req[GPU_CTRL_HDR_LEN..];
                let rx = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                let ry = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
                let rw = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
                let rh = u32::from_le_bytes([b[12], b[13], b[14], b[15]]);
                let offset =
                    u64::from_le_bytes([b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23]]);
                let res_id = u32::from_le_bytes([b[24], b[25], b[26], b[27]]);
                let Some(res) = self.resources.get_mut(&res_id) else {
                    return ctrl_hdr_for(req, RESP_ERR_UNSPEC);
                };
                transfer_2d(res, (rx, ry, rw, rh), offset, ram_base, ram);
                ctrl_hdr_for(req, RESP_OK_NODATA)
            }
            CMD_RESOURCE_FLUSH if req.len() >= GPU_CTRL_HDR_LEN + 24 => {
                let res_id = u32::from_le_bytes([req[40], req[41], req[42], req[43]]);
                if res_id == self.scanout_resource
                    && let Some(res) = self.resources.get(&res_id)
                    && res.pixels.len() == self.scanout_fb.len()
                {
                    self.scanout_fb.copy_from_slice(&res.pixels);
                }
                ctrl_hdr_for(req, RESP_OK_NODATA)
            }
            _ => ctrl_hdr_for(req, RESP_ERR_UNSPEC),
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
    let stride = (res.width as usize).saturating_mul(4);
    let x = rx as usize;
    if x >= res.width as usize || rw == 0 || rh == 0 {
        return;
    }
    let copy_px = (rw as usize).min(res.width as usize - x);
    let row_bytes = copy_px.saturating_mul(4);
    if row_bytes == 0 {
        return;
    }

    // Because `src_off = offset + row * stride` advances monotonically across
    // rows, maintain a single forward cursor `(seg_idx, seg_base)` through
    // `res.backing` so the whole transfer runs in O(rh + backing.len()).
    let mut seg_idx = 0usize;
    let mut seg_base = 0u64;

    for row in 0..rh {
        let Some(y_u32) = ry.checked_add(row) else {
            break;
        };
        let y = y_u32 as usize;
        if y >= res.height as usize {
            break;
        }
        let Some(dst_off) = y.checked_mul(stride).and_then(|o| o.checked_add(x * 4)) else {
            break;
        };
        let Some(dst_end) = dst_off.checked_add(row_bytes) else {
            break;
        };
        if dst_end > res.pixels.len() {
            break;
        }
        let Some(src_off_u64) = (row as u64)
            .checked_mul(stride as u64)
            .and_then(|o| offset.checked_add(o))
        else {
            break;
        };

        // Advance cursor to the segment containing `src_off_u64`.
        while seg_idx < res.backing.len() {
            let seg_len = u64::from(res.backing[seg_idx].1);
            let Some(seg_end) = seg_base.checked_add(seg_len) else {
                return;
            };
            if src_off_u64 < seg_end {
                break;
            }
            seg_base = seg_end;
            seg_idx += 1;
        }
        if seg_idx >= res.backing.len() {
            break;
        }

        read_backing_from(
            &res.backing,
            seg_idx,
            seg_base,
            src_off_u64,
            &mut res.pixels[dst_off..dst_end],
            ram_base,
            ram,
        );
    }
}

fn read_backing_from(
    backing: &[(u64, u32)],
    start_idx: usize,
    start_base: u64,
    src_off: u64,
    dst: &mut [u8],
    ram_base: u64,
    ram: &Mapping,
) {
    let mut dst_off = 0usize;
    let mut cur_off = src_off.saturating_sub(start_base);
    for &(addr, len) in &backing[start_idx..] {
        if dst_off >= dst.len() {
            break;
        }
        let seg_len = u64::from(len);
        if cur_off >= seg_len {
            cur_off -= seg_len;
            continue;
        }
        let avail = (seg_len - cur_off).min((dst.len() - dst_off) as u64) as usize;
        if let Some(gpa) = addr.checked_add(cur_off)
            && let Ok(slice) = gpa_slice(ram, ram_base, gpa, avail)
        {
            dst[dst_off..dst_off + avail].copy_from_slice(slice);
        }
        dst_off += avail;
        cur_off = 0;
    }
}

/// Builds a 24-byte `virtio_gpu_ctrl_hdr` response, preserving the request's
/// `VIRTIO_GPU_FLAG_FENCE`, `fence_id`, and `ctx_id` so fenced guest waiters
/// are always signaled.
fn ctrl_hdr_for(req: &[u8], resp_type: u32) -> Vec<u8> {
    let mut out = vec![0u8; GPU_CTRL_HDR_LEN];
    out[0..4].copy_from_slice(&resp_type.to_le_bytes());
    if req.len() >= GPU_CTRL_HDR_LEN {
        let req_flags = u32::from_le_bytes([req[4], req[5], req[6], req[7]]);
        if (req_flags & VIRTIO_GPU_FLAG_FENCE) != 0 {
            out[4..8].copy_from_slice(&VIRTIO_GPU_FLAG_FENCE.to_le_bytes());
            out[8..16].copy_from_slice(&req[8..16]); // fence_id
            out[16..20].copy_from_slice(&req[16..20]); // ctx_id
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_mmio::{VRING_DESC_F_NEXT, VRING_DESC_F_WRITE};

    #[test]
    fn virtio_gpu_2d_scanout_and_snapshot() {
        let mut gpu = VirtioGpu::new(4, 2);
        assert_eq!(gpu.read(REG_DEVICE_ID, 4), u64::from(VIRTIO_ID_GPU));

        let ram = Mapping::anonymous(65536).unwrap();
        let mut req = vec![0u8; GPU_CTRL_HDR_LEN];
        req[0..4].copy_from_slice(&CMD_GET_DISPLAY_INFO.to_le_bytes());
        let info = gpu.handle_control(&req, 0, &ram);
        assert_eq!(
            u32::from_le_bytes(info[0..4].try_into().unwrap()),
            RESP_OK_DISPLAY_INFO
        );
        assert_eq!(u32::from_le_bytes(info[32..36].try_into().unwrap()), 4);
        assert_eq!(u32::from_le_bytes(info[36..40].try_into().unwrap()), 2);

        let snap = gpu.snapshot();
        let mut gpu2 = VirtioGpu::default();
        gpu2.restore(&snap);
        assert_eq!(gpu2.snapshot(), snap);
    }

    #[test]
    fn fenced_transfer_preserves_fence_metadata_and_handles_overflow() {
        let mut gpu = VirtioGpu::new(4, 2);
        let mut ram = Mapping::anonymous(65536).unwrap();

        // Set up controlq (queue 0) and submit a fenced CREATE_2D through the vring.
        gpu.write(REG_QUEUE_SEL, 0, 0, &mut ram).unwrap();
        gpu.write(REG_QUEUE_NUM, 8, 0, &mut ram).unwrap();
        gpu.write(REG_QUEUE_DESC_LOW, 0x1000, 0, &mut ram).unwrap();
        gpu.write(REG_QUEUE_DRIVER_LOW, 0x2000, 0, &mut ram).unwrap();
        gpu.write(REG_QUEUE_DEVICE_LOW, 0x3000, 0, &mut ram).unwrap();
        gpu.write(REG_QUEUE_READY, 1, 0, &mut ram).unwrap();

        let mut req = vec![0u8; GPU_CTRL_HDR_LEN + 16];
        req[0..4].copy_from_slice(&CMD_RESOURCE_CREATE_2D.to_le_bytes());
        req[4..8].copy_from_slice(&VIRTIO_GPU_FLAG_FENCE.to_le_bytes());
        req[8..16].copy_from_slice(&0x1234u64.to_le_bytes());
        req[24..28].copy_from_slice(&1u32.to_le_bytes());
        req[28..32].copy_from_slice(&1u32.to_le_bytes());
        req[32..36].copy_from_slice(&4u32.to_le_bytes());
        req[36..40].copy_from_slice(&2u32.to_le_bytes());

        let s = ram.as_mut_slice();
        s[0x4000..0x4000 + req.len()].copy_from_slice(&req);
        // Desc 0: readable request; Desc 1: writable response at 0x5000.
        s[0x1000..0x1008].copy_from_slice(&0x4000u64.to_le_bytes());
        s[0x1008..0x100c].copy_from_slice(&(req.len() as u32).to_le_bytes());
        s[0x100c..0x100e].copy_from_slice(&VRING_DESC_F_NEXT.to_le_bytes());
        s[0x100e..0x1010].copy_from_slice(&1u16.to_le_bytes());
        s[0x1010..0x1018].copy_from_slice(&0x5000u64.to_le_bytes());
        s[0x1018..0x101c].copy_from_slice(&(GPU_CTRL_HDR_LEN as u32).to_le_bytes());
        s[0x101c..0x101e].copy_from_slice(&VRING_DESC_F_WRITE.to_le_bytes());
        s[0x2002..0x2004].copy_from_slice(&1u16.to_le_bytes());
        s[0x2004..0x2006].copy_from_slice(&0u16.to_le_bytes());

        let out = gpu.write(REG_QUEUE_NOTIFY, 0, 0, &mut ram).unwrap();
        assert!(out.irq_level);
        let resp = &ram.as_slice()[0x5000..0x5000 + GPU_CTRL_HDR_LEN];
        assert_eq!(
            u32::from_le_bytes(resp[0..4].try_into().unwrap()),
            RESP_OK_NODATA
        );
        assert_eq!(
            u32::from_le_bytes(resp[4..8].try_into().unwrap()),
            VIRTIO_GPU_FLAG_FENCE,
            "VIRTIO_GPU_FLAG_FENCE must be preserved in response"
        );
        assert_eq!(
            u64::from_le_bytes(resp[8..16].try_into().unwrap()),
            0x1234,
            "fence_id must be preserved in response"
        );

        // Overflowing transfer offset must not panic.
        let mut xfer = vec![0u8; GPU_CTRL_HDR_LEN + 32];
        xfer[0..4].copy_from_slice(&CMD_TRANSFER_TO_HOST_2D.to_le_bytes());
        xfer[32..36].copy_from_slice(&4u32.to_le_bytes());
        xfer[36..40].copy_from_slice(&2u32.to_le_bytes());
        xfer[40..48].copy_from_slice(&u64::MAX.to_le_bytes());
        xfer[48..52].copy_from_slice(&1u32.to_le_bytes());
        let _ = gpu.handle_control(&xfer, 0, &ram);

        // Exceeding MAX_RESOURCES returns RESP_ERR_OUT_OF_MEMORY instead of OOMing.
        for id in 2..=(MAX_RESOURCES as u32 + 2) {
            req[24..28].copy_from_slice(&id.to_le_bytes());
            let r = gpu.handle_control(&req, 0, &ram);
            let code = u32::from_le_bytes(r[0..4].try_into().unwrap());
            if id as usize <= MAX_RESOURCES {
                assert_eq!(code, RESP_OK_NODATA);
            } else {
                assert_eq!(code, RESP_ERR_OUT_OF_MEMORY);
            }
        }
    }

    #[test]
    fn virtio_gpu_transfer_2d_fragmented_backing_and_attach_validation() {
        let mut gpu = VirtioGpu::new(4, 256);
        let mut ram = Mapping::anonymous(64 * 1024).unwrap();

        // Create 4x256 resource (16 bytes per row, 4096 bytes total).
        let mut create = vec![0u8; GPU_CTRL_HDR_LEN + 16];
        create[0..4].copy_from_slice(&CMD_RESOURCE_CREATE_2D.to_le_bytes());
        create[24..28].copy_from_slice(&1u32.to_le_bytes());
        create[28..32].copy_from_slice(&1u32.to_le_bytes());
        create[32..36].copy_from_slice(&4u32.to_le_bytes());
        create[36..40].copy_from_slice(&256u32.to_le_bytes());
        let r = gpu.handle_control(&create, 0, &ram);
        assert_eq!(u32::from_le_bytes(r[0..4].try_into().unwrap()), RESP_OK_NODATA);

        // Reject out-of-bounds backing entry at attach time without clobbering state.
        let mut bad_attach = vec![0u8; GPU_CTRL_HDR_LEN + 8 + 16];
        bad_attach[0..4].copy_from_slice(&CMD_RESOURCE_ATTACH_BACKING.to_le_bytes());
        bad_attach[24..28].copy_from_slice(&1u32.to_le_bytes());
        bad_attach[28..32].copy_from_slice(&1u32.to_le_bytes());
        bad_attach[32..40].copy_from_slice(&(128 * 1024u64).to_le_bytes());
        bad_attach[40..44].copy_from_slice(&4096u32.to_le_bytes());
        let r = gpu.handle_control(&bad_attach, 0, &ram);
        assert_eq!(u32::from_le_bytes(r[0..4].try_into().unwrap()), RESP_ERR_UNSPEC);

        // Attach 512 fragmented 8-byte entries (two entries per row) with unique row signatures.
        let nr_entries = 512usize;
        let mut attach = vec![0u8; GPU_CTRL_HDR_LEN + 8 + nr_entries * 16];
        attach[0..4].copy_from_slice(&CMD_RESOURCE_ATTACH_BACKING.to_le_bytes());
        attach[24..28].copy_from_slice(&1u32.to_le_bytes());
        attach[28..32].copy_from_slice(&(nr_entries as u32).to_le_bytes());
        for i in 0..nr_entries {
            let gpa = 0x1000u64 + (i as u64) * 16;
            let row = (i / 2) as u8;
            let half = (i % 2) as u8;
            ram.as_mut_slice()[gpa as usize..gpa as usize + 8].fill(row.wrapping_add(half * 17));
            let off = GPU_CTRL_HDR_LEN + 8 + i * 16;
            attach[off..off + 8].copy_from_slice(&gpa.to_le_bytes());
            attach[off + 8..off + 12].copy_from_slice(&8u32.to_le_bytes());
        }
        let r = gpu.handle_control(&attach, 0, &ram);
        assert_eq!(u32::from_le_bytes(r[0..4].try_into().unwrap()), RESP_OK_NODATA);

        // Transfer all 256 rows and verify every byte matches its fragmented backing.
        let mut xfer = vec![0u8; GPU_CTRL_HDR_LEN + 32];
        xfer[0..4].copy_from_slice(&CMD_TRANSFER_TO_HOST_2D.to_le_bytes());
        xfer[32..36].copy_from_slice(&4u32.to_le_bytes());
        xfer[36..40].copy_from_slice(&256u32.to_le_bytes());
        xfer[40..48].copy_from_slice(&0u64.to_le_bytes());
        xfer[48..52].copy_from_slice(&1u32.to_le_bytes());
        let r = gpu.handle_control(&xfer, 0, &ram);
        assert_eq!(u32::from_le_bytes(r[0..4].try_into().unwrap()), RESP_OK_NODATA);

        let res = &gpu.resources[&1];
        for row in 0..256usize {
            let start = row * 16;
            assert!(res.pixels[start..start + 8].iter().all(|&b| b == row as u8));
            assert!(
                res.pixels[start + 8..start + 16]
                    .iter()
                    .all(|&b| b == (row as u8).wrapping_add(17))
            );
        }
    }
}
