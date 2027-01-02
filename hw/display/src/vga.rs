//! Standard Bochs VBE DISPI PCIe VGA display controller (`bochs,display` /
//! `machina,vga-pci`) inheriting [`PciDeviceBase`] and
//! [`DisplayControllerBase`].
//!
//! Exposes standard PCI ID `1234:1111` (VGA compatible controller):
//! - BAR0: linear VRAM framebuffer (default 16 MiB, configurable power of two)
//! - BAR2: MMIO register window (`0x400..0x420` legacy VGA ports,
//!   `0x500..0x516` Bochs VBE DISPI 16-bit registers)

use std::sync::Arc;

use machina_core::device_cell::DeviceRegs;
use machina_hw_core::display::{
    DirtyRect, DisplayControllerBase, DisplaySink, DisplaySurface, PixelFormat,
};
use machina_hw_core::irq::InterruptSource;
use machina_hw_core::pci::{
    MsiSink, PciBarKind, PciBarSpec, PciDevice, PciDeviceBase, PciDeviceId,
};
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MmioOps;

/// Standard Bochs PCIe VGA Vendor/Device ID recognized by UEFI GOP, Linux
/// `bochs_drm`, and unmodified Windows Basic Display Adapter.
pub const BOCHS_VGA_VENDOR_ID: u16 = 0x1234;
pub const BOCHS_VGA_DEVICE_ID: u16 = 0x1111;
/// Default linear VRAM size (16 MiB).
pub const DEFAULT_VRAM_SIZE: u64 = 16 * 1024 * 1024;
/// BAR2 MMIO register window size (4 KiB).
pub const VGA_MMIO_BAR_SIZE: u64 = 0x1000;

/// Bochs VBE DISPI identification constant (`B0C5`).
pub const VBE_DISPI_ID5: u16 = 0xB0C5;
/// Bochs VBE DISPI MMIO base inside BAR2.
pub const BOCHS_DISPI_MMIO_BASE: u64 = 0x0500;
/// Legacy VGA I/O MMIO mirror inside BAR2 (`0x3C0..0x3DF` -> `0x400..0x41F`).
pub const VGA_IO_MMIO_BASE: u64 = 0x0400;

/// VBE DISPI register indices (each register is 16-bit at `0x500 + idx * 2`).
pub const VBE_DISPI_INDEX_ID: usize = 0;
pub const VBE_DISPI_INDEX_XRES: usize = 1;
pub const VBE_DISPI_INDEX_YRES: usize = 2;
pub const VBE_DISPI_INDEX_BPP: usize = 3;
pub const VBE_DISPI_INDEX_ENABLE: usize = 4;
pub const VBE_DISPI_INDEX_BANK: usize = 5;
pub const VBE_DISPI_INDEX_VIRT_WIDTH: usize = 6;
pub const VBE_DISPI_INDEX_VIRT_HEIGHT: usize = 7;
pub const VBE_DISPI_INDEX_X_OFFSET: usize = 8;
pub const VBE_DISPI_INDEX_Y_OFFSET: usize = 9;
pub const VBE_DISPI_INDEX_VIDEO_MEMORY_64K: usize = 10;
const VBE_DISPI_NUM_REGS: usize = 11;

/// `VBE_DISPI_INDEX_ENABLE` flags.
pub const VBE_DISPI_ENABLED: u16 = 0x0001;
pub const VBE_DISPI_LFB_ENABLED: u16 = 0x0040;
pub const VBE_DISPI_NOCLEARMEM: u16 = 0x0080;

const DEFAULT_WIDTH: u32 = 640;
const DEFAULT_HEIGHT: u32 = 480;

struct BochsVgaRegs {
    vram: Vec<u8>,
    dispi: [u16; VBE_DISPI_NUM_REGS],
    vga_io: [u8; 0x20],
}

impl BochsVgaRegs {
    fn new(vram_size: usize) -> Self {
        let mut r = Self {
            vram: vec![0u8; vram_size],
            dispi: [0u16; VBE_DISPI_NUM_REGS],
            vga_io: [0u8; 0x20],
        };
        r.reset_dispi();
        r
    }

    fn reset_dispi(&mut self) {
        self.dispi = [0u16; VBE_DISPI_NUM_REGS];
        self.dispi[VBE_DISPI_INDEX_ID] = VBE_DISPI_ID5;
        self.dispi[VBE_DISPI_INDEX_XRES] = DEFAULT_WIDTH as u16;
        self.dispi[VBE_DISPI_INDEX_YRES] = DEFAULT_HEIGHT as u16;
        self.dispi[VBE_DISPI_INDEX_BPP] = 32;
        self.dispi[VBE_DISPI_INDEX_VIDEO_MEMORY_64K] =
            (self.vram.len() / 65536) as u16;
        self.vga_io = [0u8; 0x20];
    }

    fn pixel_format(&self) -> PixelFormat {
        match self.dispi[VBE_DISPI_INDEX_BPP] {
            16 => PixelFormat::Rgb565,
            24 => PixelFormat::Bgr888,
            _ => PixelFormat::Xrgb8888,
        }
    }

