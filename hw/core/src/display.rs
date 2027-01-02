//! Canonical display surface, framebuffer format conversion, dirty region
//! tracking, and [`DisplayControllerBase`] parent class (`TYPE_DISPLAY_DEVICE`).
//!
//! All graphics devices (Bochs/PCIe VGA, VirtIO-GPU, SoC LCD/HDMI display
//! controllers) embed [`DisplayControllerBase`] and push updates to attached
//! [`DisplaySink`] frontends (native host window renderer or headless capture).

use std::sync::{Arc, Mutex};

/// Pixel encoding used by guest framebuffers or 2D GPU resources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// 32-bit little endian `0x00RRGGBB` (B, G, R, X in memory).
    Xrgb8888,
    /// 32-bit little endian `0x00BBGGRR` (R, G, B, X in memory).
    Xbgr8888,
    /// 32-bit big endian `0xRRGGBBXX` (X, B, G, R in memory).
    Bgrx8888,
    /// 24-bit packed `B, G, R`.
    Bgr888,
    /// 16-bit little endian `R5G6B5`.
    Rgb565,
}

impl PixelFormat {
    /// Bytes occupied by one pixel in guest memory.
    #[must_use]
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Xrgb8888 | Self::Xbgr8888 | Self::Bgrx8888 => 4,
            Self::Bgr888 => 3,
            Self::Rgb565 => 2,
        }
    }

    /// Decode one pixel from `bytes` into canonical `0x00RRGGBB` host format.
    #[must_use]
    pub fn decode_xrgb8888(self, bytes: &[u8]) -> u32 {
        match self {
            Self::Xrgb8888 => {
                if bytes.len() < 4 {
                    return 0;
                }
                let b = u32::from(bytes[0]);
                let g = u32::from(bytes[1]);
                let r = u32::from(bytes[2]);
                (r << 16) | (g << 8) | b
            }
            Self::Xbgr8888 => {
                if bytes.len() < 4 {
                    return 0;
                }
                let r = u32::from(bytes[0]);
                let g = u32::from(bytes[1]);
                let b = u32::from(bytes[2]);
                (r << 16) | (g << 8) | b
            }
            Self::Bgrx8888 => {
                if bytes.len() < 4 {
                    return 0;
                }
                let r = u32::from(bytes[3]);
                let g = u32::from(bytes[2]);
                let b = u32::from(bytes[1]);
                (r << 16) | (g << 8) | b
            }
            Self::Bgr888 => {
                if bytes.len() < 3 {
                    return 0;
                }
                let b = u32::from(bytes[0]);
                let g = u32::from(bytes[1]);
                let r = u32::from(bytes[2]);
                (r << 16) | (g << 8) | b
            }
            Self::Rgb565 => {
                if bytes.len() < 2 {
                    return 0;
                }
                let raw = u16::from_le_bytes([bytes[0], bytes[1]]);
                let r5 = u32::from((raw >> 11) & 0x1F);
                let g6 = u32::from((raw >> 5) & 0x3F);
                let b5 = u32::from(raw & 0x1F);
                let r = (r5 << 3) | (r5 >> 2);
                let g = (g6 << 2) | (g6 >> 4);
                let b = (b5 << 3) | (b5 >> 2);
                (r << 16) | (g << 8) | b
            }
        }
    }
}

/// Rectangular damage region in surface pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Host canonical `0x00RRGGBB` framebuffer surface ready for native window
/// presentation or headless frame inspection.
#[derive(Debug, Clone)]
pub struct DisplaySurface {
    width: u32,
    height: u32,
    pixels: Vec<u32>,
    generation: u64,
}

