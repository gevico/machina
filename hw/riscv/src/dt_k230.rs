//! Devicetree drivers for Canaan K230 SoC peripherals.

use std::sync::Arc;

use machina_core::address::GPA;
use machina_hw_core::dt::{
    DtBinding, DtDevice, DtDriver, DtError, DtInstance, DtPostBuildCtx,
    DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_memory::region::MemoryRegion;

use crate::k230_gzip_dma::{
    K230GzipDma, K230GzipDmaMmio, K230_GZIP_DMA_MMIO_SIZE,
};
use crate::k230_kpu::{
    K230Kpu, K230KpuCfgMmio, K230KpuL2Mmio, K230_KPU_CFG_MMIO_SIZE,
};
use crate::k230_pufs::{K230Pufs, K230PufsMmio, K230_PUFS_MMIO_SIZE};

static KPU_BINDING: DtBinding = DtBinding {
    compatible: &["machina,k230-kpu"],
    description: "Canaan K230 KPU accelerator",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO windows of the L2 cache and CFG registers",
        },
        DtPropSpec {
            name: "reg-names",
            kind: DtPropKind::Strs,
            required: false,
            description: "Names of the MMIO windows (\"l2-cache\" and \"cfg\")",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static GZIP_DMA_BINDING: DtBinding = DtBinding {
    compatible: &["machina,k230-gzip-dma"],
    description: "Canaan K230 GSDMA and gzip decompressor",
    properties: &[DtPropSpec {
        name: "reg",
        kind: DtPropKind::U32List,
        required: true,
        description: "MMIO window of the GSDMA and gzip register blocks",
    }],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static PUFS_BINDING: DtBinding = DtBinding {
    compatible: &["machina,k230-pufs"],
    description: "Canaan K230 PUFS security and hash engine",
    properties: &[DtPropSpec {
        name: "reg",
        kind: DtPropKind::U32List,
        required: true,
        description: "MMIO window of the PUFS register block",
    }],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

fn bus_error(path: String, err: impl std::fmt::Display) -> DtError {
    DtError::Bus {
        node: path,
        reason: err.to_string(),
    }
}

fn find_reg_index(
    path: &str,
    names: &[String],
    target: &str,
) -> Result<usize, DtError> {
    let mut matches = names
        .iter()
        .enumerate()
        .filter_map(|(idx, name)| (name == target).then_some(idx));
    let Some(first) = matches.next() else {
        return Err(DtError::InvalidProperty {
            node: path.to_string(),
            prop: String::from("reg-names"),
            reason: format!("missing \"{target}\" entry"),
        });
    };
    if matches.next().is_some() {
        return Err(DtError::InvalidProperty {
            node: path.to_string(),
            prop: String::from("reg-names"),
            reason: format!("duplicate \"{target}\" entry"),
        });
    }
    Ok(first)
}

pub(crate) struct K230KpuDriver;

/// A K230 KPU instance built from a devicetree node.
pub struct K230KpuDt {
    kpu: Arc<K230Kpu>,
}

impl K230KpuDt {
    /// Returns the probed KPU device.
    #[must_use]
    pub fn device(&self) -> &Arc<K230Kpu> {
        &self.kpu
    }
}

impl DtDriver for K230KpuDriver {
    fn binding(&self) -> &'static DtBinding {
        &KPU_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (l2_idx, cfg_idx) =
            if ctx.tree.property(ctx.node, "reg-names").is_ok() {
                let names = ctx.tree.get_strs(ctx.node, "reg-names").map_err(
                    |err| DtError::InvalidProperty {
                        node: path.clone(),
                        prop: String::from("reg-names"),
                        reason: err.to_string(),
                    },
                )?;
                (
                    find_reg_index(&path, &names, "l2-cache")?,
                    find_reg_index(&path, &names, "cfg")?,
                )
            } else {
                (0, 1)
            };

        let (l2_base, l2_size) = ctx.mmio_min(l2_idx, 1)?;
        let (cfg_base, cfg_size) =
            ctx.mmio_min(cfg_idx, K230_KPU_CFG_MMIO_SIZE)?;

        let kpu = K230Kpu::new_named(&name);
        kpu.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let l2_region = MemoryRegion::io(
            &format!("{name}.l2-cache"),
            l2_size,
            Arc::new(K230KpuL2Mmio(Arc::clone(&kpu))),
        );
        kpu.register_mmio(l2_region, GPA::new(l2_base))
            .map_err(|e| bus_error(path.clone(), e))?;
        let cfg_region = MemoryRegion::io(
            &format!("{name}.cfg"),
            cfg_size,
            Arc::new(K230KpuCfgMmio(Arc::clone(&kpu))),
        );
        kpu.register_mmio(cfg_region, GPA::new(cfg_base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(K230KpuDt { kpu }),
        })
    }
}

impl DtDevice for K230KpuDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.kpu
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.kpu.reset_runtime();
    }
}

pub(crate) struct K230GzipDmaDriver;

/// A K230 GSDMA / gzip instance built from a devicetree node.
pub struct K230GzipDmaDt {
    dma: Arc<K230GzipDma>,
}

impl K230GzipDmaDt {
    /// Returns the probed GSDMA / gzip device.
    #[must_use]
    pub fn device(&self) -> &Arc<K230GzipDma> {
        &self.dma
    }
}

impl DtDriver for K230GzipDmaDriver {
    fn binding(&self) -> &'static DtBinding {
        &GZIP_DMA_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, K230_GZIP_DMA_MMIO_SIZE)?;

        let dma = K230GzipDma::new_named(&name);
        dma.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(K230GzipDmaMmio(Arc::clone(&dma))),
        );
        dma.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(K230GzipDmaDt { dma }),
        })
    }
}

impl DtDevice for K230GzipDmaDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        self.dma.set_dma_address_space(ctx.dma_address_space());
        let (sysbus, space) = ctx.bus_and_space();
        self.dma
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.dma.reset_runtime();
    }
}

pub(crate) struct K230PufsDriver;

/// A K230 PUFS security engine instance built from a devicetree node.
pub struct K230PufsDt {
    pufs: Arc<K230Pufs>,
}

impl K230PufsDt {
    /// Returns the probed PUFS device.
    #[must_use]
    pub fn device(&self) -> &Arc<K230Pufs> {
        &self.pufs
    }
}

impl DtDriver for K230PufsDriver {
    fn binding(&self) -> &'static DtBinding {
        &PUFS_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, K230_PUFS_MMIO_SIZE)?;

        let pufs = K230Pufs::new_named(&name);
        pufs.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(K230PufsMmio(Arc::clone(&pufs))),
        );
        pufs.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(K230PufsDt { pufs }),
        })
    }
}

impl DtDevice for K230PufsDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        self.pufs.set_dma_address_space(ctx.dma_address_space());
        let (sysbus, space) = ctx.bus_and_space();
        self.pufs
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.pufs.reset_runtime();
    }
}

pub(crate) static KPU_DRIVER: K230KpuDriver = K230KpuDriver;
pub(crate) static GZIP_DMA_DRIVER: K230GzipDmaDriver = K230GzipDmaDriver;
pub(crate) static PUFS_DRIVER: K230PufsDriver = K230PufsDriver;
