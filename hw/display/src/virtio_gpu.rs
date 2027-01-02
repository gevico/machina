//! VirtIO-GPU 1.0 2D device model (`VirtioGpu`, Device ID `16`) built on
//! [`DisplayControllerBase`] and [`VirtioDevice`].
//!
//! Can be exposed over either [`machina_hw_virtio::pci::VirtioPciTransport`]
//! (`virtio-gpu-pci`, PCI Device `0x1050`) or `VirtioMmio`.

use std::collections::BTreeMap;
use std::sync::Arc;

use machina_core::address::GPA;
use machina_hw_core::display::{
    DirtyRect, DisplayControllerBase, DisplaySink, DisplaySurface, PixelFormat,
};
use machina_hw_virtio::queue::{VirtQueue, VRING_DESC_F_WRITE};
use machina_hw_virtio::VirtioDevice;
use machina_memory::address_space::AddressSpace;

/// VirtIO GPU Device ID (VirtIO 1.0 Section 5.7).
pub const VIRTIO_DEVICE_GPU: u32 = 16;
const VIRTIO_F_VERSION_1: u64 = 1 << 32;
/// VirtIO-GPU EDID query feature bit (VirtIO 1.2 Section 5.7.3).
pub const VIRTIO_GPU_F_EDID: u64 = 1 << 1;

/// VirtIO-GPU control header fence flag.
pub const VIRTIO_GPU_FLAG_FENCE: u32 = 1 << 0;

/// VirtIO-GPU 2D controlq command codes.
pub const VIRTIO_GPU_CMD_GET_DISPLAY_INFO: u32 = 0x0100;
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
pub const VIRTIO_GPU_CMD_RESOURCE_UNREF: u32 = 0x0102;
pub const VIRTIO_GPU_CMD_SET_SCANOUT: u32 = 0x0103;
pub const VIRTIO_GPU_CMD_RESOURCE_FLUSH: u32 = 0x0104;
pub const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
pub const VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
pub const VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
pub const VIRTIO_GPU_CMD_GET_EDID: u32 = 0x010A;

/// VirtIO-GPU cursorq command codes.
pub const VIRTIO_GPU_CMD_UPDATE_CURSOR: u32 = 0x0300;
pub const VIRTIO_GPU_CMD_MOVE_CURSOR: u32 = 0x0301;

/// VirtIO-GPU response codes.
pub const VIRTIO_GPU_RESP_OK_NODATA: u32 = 0x1100;
pub const VIRTIO_GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;
pub const VIRTIO_GPU_RESP_OK_EDID: u32 = 0x1104;
pub const VIRTIO_GPU_RESP_ERR_UNSPEC: u32 = 0x1200;
pub const VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1202;
pub const VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID: u32 = 0x1203;
pub const VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

/// VirtIO-GPU 32-bit pixel formats (memory byte order per VirtIO 1.2 5.7.6.7).
pub const VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM: u32 = 1;
pub const VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM: u32 = 2;
pub const VIRTIO_GPU_FORMAT_A8R8G8B8_UNORM: u32 = 3;
pub const VIRTIO_GPU_FORMAT_X8R8G8B8_UNORM: u32 = 4;
pub const VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM: u32 = 67;
pub const VIRTIO_GPU_FORMAT_X8B8G8R8_UNORM: u32 = 68;
pub const VIRTIO_GPU_FORMAT_A8B8G8R8_UNORM: u32 = 121;
pub const VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM: u32 = 134;

const CTRL_HDR_SIZE: usize = 24;
const BYTES_PER_PIXEL: usize = 4;
const EDID_BLOCK_SIZE: usize = 128;
const EDID_BUF_SIZE: usize = 1024;
const MAX_RESOURCE_DIM: u32 = 4096;

#[derive(Clone, Copy)]
enum GpuPixelFormat {
    /// Bytes `[B, G, R, A/X]` in memory (`B8G8R8A8`, `B8G8R8X8`).
    Bgrx,
    /// Bytes `[A/X, R, G, B]` in memory (`A8R8G8B8`, `X8R8G8B8`).
    Xrgb,
    /// Bytes `[R, G, B, A/X]` in memory (`R8G8B8A8`, `R8G8B8X8`).
    Rgbx,
    /// Bytes `[A/X, B, G, R]` in memory (`A8B8G8R8`, `X8B8G8R8`).
    Xbgr,
}

