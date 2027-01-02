//! Devicetree drivers for CFI parallel flash and NVMe 1.4 PCIe SSD.

use std::sync::Arc;

use machina_core::address::GPA;
use machina_hw_core::block::BlockBackend;
use machina_hw_core::dt::{
    DtBinding, DtDevice, DtDriver, DtError, DtInstance, DtPostBuildCtx,
    DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_hw_core::pci::{PciAddress, PciDevice, PciHostBridge};
use machina_memory::region::MemoryRegion;

use crate::nvme::NvmeController;
use crate::pflash::{PFlashCfi01, PFlashCfi01Config, PFlashCfi01Mmio};
use crate::{FlashMedia, MemBackend};

/// Erase block size of the flash, as on the reference machine.
const SECTOR_LEN: u64 = 256 * 1024;

static BINDING: DtBinding = DtBinding {
    compatible: &["cfi-flash"],
    description: "CFI parallel NOR flash",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window of the flash array",
        },
        DtPropSpec {
            name: "bank-width",
            kind: DtPropKind::U32,
            required: false,
            description: "Width of one flash bank in bytes",
        },
        DtPropSpec {
            name: "machina,drive",
            kind: DtPropKind::U32,
            required: false,
            description: "Index of the backing drive; erased flash if absent",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct PFlashDriver;

struct PFlashDt {
    flashes: Vec<Arc<PFlashCfi01<Arc<dyn BlockBackend>>>>,
}

fn bus_error(path: String, err: impl std::fmt::Display) -> DtError {
    DtError::Bus {
        node: path,
        reason: err.to_string(),
    }
}

fn invalid(path: String, prop: &str, reason: impl Into<String>) -> DtError {
    DtError::InvalidProperty {
        node: path,
        prop: prop.to_string(),
        reason: reason.into(),
    }
}

impl DtDriver for PFlashDriver {
    fn binding(&self) -> &'static DtBinding {
        &BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let count = ctx.mmio_count()?;
        if count == 0 {
            return Err(invalid(path, "reg", "no flash window is listed"));
        }
        let bank_width = ctx.u32_or("bank-width", 4)?;
        let bank_width = u8::try_from(bank_width)
            .map_err(|_| invalid(path.clone(), "bank-width", "too large"))?;

        let drive = ctx.drive()?;
        if drive.is_some() && count > 1 {
            return Err(invalid(
                path,
                "machina,drive",
                "a single drive cannot back multiple flash banks",
            ));
        }

        let mut flashes = Vec::with_capacity(count);
        let mut drive = drive;
        for index in 0..count {
            let (base, size) = ctx.mmio(index)?;
            let len = usize::try_from(size)
                .ok()
                .filter(|len| *len > 0 && *len <= MemBackend::MAX_SIZE)
                .ok_or_else(|| {
                    invalid(path.clone(), "reg", "unsupported size")
                })?;
            let (sector_len, num_blocks) = if size % SECTOR_LEN == 0 {
                (SECTOR_LEN, size / SECTOR_LEN)
            } else {
                (size, 1)
            };
            let num_blocks = u32::try_from(num_blocks)
                .map_err(|_| invalid(path.clone(), "reg", "too many blocks"))?;

            // Without a drive the flash starts in the erased state of NOR
            // flash, where every bit reads as one.
            let backend: Arc<dyn BlockBackend> = match drive.take() {
                Some(drive) if drive.size() != size => {
                    return Err(invalid(
                        path,
                        "machina,drive",
                        format!(
                            "drive is {} bytes, flash window is {size}",
                            drive.size()
                        ),
                    ));
                }
                Some(drive) => drive,
                None => Arc::new(MemBackend::new(vec![0xff; len], false)),
            };
            let bank_name = if count == 1 {
                name.clone()
            } else {
                format!("{name}.{index}")
            };
            let media = FlashMedia::new(
                backend,
                u32::try_from(sector_len).unwrap_or(u32::MAX),
            )
            .map_err(|e| bus_error(path.clone(), e))?;
            let flash = Arc::new(
                PFlashCfi01::new_named(
                    &bank_name,
                    media,
                    PFlashCfi01Config {
                        bank_width,
                        device_width: bank_width.min(2),
                        sector_len,
                        num_blocks,
                        ident0: 0x89,
                        ident1: 0x18,
                        ..PFlashCfi01Config::default()
                    },
                )
                .map_err(|e| {
                    invalid(path.clone(), "bank-width", e.to_string())
                })?,
            );
            flash
                .attach_to_bus(ctx.sysbus())
                .map_err(|e| bus_error(path.clone(), e))?;
            let region = MemoryRegion::io(
                &bank_name,
                size,
                Arc::new(PFlashCfi01Mmio(Arc::clone(&flash))),
            );
            flash
                .register_mmio(region, GPA::new(base))
                .map_err(|e| bus_error(path.clone(), e))?;
            flashes.push(flash);
        }

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(PFlashDt { flashes }),
        })
    }
}

