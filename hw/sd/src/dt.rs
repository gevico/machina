//! Devicetree driver for the Synopsys DWC MSHC SDHCI controller.

use std::sync::Arc;

use machina_core::address::GPA;
use machina_hw_core::block::BlockBackend;
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_hw_core::irq::{InterruptSource, IrqLine, IrqSink};
use machina_hw_storage::BlockMedia;
use machina_memory::region::MemoryRegion;

use crate::card::{SdCardConfig, SdMemoryCard};
use crate::sdhci::{Sdhci, SdhciMmio};
use crate::{SdBus, SdBusHost, SdCard};

/// Standard SDHCI registers plus Synopsys vendor registers end at 0x1000.
const REG_BLOCK_LEN: u64 = 0x1000;

/// SD memory card sector size in bytes.
const SECTOR_SIZE: u32 = 512;

static BINDING: DtBinding = DtBinding {
    compatible: &["snps,dwcmshc-sdhci"],
    description: "Synopsys DWC MSHC SDHCI controller",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window of the controller register block",
        },
        DtPropSpec {
            name: "interrupts",
            kind: DtPropKind::U32List,
            required: false,
            description: "Interrupt specifier of the controller",
        },
        DtPropSpec {
            name: "machina,drive",
            kind: DtPropKind::U32,
            required: false,
            description: "Index of the backing drive for an inserted SD card",
        },
    ],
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

struct SdhciDriver;

/// An SDHCI controller and its SD bus instantiated from a devicetree node.
pub struct SdhciDt {
    sdhci: Arc<Sdhci>,
    bus: Arc<SdBus>,
    card: Option<Arc<SdMemoryCard<Arc<dyn BlockBackend>>>>,
}

impl SdhciDt {
    /// Returns the probed SDHCI controller.
    #[must_use]
    pub fn device(&self) -> &Arc<Sdhci> {
        &self.sdhci
    }

    /// Returns the SD bus attached to the controller.
    #[must_use]
    pub fn bus(&self) -> &Arc<SdBus> {
        &self.bus
    }
}

fn bus_error(path: String, err: impl std::fmt::Display) -> DtError {
    DtError::Bus {
        node: path,
        reason: err.to_string(),
    }
}

fn device_error(path: String, err: impl std::fmt::Display) -> DtError {
    DtError::Device {
        node: path,
        reason: err.to_string(),
    }
}

impl DtDriver for SdhciDriver {
    fn binding(&self) -> &'static DtBinding {
        &BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, REG_BLOCK_LEN)?;

        let sdhci = Arc::new(Sdhci::new_named(&name));
        let bus = Arc::new(SdBus::new());
        sdhci.connect_bus(Arc::clone(&bus));
        bus.set_host(Arc::clone(&sdhci) as Arc<dyn SdBusHost>);

        let card = if let Some(drive) = ctx.drive()? {
            let media = BlockMedia::new(drive, SECTOR_SIZE)
                .map_err(|e| device_error(path.clone(), e))?;
            let card_name = format!("{name}-card");
            let sd_card = Arc::new(
                SdMemoryCard::new_named(
                    &card_name,
                    media,
                    SdCardConfig::default(),
                )
                .map_err(|e| device_error(path.clone(), e))?,
            );
            bus.insert_card(Arc::clone(&sd_card) as Arc<dyn SdCard>);
            Some(sd_card)
        } else {
            None
        };

        sdhci
            .attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(SdhciMmio(Arc::clone(&sdhci))),
        );
        sdhci
            .register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(SdhciDt { sdhci, bus, card }),
        })
    }
}

impl DtDevice for SdhciDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        if ctx.irq_count()? == 0 {
            return Ok(());
        }
        let line = ctx.irq(0)?;
        let irq = line.irq_num();
        self.sdhci
            .connect_irq(InterruptSource::new(Arc::new(LineSink(line)), irq));
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.sdhci
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.sdhci.reset_runtime();
        if let Some(card) = &self.card {
            card.reset_runtime();
        }
    }
}

static DRIVER: SdhciDriver = SdhciDriver;
static DRIVERS: [&dyn DtDriver; 1] = [&DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