impl GpuPixelFormat {
    const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM
            | VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM => Some(Self::Bgrx),
            VIRTIO_GPU_FORMAT_A8R8G8B8_UNORM
            | VIRTIO_GPU_FORMAT_X8R8G8B8_UNORM => Some(Self::Xrgb),
            VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM
            | VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM => Some(Self::Rgbx),
            VIRTIO_GPU_FORMAT_A8B8G8R8_UNORM
            | VIRTIO_GPU_FORMAT_X8B8G8R8_UNORM => Some(Self::Xbgr),
            _ => None,
        }
    }
}

#[derive(Clone)]
struct BackingEntry {
    addr: u64,
    len: u32,
    prefix_off: u64,
}

#[derive(Clone, Copy)]
struct ScanoutRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

struct GpuResource2d {
    width: u32,
    height: u32,
    format: GpuPixelFormat,
    pixels: Vec<u8>,
    backing: Vec<BackingEntry>,
}

/// VirtIO-GPU 2D graphics device backed by [`DisplayControllerBase`].
pub struct VirtioGpu {
    display: Arc<DisplayControllerBase>,
    scanout_width: u32,
    scanout_height: u32,
    active_scanout_res: Option<u32>,
    scanout_rect: Option<ScanoutRect>,
    events_read: u32,
    resources: BTreeMap<u32, GpuResource2d>,
    acked_features: u64,
}

impl VirtioGpu {
    /// Construct a VirtIO-GPU 2D device advertising one scanout of
    /// `width x height`.
    #[must_use]
    pub fn new(name: &str, width: u32, height: u32) -> Self {
        Self {
            display: Arc::new(DisplayControllerBase::new(name, width, height)),
            scanout_width: width,
            scanout_height: height,
            active_scanout_res: None,
            scanout_rect: None,
            events_read: 0,
            resources: BTreeMap::new(),
            acked_features: 0,
        }
    }

    /// Return a shared handle to [`DisplayControllerBase`] for attaching
    /// native window or headless sinks.
    #[must_use]
    pub fn display(&self) -> Arc<DisplayControllerBase> {
        Arc::clone(&self.display)
    }

    /// Attach a [`DisplaySink`] directly.
    pub fn add_sink(&self, sink: Arc<dyn DisplaySink>) {
        self.display.add_sink(sink);
    }

    /// Return a snapshot of the current scanout surface.
    #[must_use]
    pub fn snapshot(&self) -> DisplaySurface {
        self.display.snapshot()
    }