impl DtDevice for PFlashDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        for flash in &self.flashes {
            flash
                .realize_onto(sysbus, space)
                .map_err(|e| bus_error(path.clone(), e))?;
        }
        Ok(())
    }

    fn reset(&self) {
        for flash in &self.flashes {
            flash.reset_runtime();
        }
    }
}

static NVME_BINDING: DtBinding = DtBinding {
    compatible: &["machina,pci-nvme"],
    description: "NVMe 1.4 PCIe SSD controller",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description:
                "PCI BDF [bus device function] on parent PCIe host bridge",
        },
        DtPropSpec {
            name: "machina,drive",
            kind: DtPropKind::U32,
            required: false,
            description: "Optional host -drive index; falls back to RAM disk",
        },
        DtPropSpec {
            name: "machina,size-bytes",
            kind: DtPropKind::U32,
            required: false,
            description: "In-memory disk size when machina,drive is omitted",
        },
    ],
    phandle_deps: &[],
    on_bus: Some("pci"),
    provides_bus: None,
    device_type: None,
};

struct NvmePciDriver;

/// Devicetree-probed NVMe 1.4 PCIe controller instance.
pub struct NvmePciDt {
    controller: Arc<NvmeController>,
}

impl NvmePciDt {
    /// Return the probed [`NvmeController`].
    #[must_use]
    pub fn controller(&self) -> &Arc<NvmeController> {
        &self.controller
    }
}

fn device_error(path: String, err: impl std::fmt::Display) -> DtError {
    DtError::Device {
        node: path,
        reason: err.to_string(),
    }
}

impl DtDriver for NvmePciDriver {
    fn binding(&self) -> &'static DtBinding {
        &NVME_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let bridge = ctx.parent_bus::<PciHostBridge>()?;
        let reg = ctx.u32_list("reg")?;
        if reg.len() < 3 {
            return Err(invalid(path, "reg", "expected [bus device function]"));
        }
        let bdf = PciAddress::new(reg[0] as u8, reg[1] as u8, reg[2] as u8)
            .ok_or_else(|| {
                invalid(
                    path.clone(),
                    "reg",
                    "invalid PCI BDF (device < 32, function < 8)",
                )
            })?;
        let backend: Arc<dyn BlockBackend> = if let Some(drive) = ctx.drive()? {
            drive
        } else {
            let requested = ctx.u32_or("machina,size-bytes", 65536)? as usize;
            let aligned = requested.clamp(512, MemBackend::MAX_SIZE);
            let size = aligned.div_ceil(512) * 512;
            Arc::new(MemBackend::new(vec![0u8; size], false))
        };
        let controller = NvmeController::new(&path, backend);
        bridge
            .attach_device(bdf, Arc::clone(&controller) as Arc<dyn PciDevice>)
            .map_err(|e| device_error(path, e))?;
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(NvmePciDt { controller }),
        })
    }
}

impl DtDevice for NvmePciDt {
    fn reset(&self) {
        self.controller.reset();
    }
}

static DRIVER: PFlashDriver = PFlashDriver;
static NVME_DRIVER: NvmePciDriver = NvmePciDriver;
static DRIVERS: [&dyn DtDriver; 2] = [&DRIVER, &NVME_DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