    fn active_geometry(&self) -> Option<(u32, u32, usize, PixelFormat)> {
        if (self.dispi[VBE_DISPI_INDEX_ENABLE] & VBE_DISPI_ENABLED) == 0 {
            return None;
        }
        let w = u32::from(self.dispi[VBE_DISPI_INDEX_XRES]);
        let h = u32::from(self.dispi[VBE_DISPI_INDEX_YRES]);
        if w == 0 || h == 0 || w > 4096 || h > 4096 {
            return None;
        }
        let fmt = self.pixel_format();
        let virt_w = u32::from(self.dispi[VBE_DISPI_INDEX_VIRT_WIDTH]).max(w);
        let stride = (virt_w as usize).saturating_mul(fmt.bytes_per_pixel());
        Some((w, h, stride, fmt))
    }
}

/// Standard Bochs PCIe VGA endpoint composing [`PciDeviceBase`] and
/// [`DisplayControllerBase`].
pub struct BochsVgaPci {
    pci: PciDeviceBase,
    display: DisplayControllerBase,
    regs: DeviceRegs<BochsVgaRegs>,
}

impl BochsVgaPci {
    /// Construct a new Bochs VGA PCIe endpoint with power of two `vram_size`.
    #[must_use]
    pub fn new(name: &str, vram_size: u64) -> Arc<Self> {
        let vram_size = vram_size.max(65536).next_power_of_two();
        let pci = PciDeviceBase::new(
            name,
            PciDeviceId {
                vendor_id: BOCHS_VGA_VENDOR_ID,
                device_id: BOCHS_VGA_DEVICE_ID,
                revision: 0x02,
                prog_if: 0x00,
                subclass: 0x00,
                class_code: 0x03, // Display / VGA compatible controller
                subsys_vendor_id: 0x1AF4,
                subsys_id: 0x1100,
                interrupt_pin: 0,
            },
        );
        let _ = pci.add_pcie_capability(0);
        let dev = Arc::new(Self {
            pci,
            display: DisplayControllerBase::new(
                name,
                DEFAULT_WIDTH,
                DEFAULT_HEIGHT,
            ),
            regs: DeviceRegs::new(BochsVgaRegs::new(vram_size as usize)),
        });
        let _ = dev.pci.register_bar(
            0,
            vram_size,
            PciBarKind::Mem32,
            Arc::new(VgaVramBar(Arc::clone(&dev))),
        );
        let _ = dev.pci.register_bar(
            2,
            VGA_MMIO_BAR_SIZE,
            PciBarKind::Mem32,
            Arc::new(VgaMmioBar(Arc::clone(&dev))),
        );
        dev
    }

    /// Attach a native window or headless [`DisplaySink`].
    pub fn add_sink(&self, sink: Arc<dyn DisplaySink>) {
        self.display.add_sink(sink);
    }

    /// Return a snapshot of the rendered scanout [`DisplaySurface`].
    #[must_use]
    pub fn snapshot(&self) -> DisplaySurface {
        self.display.snapshot()
    }

    /// Force a full VRAM -> [`DisplaySurface`] refresh and notify sinks.
    pub fn refresh_scanout(&self) {
        let geom = self.regs.borrow().active_geometry();
        let Some((w, h, stride, fmt)) = geom else {
            return;
        };
        let vram_copy = {
            let r = self.regs.borrow();
            let bytes_needed = stride.saturating_mul(h as usize);
            let avail = bytes_needed.min(r.vram.len());
            r.vram[..avail].to_vec()
        };
        self.display.set_enabled(true);
        self.display.resize(w, h);
        self.display.update_and_flush(
            DirtyRect {
                x: 0,
                y: 0,
                width: w,
                height: h,
            },
            |surf| {
                surf.blit_raw(&vram_copy, stride, fmt, 0, 0, w, h);
            },
        );
    }

    fn vram_read(&self, offset: u64, size: u32) -> u64 {
        let r = self.regs.borrow();
        let off = offset as usize;
        let len = (size as usize).min(8);
        let mut val = 0u64;
        for i in 0..len {
            if let Some(&b) = r.vram.get(off + i) {
                val |= u64::from(b) << (i * 8);
            }
        }
        val
    }

    fn vram_write(&self, offset: u64, size: u32, val: u64) {
        let dirty_info = {
            let mut r = self.regs.borrow();
            let off = offset as usize;
            let len = (size as usize).min(8);
            for i in 0..len {
                if let Some(slot) = r.vram.get_mut(off + i) {
                    *slot = ((val >> (i * 8)) & 0xFF) as u8;
                }
            }
            r.active_geometry().and_then(|(w, h, stride, fmt)| {
                if stride == 0 {
                    return None;
                }
                let start_row = (off / stride) as u32;
                let end_row = ((off.saturating_add(len).saturating_sub(1))
                    / stride) as u32;
                if start_row >= h {
                    return None;
                }
                let rows = end_row.min(h - 1) - start_row + 1;
                let byte_start = (start_row as usize) * stride;
                let byte_end =
                    ((start_row + rows) as usize * stride).min(r.vram.len());
                Some((
                    w,
                    start_row,
                    rows,
                    stride,
                    fmt,
                    r.vram[byte_start..byte_end].to_vec(),
                ))
            })
        };
        if let Some((w, start_row, rows, stride, fmt, slice)) = dirty_info {
            self.display.update_and_flush(
                DirtyRect {
                    x: 0,
                    y: start_row,
                    width: w,
                    height: rows,
                },
                |surf| {
                    surf.blit_raw(&slice, stride, fmt, 0, start_row, w, rows);
                },
            );
        }
    }

