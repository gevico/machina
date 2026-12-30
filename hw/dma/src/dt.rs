//! Devicetree drivers for DMA controllers.

use std::sync::Arc;

use machina_core::address::GPA;
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_hw_core::irq::{InterruptSource, IrqLine, IrqSink};
use machina_memory::region::MemoryRegion;

use crate::pl080::{Pl080, Pl080Mmio, PL080_MMIO_SIZE};
use crate::sifive_pdma::{SifivePdma, SifivePdmaMmio};

/// PL080 has 3 IRQ lines: combined, error, terminal count.
const PL080_MAX_IRQS: usize = 3;
/// SiFive PDMA has 4 channels at 0x1000 stride.
const SIFIVE_PDMA_MIN_SIZE: u64 = 0x4000;
/// SiFive PDMA has 2 IRQ lines per channel (done, error).
const SIFIVE_PDMA_MAX_IRQS: usize = 8;

const REG_SPEC: DtPropSpec = DtPropSpec {
    name: "reg",
    kind: DtPropKind::U32List,
    required: true,
    description: "MMIO window of the DMA register block",
};

const IRQ_SPEC: DtPropSpec = DtPropSpec {
    name: "interrupts",
    kind: DtPropKind::U32List,
    required: false,
    description: "Interrupt specifier(s) of the DMA controller",
};

static PL080_BINDING: DtBinding = DtBinding {
    compatible: &["arm,pl080"],
    description: "ARM PrimeCell PL080 DMA controller",
    properties: &[REG_SPEC, IRQ_SPEC],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static SIFIVE_PDMA_BINDING: DtBinding = DtBinding {
    compatible: &["sifive,pdma0"],
    description: "SiFive Platform DMA controller",
    properties: &[REG_SPEC, IRQ_SPEC],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

/// Forwards a level to a resolved devicetree interrupt line.
struct LineSink(IrqLine);

impl IrqSink for LineSink {
    fn set_irq(&self, _irq: u32, level: bool) {
        self.0.set(level);
    }
}

fn bus_error(path: String, err: impl std::fmt::Display) -> DtError {
    DtError::Bus {
        node: path,
        reason: err.to_string(),
    }
}

struct Pl080Driver;

/// An ARM PL080 DMA instance built from a devicetree node.
pub struct Pl080Dt {
    dma: Arc<Pl080>,
}

impl Pl080Dt {
    /// Returns the probed PL080 DMA device.
    #[must_use]
    pub fn device(&self) -> &Arc<Pl080> {
        &self.dma
    }
}

impl DtDriver for Pl080Driver {
    fn binding(&self) -> &'static DtBinding {
        &PL080_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let irq_count = ctx.irq_count()?;
        if irq_count > PL080_MAX_IRQS {
            return Err(DtError::InvalidProperty {
                node: path,
                prop: String::from("interrupts"),
                reason: format!(
                    "{irq_count} interrupts exceed the maximum \
                     {PL080_MAX_IRQS}"
                ),
            });
        }
        let (base, size) = ctx.mmio_min(0, PL080_MMIO_SIZE)?;

        let dma = Pl080::new_named(&name);
        dma.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(Pl080Mmio(Arc::clone(&dma))),
        );
        dma.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(Pl080Dt { dma }),
        })
    }
}

impl DtDevice for Pl080Dt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        let count = ctx.irq_count()?;
        for index in 0..count {
            let line = ctx.irq(index)?;
            let irq = line.irq_num();
            self.dma.connect_irq(
                index,
                InterruptSource::new(Arc::new(LineSink(line)), irq),
            );
        }
        Ok(())
    }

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

struct SifivePdmaDriver;

/// A SiFive PDMA instance built from a devicetree node.
pub struct SifivePdmaDt {
    dma: Arc<SifivePdma>,
}

impl SifivePdmaDt {
    /// Returns the probed SiFive PDMA device.
    #[must_use]
    pub fn device(&self) -> &Arc<SifivePdma> {
        &self.dma
    }
}

impl DtDriver for SifivePdmaDriver {
    fn binding(&self) -> &'static DtBinding {
        &SIFIVE_PDMA_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let irq_count = ctx.irq_count()?;
        if irq_count > SIFIVE_PDMA_MAX_IRQS {
            return Err(DtError::InvalidProperty {
                node: path,
                prop: String::from("interrupts"),
                reason: format!(
                    "{irq_count} interrupts exceed the maximum \
                     {SIFIVE_PDMA_MAX_IRQS}"
                ),
            });
        }
        let (base, size) = ctx.mmio_min(0, SIFIVE_PDMA_MIN_SIZE)?;

        let dma = SifivePdma::new_named(&name);
        dma.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(SifivePdmaMmio(Arc::clone(&dma))),
        );
        dma.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(SifivePdmaDt { dma }),
        })
    }
}

impl DtDevice for SifivePdmaDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        let count = ctx.irq_count()?;
        for index in 0..count {
            let line = ctx.irq(index)?;
            let irq = line.irq_num();
            self.dma.connect_irq(
                index,
                InterruptSource::new(Arc::new(LineSink(line)), irq),
            );
        }
        Ok(())
    }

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

static PL080_DRIVER: Pl080Driver = Pl080Driver;
static SIFIVE_PDMA_DRIVER: SifivePdmaDriver = SifivePdmaDriver;
static DRIVERS: [&dyn DtDriver; 2] = [&PL080_DRIVER, &SIFIVE_PDMA_DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