    fn blit_resource_region(
        display: &DisplayControllerBase,
        res: &GpuResource2d,
        src: ScanoutRect,
        dst_x: u32,
        dst_y: u32,
    ) {
        if src.width == 0 || src.height == 0 {
            return;
        }
        let stride = (res.width as usize) * BYTES_PER_PIXEL;
        let dirty = DirtyRect {
            x: dst_x,
            y: dst_y,
            width: src.width,
            height: src.height,
        };
        match res.format {
            GpuPixelFormat::Bgrx => {
                let off = (src.y as usize) * stride
                    + (src.x as usize) * BYTES_PER_PIXEL;
                display.update_and_flush(dirty, |surf| {
                    surf.blit_raw(
                        &res.pixels[off..],
                        stride,
                        PixelFormat::Xrgb8888,
                        dst_x,
                        dst_y,
                        src.width,
                        src.height,
                    );
                });
            }
            GpuPixelFormat::Rgbx => {
                let off = (src.y as usize) * stride
                    + (src.x as usize) * BYTES_PER_PIXEL;
                display.update_and_flush(dirty, |surf| {
                    surf.blit_raw(
                        &res.pixels[off..],
                        stride,
                        PixelFormat::Xbgr8888,
                        dst_x,
                        dst_y,
                        src.width,
                        src.height,
                    );
                });
            }
            GpuPixelFormat::Xbgr => {
                let off = (src.y as usize) * stride
                    + (src.x as usize) * BYTES_PER_PIXEL;
                display.update_and_flush(dirty, |surf| {
                    surf.blit_raw(
                        &res.pixels[off..],
                        stride,
                        PixelFormat::Bgrx8888,
                        dst_x,
                        dst_y,
                        src.width,
                        src.height,
                    );
                });
            }
            GpuPixelFormat::Xrgb => {
                // Convert [A/X, R, G, B] to [B, G, R, 0] for Xrgb8888 blit.
                let packed_stride = (src.width as usize) * BYTES_PER_PIXEL;
                let mut conv = vec![0u8; packed_stride * (src.height as usize)];
                for row in 0..src.height {
                    let srow = ((src.y + row) as usize) * stride
                        + (src.x as usize) * BYTES_PER_PIXEL;
                    let drow = (row as usize) * packed_stride;
                    for col in 0..src.width as usize {
                        let si = srow + col * BYTES_PER_PIXEL;
                        let di = drow + col * BYTES_PER_PIXEL;
                        conv[di] = res.pixels[si + 3]; // B
                        conv[di + 1] = res.pixels[si + 2]; // G
                        conv[di + 2] = res.pixels[si + 1]; // R
                        conv[di + 3] = 0;
                    }
                }
                display.update_and_flush(dirty, |surf| {
                    surf.blit_raw(
                        &conv,
                        packed_stride,
                        PixelFormat::Xrgb8888,
                        dst_x,
                        dst_y,
                        src.width,
                        src.height,
                    );
                });
            }
        }
    }

    fn process_cursor_command(&self, req: &[u8]) -> Vec<u8> {
        if req.len() < CTRL_HDR_SIZE {
            return make_hdr_resp(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, 0, 0);
        }
        let cmd_type = read_u32_le(req, 0);
        let req_flags = read_u32_le(req, 4);
        let fence_id = read_u64_le(req, 8);
        match cmd_type {
            VIRTIO_GPU_CMD_UPDATE_CURSOR | VIRTIO_GPU_CMD_MOVE_CURSOR => {
                if req.len() < 56 {
                    return make_hdr_resp(
                        VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER,
                        req_flags,
                        fence_id,
                    );
                }
                make_hdr_resp(VIRTIO_GPU_RESP_OK_NODATA, req_flags, fence_id)
            }
            _ => make_hdr_resp(VIRTIO_GPU_RESP_ERR_UNSPEC, req_flags, fence_id),
        }
    }

