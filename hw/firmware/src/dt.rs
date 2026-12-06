//! Devicetree driver for the QEMU firmware configuration interface.

use std::sync::Arc;

use machina_core::address::GPA;
use machina_hw_core::dt::{
    DtBinding, DtDevice, DtDriver, DtError, DtInstance, DtPostBuildCtx,
    DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_memory::region::MemoryRegion;

use crate::{FwCfg, FwCfgMmio};

static BINDING: DtBinding = DtBinding {
    compatible: &["qemu,fw-cfg-mmio"],
    description: "QEMU firmware configuration interface",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window of the register block",
        },
        DtPropSpec {
            name: "dma-coherent",
            kind: DtPropKind::Bool,
            required: false,
            description: "The DMA interface is cache coherent",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

/// Data register at 0, selector at 8 and the 64-bit DMA address at 0x10.
const REG_BLOCK_LEN: u64 = 0x18;

struct FwCfgDriver;

/// Instance of the firmware configuration device built from a node.
pub struct FwCfgDt {
    fw_cfg: Arc<FwCfg>,
}

fn bus_error(path: String, err: impl std::fmt::Display) -> DtError {
    DtError::Bus {
        node: path,
        reason: err.to_string(),
    }
}

impl DtDriver for FwCfgDriver {
    fn binding(&self) -> &'static DtBinding {
        &BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, REG_BLOCK_LEN)?;

        // The entries are populated by the boot protocol, not by probe.
        let fw_cfg = FwCfg::new_named(&name);
        fw_cfg
            .attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(FwCfgMmio::new(Arc::clone(&fw_cfg))),
        );
        fw_cfg
            .register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(FwCfgDt { fw_cfg }),
        })
    }
}

impl FwCfgDt {
    /// Returns the probed firmware configuration device.
    #[must_use]
    pub fn device(&self) -> &Arc<FwCfg> {
        &self.fw_cfg
    }
}

impl DtDevice for FwCfgDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.fw_cfg
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.fw_cfg.reset_runtime();
    }
}

static DRIVER: FwCfgDriver = FwCfgDriver;
static DRIVERS: [&dyn DtDriver; 1] = [&DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
