//! Devicetree drivers for PCIe Bochs VGA (`bochs,display`, `machina,vga-pci`)
//! and VirtIO-GPU 2D PCI (`virtio,pci-gpu`).

use std::sync::Arc;

use machina_hw_core::display::DisplayControllerBase;
use machina_hw_core::dt::{
    DtBinding, DtDevice, DtDriver, DtError, DtInstance, DtProbeCtx, DtPropKind,
    DtPropSpec,
};
use machina_hw_core::pci::{PciAddress, PciDevice, PciHostBridge};
use machina_hw_virtio::pci::VirtioPciTransport;

use crate::vga::{BochsVgaPci, DEFAULT_VRAM_SIZE};
use crate::virtio_gpu::VirtioGpu;

static BOCHS_VGA_BINDING: DtBinding = DtBinding {
    compatible: &["bochs,display", "machina,vga-pci"],
    description: "Standard Bochs VBE DISPI PCIe VGA display controller",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "PCI BDF [bus device function] on parent PCIe bridge",
        },
        DtPropSpec {
            name: "machina,vram-bytes",
            kind: DtPropKind::U32,
            required: false,
            description: "Optional power of two VRAM BAR0 size in bytes",
        },
    ],
    phandle_deps: &[],
    on_bus: Some("pci"),
    provides_bus: None,
    device_type: None,
};

static VIRTIO_GPU_PCI_BINDING: DtBinding = DtBinding {
    compatible: &["virtio,pci-gpu"],
    description: "VirtIO 1.0 Modern PCI 2D GPU display controller",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "PCI BDF [bus device function] on parent PCIe bridge",
        },
        DtPropSpec {
            name: "machina,width",
            kind: DtPropKind::U32,
            required: false,
            description: "Initial scanout width in pixels (default 1024)",
        },
        DtPropSpec {
            name: "machina,height",
            kind: DtPropKind::U32,
            required: false,
            description: "Initial scanout height in pixels (default 768)",
        },
    ],
    phandle_deps: &[],
    on_bus: Some("pci"),
    provides_bus: None,
    device_type: None,
};

struct BochsVgaDriver;
struct VirtioGpuPciDriver;

/// Devicetree wrapper for [`BochsVgaPci`].
pub struct BochsVgaDt {
    vga: Arc<BochsVgaPci>,
}

impl BochsVgaDt {
    /// Return the probed [`BochsVgaPci`].
    #[must_use]
    pub fn device(&self) -> &Arc<BochsVgaPci> {
        &self.vga
    }
}

/// Devicetree wrapper for `virtio-gpu-pci`.
pub struct VirtioGpuPciDt {
    transport: Arc<VirtioPciTransport>,
    display: Arc<DisplayControllerBase>,
}

impl VirtioGpuPciDt {
    /// Return the probed [`VirtioPciTransport`].
    #[must_use]
    pub fn transport(&self) -> &Arc<VirtioPciTransport> {
        &self.transport
    }

    /// Return the shared [`DisplayControllerBase`] for attaching a window sink.
    #[must_use]
    pub fn display(&self) -> &Arc<DisplayControllerBase> {
        &self.display
    }
}

fn parse_bdf(ctx: &DtProbeCtx<'_>) -> Result<PciAddress, DtError> {
    let path = ctx.path();
    let reg = ctx.u32_list("reg")?;
    if reg.len() < 3 {
        return Err(DtError::InvalidProperty {
            node: path,
            prop: "reg".into(),
            reason: "expected [bus device function]".into(),
        });
    }
    PciAddress::new(reg[0] as u8, reg[1] as u8, reg[2] as u8).ok_or_else(|| {
        DtError::InvalidProperty {
            node: path,
            prop: "reg".into(),
            reason: "invalid PCI BDF".into(),
        }
    })
}

fn device_error(node: String, err: impl std::fmt::Display) -> DtError {
    DtError::Device {
        node,
        reason: err.to_string(),
    }
}

impl DtDriver for BochsVgaDriver {
    fn binding(&self) -> &'static DtBinding {
        &BOCHS_VGA_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let bridge = ctx.parent_bus::<PciHostBridge>()?;
        let bdf = parse_bdf(ctx)?;
        let vram = u64::from(
            ctx.u32_or("machina,vram-bytes", DEFAULT_VRAM_SIZE as u32)?,
        );
        let vga = BochsVgaPci::new(&path, vram);
        bridge
            .attach_device(bdf, Arc::clone(&vga) as Arc<dyn PciDevice>)
            .map_err(|e| device_error(path, e))?;
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(BochsVgaDt { vga }),
        })
    }
}

impl DtDevice for BochsVgaDt {
    fn reset(&self) {
        self.vga.reset();
    }
}

impl DtDriver for VirtioGpuPciDriver {
    fn binding(&self) -> &'static DtBinding {
        &VIRTIO_GPU_PCI_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let bridge = ctx.parent_bus::<PciHostBridge>()?;
        let bdf = parse_bdf(ctx)?;
        let width = ctx.u32_or("machina,width", 1024)?;
        let height = ctx.u32_or("machina,height", 768)?;
        let gpu = VirtioGpu::new(&path, width, height);
        let display = gpu.display();
        let transport = VirtioPciTransport::new(&path, Box::new(gpu));
        bridge
            .attach_device(bdf, Arc::clone(&transport) as Arc<dyn PciDevice>)
            .map_err(|e| device_error(path, e))?;
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(VirtioGpuPciDt { transport, display }),
        })
    }
}

impl DtDevice for VirtioGpuPciDt {
    fn reset(&self) {
        self.transport.reset();
    }
}

/// Devicetree drivers exported by `machina-hw-display`.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    static DRIVERS: [&'static dyn DtDriver; 2] =
        [&BochsVgaDriver, &VirtioGpuPciDriver];
    &DRIVERS
}