    fn process_command(&mut self, req: &[u8], space: &AddressSpace) -> Vec<u8> {
        if req.len() < CTRL_HDR_SIZE {
            return make_hdr_resp(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, 0, 0);
        }
        let cmd_type = read_u32_le(req, 0);
        let req_flags = read_u32_le(req, 4);
        let fence_id = read_u64_le(req, 8);
        match cmd_type {
            VIRTIO_GPU_CMD_GET_DISPLAY_INFO => {
                // 24-byte header + 16 scanouts * 24 bytes = 408 bytes.
                let mut resp = make_hdr_resp(
                    VIRTIO_GPU_RESP_OK_DISPLAY_INFO,
                    req_flags,
                    fence_id,
                );
                resp.resize(CTRL_HDR_SIZE + 16 * 24, 0);
                // Scanout 0: x=0, y=0, width, height, enabled=1, flags=0.
                let s0 = CTRL_HDR_SIZE;
                resp[s0 + 8..s0 + 12]
                    .copy_from_slice(&self.scanout_width.to_le_bytes());
                resp[s0 + 12..s0 + 16]
                    .copy_from_slice(&self.scanout_height.to_le_bytes());
                resp[s0 + 16..s0 + 20].copy_from_slice(&1u32.to_le_bytes());
                resp
            }
            VIRTIO_GPU_CMD_GET_EDID => {
                if req.len() < 32 {
                    return make_hdr_resp(
                        VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER,
                        req_flags,
                        fence_id,
                    );
                }
                let scanout = read_u32_le(req, 24);
                if scanout != 0 {
                    return make_hdr_resp(
                        VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID,
                        req_flags,
                        fence_id,
                    );
                }
                // 24-byte header + 4-byte size + 4-byte pad + 1024-byte edid.
                let mut resp =
                    make_hdr_resp(VIRTIO_GPU_RESP_OK_EDID, req_flags, fence_id);
                resp.resize(CTRL_HDR_SIZE + 8 + EDID_BUF_SIZE, 0);
                resp[24..28]
                    .copy_from_slice(&(EDID_BLOCK_SIZE as u32).to_le_bytes());
                let edid =
                    build_edid_1_3(self.scanout_width, self.scanout_height);
                resp[32..32 + EDID_BLOCK_SIZE].copy_from_slice(&edid);
                resp
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_2D => {
                if req.len() < 40 {
                    return make_hdr_resp(
                        VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER,
                        req_flags,
                        fence_id,
                    );
                }
                let res_id = read_u32_le(req, 24);
                let fmt_raw = read_u32_le(req, 28);
                let width = read_u32_le(req, 32);
                let height = read_u32_le(req, 36);
                let Some(format) = GpuPixelFormat::from_raw(fmt_raw) else {
                    return make_hdr_resp(
                        VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER,
                        req_flags,
                        fence_id,
                    );
                };
                if res_id == 0
                    || width == 0
                    || height == 0
                    || width > MAX_RESOURCE_DIM
                    || height > MAX_RESOURCE_DIM
                {
                    return make_hdr_resp(
                        VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER,
                        req_flags,
                        fence_id,
                    );
                }
                let byte_len =
                    (width as usize) * (height as usize) * BYTES_PER_PIXEL;
                self.resources.insert(
                    res_id,
                    GpuResource2d {
                        width,
                        height,
                        format,
                        pixels: vec![0u8; byte_len],
                        backing: Vec::new(),
                    },
                );
                make_hdr_resp(VIRTIO_GPU_RESP_OK_NODATA, req_flags, fence_id)
            }
            VIRTIO_GPU_CMD_RESOURCE_UNREF => {
                if req.len() < 28 {
                    return make_hdr_resp(
                        VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER,
                        req_flags,
                        fence_id,
                    );
                }
                let res_id = read_u32_le(req, 24);
                self.resources.remove(&res_id);
                if self.active_scanout_res == Some(res_id) {
                    self.active_scanout_res = None;
                    self.scanout_rect = None;
                    self.display.set_enabled(false);
                }
                make_hdr_resp(VIRTIO_GPU_RESP_OK_NODATA, req_flags, fence_id)
            }
            VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING => {
                if req.len() < 32 {
                    return make_hdr_resp(
                        VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER,
                        req_flags,
                        fence_id,
                    );
                }
                let res_id = read_u32_le(req, 24);
                let nr_entries = read_u32_le(req, 28) as usize;
                let Some(res) = self.resources.get_mut(&res_id) else {
                    return make_hdr_resp(
                        VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID,
                        req_flags,
                        fence_id,
                    );
                };
                res.backing.clear();
                let mut prefix = 0u64;
                for i in 0..nr_entries {
                    let off = 32 + i * 16;
                    if off + 16 > req.len() {
                        break;
                    }
                    let addr = read_u64_le(req, off);
                    let len = read_u32_le(req, off + 8);
                    res.backing.push(BackingEntry {
                        addr,
                        len,
                        prefix_off: prefix,
                    });
                    prefix = prefix.saturating_add(u64::from(len));
                }
                make_hdr_resp(VIRTIO_GPU_RESP_OK_NODATA, req_flags, fence_id)
            }
            VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING => {
                if req.len() < 28 {
                    return make_hdr_resp(
                        VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER,
                        req_flags,
                        fence_id,
                    );
                }
                let res_id = read_u32_le(req, 24);
                if let Some(res) = self.resources.get_mut(&res_id) {
                    res.backing.clear();
                }
                make_hdr_resp(VIRTIO_GPU_RESP_OK_NODATA, req_flags, fence_id)
            }
            VIRTIO_GPU_CMD_SET_SCANOUT => {
                if req.len() < 48 {
                    return make_hdr_resp(
                        VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER,
                        req_flags,
                        fence_id,
                    );
                }
                let sx = read_u32_le(req, 24);
                let sy = read_u32_le(req, 28);
                let sw = read_u32_le(req, 32);
                let sh = read_u32_le(req, 36);
                let scanout_id = read_u32_le(req, 40);
                let res_id = read_u32_le(req, 44);
                if scanout_id != 0 {
                    return make_hdr_resp(
                        VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID,
                        req_flags,
                        fence_id,
                    );
                }
                if res_id == 0 {
                    self.active_scanout_res = None;
                    self.scanout_rect = None;
                    self.display.set_enabled(false);
                } else {
                    let Some(res) = self.resources.get(&res_id) else {
                        return make_hdr_resp(
                            VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID,
                            req_flags,
                            fence_id,
                        );
                    };
                    let rect = if sw == 0 || sh == 0 {
                        ScanoutRect {
                            x: 0,
                            y: 0,
                            width: res.width,
                            height: res.height,
                        }
                    } else {
                        if sx.saturating_add(sw) > res.width
                            || sy.saturating_add(sh) > res.height
                        {
                            return make_hdr_resp(
                                VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER,
                                req_flags,
                                fence_id,
                            );
                        }
                        ScanoutRect {
                            x: sx,
                            y: sy,
                            width: sw,
                            height: sh,
                        }
                    };
                    self.active_scanout_res = Some(res_id);
                    self.scanout_rect = Some(rect);
                    self.display.set_enabled(true);
                    self.display.resize(rect.width, rect.height);
                    Self::blit_resource_region(&self.display, res, rect, 0, 0);
                }
                make_hdr_resp(VIRTIO_GPU_RESP_OK_NODATA, req_flags, fence_id)
            }
            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D => {
                if req.len() < 56 {
                    return make_hdr_resp(
                        VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER,
                        req_flags,
                        fence_id,
                    );
                }
                let rx = read_u32_le(req, 24);
                let ry = read_u32_le(req, 28);
                let rw = read_u32_le(req, 32);
                let rh = read_u32_le(req, 36);
                let offset = read_u64_le(req, 40);
                let res_id = read_u32_le(req, 48);
                let Some(res) = self.resources.get_mut(&res_id) else {
                    return make_hdr_resp(
                        VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID,
                        req_flags,
                        fence_id,
                    );
                };
                if rx.saturating_add(rw) > res.width
                    || ry.saturating_add(rh) > res.height
                {
                    return make_hdr_resp(
                        VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER,
                        req_flags,
                        fence_id,
                    );
                }
                if rw > 0 && rh > 0 {
                    let stride = (res.width as usize) * BYTES_PER_PIXEL;
                    let row_bytes = (rw as usize) * BYTES_PER_PIXEL;
                    if rx == 0 && rw == res.width {
                        let dst_off = (ry as usize) * stride;
                        let total = (rh as usize) * stride;
                        read_from_backing(
                            &res.backing,
                            space,
                            offset,
                            &mut res.pixels[dst_off..dst_off + total],
                        );
                    } else {
                        for row in 0..rh {
                            let src_off = offset.saturating_add(
                                u64::from(row) * (stride as u64),
                            );
                            let dst_off = ((ry + row) as usize) * stride
                                + (rx as usize) * BYTES_PER_PIXEL;
                            read_from_backing(
                                &res.backing,
                                space,
                                src_off,
                                &mut res.pixels[dst_off..dst_off + row_bytes],
                            );
                        }
                    }
                }
                make_hdr_resp(VIRTIO_GPU_RESP_OK_NODATA, req_flags, fence_id)
            }
            VIRTIO_GPU_CMD_RESOURCE_FLUSH => {
                if req.len() < 48 {
                    return make_hdr_resp(
                        VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER,
                        req_flags,
                        fence_id,
                    );
                }
                let fx = read_u32_le(req, 24);
                let fy = read_u32_le(req, 28);
                let fw = read_u32_le(req, 32);
                let fh = read_u32_le(req, 36);
                let res_id = read_u32_le(req, 40);
                let Some(res) = self.resources.get(&res_id) else {
                    return make_hdr_resp(
                        VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID,
                        req_flags,
                        fence_id,
                    );
                };
                if self.active_scanout_res == Some(res_id) {
                    let srect = self.scanout_rect.unwrap_or(ScanoutRect {
                        x: 0,
                        y: 0,
                        width: res.width,
                        height: res.height,
                    });
                    let rx0 = fx.max(srect.x);
                    let ry0 = fy.max(srect.y);
                    let rx1 = fx
                        .saturating_add(fw)
                        .min(srect.x.saturating_add(srect.width))
                        .min(res.width);
                    let ry1 = fy
                        .saturating_add(fh)
                        .min(srect.y.saturating_add(srect.height))
                        .min(res.height);
                    if rx1 > rx0 && ry1 > ry0 {
                        let flush_rect = ScanoutRect {
                            x: rx0,
                            y: ry0,
                            width: rx1 - rx0,
                            height: ry1 - ry0,
                        };
                        Self::blit_resource_region(
                            &self.display,
                            res,
                            flush_rect,
                            rx0 - srect.x,
                            ry0 - srect.y,
                        );
                    }
                }
                make_hdr_resp(VIRTIO_GPU_RESP_OK_NODATA, req_flags, fence_id)
            }
            VIRTIO_GPU_CMD_UPDATE_CURSOR | VIRTIO_GPU_CMD_MOVE_CURSOR => {
                self.process_cursor_command(req)
            }
            _ => make_hdr_resp(VIRTIO_GPU_RESP_ERR_UNSPEC, req_flags, fence_id),
        }
    }
}

impl VirtioDevice for VirtioGpu {
    fn device_id(&self) -> u32 {
        VIRTIO_DEVICE_GPU
    }

    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1 | VIRTIO_GPU_F_EDID
    }