impl DisplaySurface {
    /// Allocate a black surface of `width x height` pixels.
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        let len = (width as usize).saturating_mul(height as usize);
        Self {
            width,
            height,
            pixels: vec![0; len],
            generation: 0,
        }
    }

    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Monotonically incremented counter bumped on every resize or flush.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Canonical `0x00RRGGBB` pixel buffer (`width * height` entries).
    #[must_use]
    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    /// Read one pixel at `(x, y)` in `0x00RRGGBB` format.
    #[must_use]
    pub fn pixel_at(&self, x: u32, y: u32) -> Option<u32> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let idx = (y as usize) * (self.width as usize) + (x as usize);
        self.pixels.get(idx).copied()
    }

    /// Resize the surface, clearing pixels to black and bumping generation.
    pub fn resize(&mut self, width: u32, height: u32) {
        if self.width == width && self.height == height {
            return;
        }
        self.width = width;
        self.height = height;
        self.pixels = vec![0; (width as usize).saturating_mul(height as usize)];
        self.generation = self.generation.wrapping_add(1);
    }

    /// Write one canonical `0x00RRGGBB` pixel at `(x, y)`.
    pub fn set_pixel(&mut self, x: u32, y: u32, rgb: u32) {
        if x < self.width && y < self.height {
            let idx = (y as usize) * (self.width as usize) + (x as usize);
            self.pixels[idx] = rgb & 0x00FF_FFFF;
        }
    }

    /// Blit a guest framebuffer region encoded in `format` with `src_stride`
    /// bytes per row into `(dst_x, dst_y, rect_w, rect_h)`.
    #[allow(clippy::too_many_arguments)]
    pub fn blit_raw(
        &mut self,
        src: &[u8],
        src_stride: usize,
        format: PixelFormat,
        dst_x: u32,
        dst_y: u32,
        rect_w: u32,
        rect_h: u32,
    ) {
        let bpp = format.bytes_per_pixel();
        let max_y = rect_h.min(self.height.saturating_sub(dst_y));
        let max_x = rect_w.min(self.width.saturating_sub(dst_x));
        for row in 0..max_y {
            let src_row_off = (row as usize).saturating_mul(src_stride);
            let dst_row_off = ((dst_y + row) as usize)
                .saturating_mul(self.width as usize)
                + (dst_x as usize);
            for col in 0..max_x {
                let off = src_row_off + (col as usize) * bpp;
                if off + bpp > src.len() {
                    break;
                }
                self.pixels[dst_row_off + (col as usize)] =
                    format.decode_xrgb8888(&src[off..off + bpp]);
            }
        }
        self.generation = self.generation.wrapping_add(1);
    }

    /// Serialize this surface as a binary P6 PPM image for debugging or test
    /// inspection.
    #[must_use]
    pub fn to_ppm_bytes(&self) -> Vec<u8> {
        let header = format!("P6\n{} {}\n255\n", self.width, self.height);
        let mut out = Vec::with_capacity(header.len() + self.pixels.len() * 3);
        out.extend_from_slice(header.as_bytes());
        for &px in &self.pixels {
            out.push(((px >> 16) & 0xFF) as u8);
            out.push(((px >> 8) & 0xFF) as u8);
            out.push((px & 0xFF) as u8);
        }
        out
    }
}

/// Frontend sink receiving rendered scanout updates from a
/// [`DisplayControllerBase`] (native host window renderer or headless sink).
pub trait DisplaySink: Send + Sync {
    /// Invoked whenever the scanout surface resizes or flushes a dirty rect.
    fn on_surface_update(&self, surface: &DisplaySurface, dirty: DirtyRect);
}

struct DisplayState {
    surface: DisplaySurface,
    enabled: bool,
    sinks: Vec<Arc<dyn DisplaySink>>,
}

/// Reusable parent base class (`TYPE_DISPLAY_DEVICE`) for all display and GPU
/// controllers (Bochs VGA PCI, VirtIO-GPU, SoC framebuffer controllers).
pub struct DisplayControllerBase {
    name: String,
    state: Mutex<DisplayState>,
}

impl DisplayControllerBase {
    /// Create a display controller base initialized to `width x height`.
    #[must_use]
    pub fn new(name: impl Into<String>, width: u32, height: u32) -> Self {
        Self {
            name: name.into(),
            state: Mutex::new(DisplayState {
                surface: DisplaySurface::new(width, height),
                enabled: false,
                sinks: Vec::new(),
            }),
        }
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Attach a native window or headless [`DisplaySink`].
    pub fn add_sink(&self, sink: Arc<dyn DisplaySink>) {
        self.state.lock().unwrap().sinks.push(sink);
    }

    /// Enable or disable scanout output.
    pub fn set_enabled(&self, enabled: bool) {
        self.state.lock().unwrap().enabled = enabled;
    }

    /// Return whether scanout is currently enabled.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.state.lock().unwrap().enabled
    }

    /// Resize the active scanout surface and notify attached sinks.
    pub fn resize(&self, width: u32, height: u32) {
        let (snapshot, sinks) = {
            let mut st = self.state.lock().unwrap();
            st.surface.resize(width, height);
            (st.surface.clone(), st.sinks.clone())
        };
        let dirty = DirtyRect {
            x: 0,
            y: 0,
            width,
            height,
        };
        for sink in sinks {
            sink.on_surface_update(&snapshot, dirty);
        }
    }

    /// Update the surface via `updater` and flush `dirty` to all attached sinks.
    pub fn update_and_flush(
        &self,
        dirty: DirtyRect,
        updater: impl FnOnce(&mut DisplaySurface),
    ) {
        let (snapshot, sinks) = {
            let mut st = self.state.lock().unwrap();
            updater(&mut st.surface);
            (st.surface.clone(), st.sinks.clone())
        };
        for sink in sinks {
            sink.on_surface_update(&snapshot, dirty);
        }
    }

    /// Return a cloned snapshot of the current scanout surface.
    #[must_use]
    pub fn snapshot(&self) -> DisplaySurface {
        self.state.lock().unwrap().surface.clone()
    }

    /// Clear surface pixels and mark scanout disabled on reset.
    pub fn reset(&self, default_width: u32, default_height: u32) {
        let mut st = self.state.lock().unwrap();
        st.enabled = false;
        st.surface = DisplaySurface::new(default_width, default_height);
    }
}