    fn mmio_read(&self, offset: u64, size: u32) -> u64 {
        let r = self.regs.borrow();
        if (BOCHS_DISPI_MMIO_BASE
            ..BOCHS_DISPI_MMIO_BASE + (VBE_DISPI_NUM_REGS as u64) * 2)
            .contains(&offset)
        {
            let idx = ((offset - BOCHS_DISPI_MMIO_BASE) / 2) as usize;
            return u64::from(r.dispi[idx]);
        }
        if (VGA_IO_MMIO_BASE..VGA_IO_MMIO_BASE + 0x20).contains(&offset) {
            let idx = (offset - VGA_IO_MMIO_BASE) as usize;
            let mut val = 0u64;
            for i in 0..(size as usize).min(4) {
                if let Some(&b) = r.vga_io.get(idx + i) {
                    val |= u64::from(b) << (i * 8);
                }
            }
            return val;
        }
        0
    }

    fn mmio_write(&self, offset: u64, size: u32, val: u64) {
        if (BOCHS_DISPI_MMIO_BASE
            ..BOCHS_DISPI_MMIO_BASE + (VBE_DISPI_NUM_REGS as u64) * 2)
            .contains(&offset)
        {
            let idx = ((offset - BOCHS_DISPI_MMIO_BASE) / 2) as usize;
            let mut need_refresh = false;
            {
                let mut r = self.regs.borrow();
                match idx {
                    VBE_DISPI_INDEX_ID | VBE_DISPI_INDEX_VIDEO_MEMORY_64K => {}
                    VBE_DISPI_INDEX_ENABLE => {
                        let v = val as u16;
                        r.dispi[idx] = v;
                        if (v & VBE_DISPI_ENABLED) != 0 {
                            if (v & VBE_DISPI_NOCLEARMEM) == 0 {
                                r.vram.fill(0);
                            }
                            need_refresh = true;
                        }
                    }
                    _ => {
                        r.dispi[idx] = val as u16;
                        if (r.dispi[VBE_DISPI_INDEX_ENABLE] & VBE_DISPI_ENABLED)
                            != 0
                        {
                            need_refresh = true;
                        }
                    }
                }
            }
            if need_refresh {
                self.refresh_scanout();
            } else if idx == VBE_DISPI_INDEX_ENABLE {
                self.display.set_enabled(false);
            }
            return;
        }
        if (VGA_IO_MMIO_BASE..VGA_IO_MMIO_BASE + 0x20).contains(&offset) {
            let mut r = self.regs.borrow();
            let idx = (offset - VGA_IO_MMIO_BASE) as usize;
            for i in 0..(size as usize).min(4) {
                if let Some(slot) = r.vga_io.get_mut(idx + i) {
                    *slot = ((val >> (i * 8)) & 0xFF) as u8;
                }
            }
        }
    }
}

struct VgaVramBar(Arc<BochsVgaPci>);
impl MmioOps for VgaVramBar {
    fn read(&self, offset: u64, size: u32) -> u64 {
        self.0.vram_read(offset, size)
    }

    fn write(&self, offset: u64, size: u32, val: u64) {
        self.0.vram_write(offset, size, val);
    }
}

struct VgaMmioBar(Arc<BochsVgaPci>);
impl MmioOps for VgaMmioBar {
    fn read(&self, offset: u64, size: u32) -> u64 {
        self.0.mmio_read(offset, size)
    }

    fn write(&self, offset: u64, size: u32, val: u64) {
        self.0.mmio_write(offset, size, val);
    }
}

impl PciDevice for BochsVgaPci {
    fn name(&self) -> &str {
        self.pci.name()
    }

    fn config_read(&self, offset: usize, size: u32) -> u64 {
        self.pci.config_read(offset, size)
    }

    fn config_write(&self, offset: usize, size: u32, val: u64) {
        self.pci.config_write(offset, size, val);
    }

    fn bars(&self) -> Vec<PciBarSpec> {
        self.pci.bars()
    }

    fn active_bar(&self, index: usize) -> Option<(u64, u64, PciBarKind)> {
        self.pci.active_bar(index)
    }

    fn attach_dma(&self, space: Arc<AddressSpace>) {
        self.pci.attach_dma(space);
    }

    fn attach_intx(&self, irq: InterruptSource) {
        self.pci.attach_intx(irq);
    }

    fn attach_msi(&self, sink: MsiSink) {
        self.pci.attach_msi(sink);
    }

    fn reset(&self) {
        {
            let mut r = self.regs.borrow();
            r.vram.fill(0);
            r.reset_dispi();
        }
        self.display.reset(DEFAULT_WIDTH, DEFAULT_HEIGHT);
        self.pci.reset();
    }
}