    fn ack_features(&mut self, features: u64) {
        self.acked_features = features & self.features();
    }

    fn num_queues(&self) -> usize {
        2 // controlq (0), cursorq (1)
    }

    fn config_read(&self, offset: u64, size: u32) -> u64 {
        // virtio_gpu_config (16 bytes):
        //   0x00..0x04: events_read
        //   0x04..0x08: events_clear (reads as 0)
        //   0x08..0x0C: num_scanouts = 1
        //   0x0C..0x10: num_capsets  = 0
        let mut cfg = [0u8; 16];
        cfg[0..4].copy_from_slice(&self.events_read.to_le_bytes());
        cfg[8..12].copy_from_slice(&1u32.to_le_bytes());
        let mut val = 0u64;
        for i in 0..u64::from(size.min(8)) {
            let b = cfg.get((offset + i) as usize).copied().unwrap_or(0);
            val |= u64::from(b) << (i * 8);
        }
        val
    }

    fn config_write(&mut self, offset: u64, size: u32, val: u64) {
        // Writing bits to events_clear (0x04..0x08) clears matching bits in
        // events_read.
        let mut clear_mask = 0u32;
        for i in 0..u64::from(size.min(8)) {
            let off = offset + i;
            if (4..8).contains(&off) {
                let b = ((val >> (i * 8)) & 0xFF) as u32;
                clear_mask |= b << ((off - 4) * 8);
            }
        }
        self.events_read &= !clear_mask;
    }

    fn reset(&mut self) {
        self.active_scanout_res = None;
        self.scanout_rect = None;
        self.events_read = 0;
        self.resources.clear();
        self.acked_features = 0;
        self.display.reset(self.scanout_width, self.scanout_height);
    }

    fn handle_queue_space(
        &mut self,
        idx: u32,
        queue: &mut VirtQueue,
        space: &AddressSpace,
    ) -> u32 {
        if idx > 1 {
            return 0;
        }
        let Some(avail_idx) = queue.read_avail_idx_space(space) else {
            return 0;
        };
        let Some(mut used_idx) = queue.read_used_idx_space(space) else {
            return 0;
        };
        let mut processed = 0u32;
        while queue.last_avail_idx != avail_idx {
            let Some(desc_head) =
                queue.read_avail_ring_space(queue.last_avail_idx, space)
            else {
                break;
            };
            let Some(chain) = queue.walk_chain_space(desc_head, space) else {
                break;
            };
            let mut req_bytes = Vec::new();
            let mut write_descs = Vec::new();
            for desc in chain {
                if (desc.flags & VRING_DESC_F_WRITE) == 0 {
                    let mut chunk = vec![0u8; desc.len as usize];
                    if space.read_bytes(GPA::new(desc.addr), &mut chunk) {
                        req_bytes.extend_from_slice(&chunk);
                    }
                } else {
                    write_descs.push(desc);
                }
            }
            let resp = if idx == 1 {
                self.process_cursor_command(&req_bytes)
            } else {
                self.process_command(&req_bytes, space)
            };
            let mut written = 0usize;
            for desc in write_descs {
                if written >= resp.len() {
                    break;
                }
                let n = (desc.len as usize).min(resp.len() - written);
                if space.write_bytes(
                    GPA::new(desc.addr),
                    &resp[written..written + n],
                ) {
                    written += n;
                }
            }
            let _ = queue.write_used_space(
                used_idx,
                u32::from(desc_head),
                written as u32,
                space,
            );
            used_idx = used_idx.wrapping_add(1);
            queue.last_avail_idx = queue.last_avail_idx.wrapping_add(1);
            processed += 1;
        }
        if processed > 0 {
            let _ = queue.write_used_idx_space(used_idx, space);
        }
        processed
    }
}

fn read_from_backing(
    backing: &[BackingEntry],
    space: &AddressSpace,
    offset: u64,
    dst: &mut [u8],
) {
    let start_idx = backing.partition_point(|e| {
        e.prefix_off.saturating_add(u64::from(e.len)) <= offset
    });
    let mut written = 0usize;
    let mut cur_off = offset;
    for entry in &backing[start_idx..] {
        if written >= dst.len() {
            break;
        }
        let in_entry = cur_off.saturating_sub(entry.prefix_off);
        let entry_len = u64::from(entry.len);
        if in_entry >= entry_len {
            continue;
        }
        let to_copy =
            ((entry_len - in_entry) as usize).min(dst.len() - written);
        let gpa = entry.addr.wrapping_add(in_entry);
        let _ = space
            .read_bytes(GPA::new(gpa), &mut dst[written..written + to_copy]);
        written += to_copy;
        cur_off = cur_off.saturating_add(to_copy as u64);
    }
}

fn build_edid_1_3(width: u32, height: u32) -> [u8; EDID_BLOCK_SIZE] {
    let mut edid = [0u8; EDID_BLOCK_SIZE];
    // EDID 1.3 fixed header.
    edid[0..8]
        .copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
    // Manufacturer ID "MCH" (13, 3, 8) big-endian 5-bit packed = 0x3468.
    edid[8..10].copy_from_slice(&[0x34, 0x68]);
    // Product code = 1, serial number = 1, week = 1, year = 2025 (35).
    edid[10..12].copy_from_slice(&1u16.to_le_bytes());
    edid[12..16].copy_from_slice(&1u32.to_le_bytes());
    edid[16] = 1;
    edid[17] = 35;
    // EDID version 1.3.
    edid[18] = 1;
    edid[19] = 3;
    // Digital input, physical size in cm, gamma 2.20, RGB + preferred DTD 1.
    let w = width.clamp(1, 4095);
    let h = height.clamp(1, 4095);
    edid[20] = 0x80;
    edid[21] = (w / 38).clamp(1, 255) as u8;
    edid[22] = (h / 38).clamp(1, 255) as u8;
    edid[23] = 120;
    edid[24] = 0x0A;
    // Standard sRGB chromaticity coordinates.
    edid[25..35].copy_from_slice(&[
        0xEE, 0x91, 0xA3, 0x54, 0x4C, 0x99, 0x26, 0x0F, 0x50, 0x54,
    ]);
    // Established timings: 640x480@60, 800x600@60, 1024x768@60.
    edid[35] = 0x21;
    edid[36] = 0x08;
    edid[37] = 0x00;
    // Standard timings: 1280x800@60, 1280x720@60, 1024x768@60, 800x600@60,
    // 1920x1080@60, plus unused padding entries (0x01, 0x01).
    let std_timings: [[u8; 2]; 8] = [
        [0x81, 0x00], // 1280x800@60 (16:10)
        [0x81, 0xC0], // 1280x720@60 (16:9)
        [0x61, 0x40], // 1024x768@60 (4:3)
        [0x45, 0x40], // 800x600@60 (4:3)
        [0xD1, 0xC0], // 1920x1080@60 (16:9)
        [0x01, 0x01],
        [0x01, 0x01],
        [0x01, 0x01],
    ];
    for (i, pair) in std_timings.iter().enumerate() {
        edid[38 + i * 2..40 + i * 2].copy_from_slice(pair);
    }

    // Detailed Timing Descriptor 1 (preferred mode = w x h @ 60 Hz).
    let h_blank: u32 = 160;
    let v_blank: u32 = 30;
    let h_fp: u32 = 48;
    let h_sync: u32 = 32;
    let v_fp: u32 = 3;
    let v_sync: u32 = 6;
    let pclk_10khz = ((u64::from(w + h_blank) * u64::from(h + v_blank) * 60)
        / 10_000)
        .clamp(1, 65535) as u16;
    let h_mm = (w * 254 / 960).clamp(1, 4095);
    let v_mm = (h * 254 / 960).clamp(1, 4095);
    let dtd = &mut edid[54..72];
    dtd[0..2].copy_from_slice(&pclk_10khz.to_le_bytes());
    dtd[2] = (w & 0xFF) as u8;
    dtd[3] = (h_blank & 0xFF) as u8;
    dtd[4] = ((((w >> 8) & 0x0F) << 4) | ((h_blank >> 8) & 0x0F)) as u8;
    dtd[5] = (h & 0xFF) as u8;
    dtd[6] = (v_blank & 0xFF) as u8;
    dtd[7] = ((((h >> 8) & 0x0F) << 4) | ((v_blank >> 8) & 0x0F)) as u8;
    dtd[8] = (h_fp & 0xFF) as u8;
    dtd[9] = (h_sync & 0xFF) as u8;
    dtd[10] = (((v_fp & 0x0F) << 4) | (v_sync & 0x0F)) as u8;
    dtd[11] = ((((h_fp >> 8) & 0x03) << 6)
        | (((h_sync >> 8) & 0x03) << 4)
        | (((v_fp >> 4) & 0x03) << 2)
        | ((v_sync >> 4) & 0x03)) as u8;
    dtd[12] = (h_mm & 0xFF) as u8;
    dtd[13] = (v_mm & 0xFF) as u8;
    dtd[14] = ((((h_mm >> 8) & 0x0F) << 4) | ((v_mm >> 8) & 0x0F)) as u8;
    dtd[15] = 0;
    dtd[16] = 0;
    dtd[17] = 0x1E;

    // Descriptor 2: Monitor range limits (50-125 Hz V, 30-160 kHz H, 300 MHz).
    edid[72..90].copy_from_slice(&[
        0x00, 0x00, 0x00, 0xFD, 0x00, 50, 125, 30, 160, 30, 0x00, 0x0A, 0x20,
        0x20, 0x20, 0x20, 0x20, 0x20,
    ]);
    // Descriptor 3: Monitor name.
    edid[90..108].copy_from_slice(b"\x00\x00\x00\xFC\x00Machina GPU\n ");
    // Descriptor 4: Dummy descriptor.
    edid[108..113].copy_from_slice(&[0x00, 0x00, 0x00, 0x10, 0x00]);
    // Extension count = 0.
    edid[126] = 0;
    // Checksum byte so sum(edid[0..128]) == 0 (mod 256).
    let sum = edid[..127].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    edid[127] = 0u8.wrapping_sub(sum);
    edid
}

fn make_hdr_resp(resp_type: u32, req_flags: u32, fence_id: u64) -> Vec<u8> {
    let mut out = vec![0u8; CTRL_HDR_SIZE];
    out[0..4].copy_from_slice(&resp_type.to_le_bytes());
    let resp_flags = req_flags & VIRTIO_GPU_FLAG_FENCE;
    out[4..8].copy_from_slice(&resp_flags.to_le_bytes());
    out[8..16].copy_from_slice(&fence_id.to_le_bytes());
    out
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}
