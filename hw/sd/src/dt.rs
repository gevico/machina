//! Devicetree drivers for SD/MMC host controllers and SPI SD slots.

use std::sync::Arc;

use machina_core::address::GPA;
use machina_hw_core::block::BlockBackend;
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_hw_core::irq::{InterruptSource, IrqLine, IrqSink};
use machina_hw_ssi::{SpiBus, SpiSlave};
use machina_hw_storage::BlockMedia;
use machina_memory::region::MemoryRegion;

use crate::card::{SdCardConfig, SdMemoryCard};
use crate::pl181::{Pl181, Pl181Mmio};
use crate::sdhci::{Sdhci, SdhciMmio};
use crate::ssi_sd::SsiSd;
use crate::{SdBus, SdBusHost, SdCard};

/// Standard SDHCI registers plus Synopsys vendor registers end at 0x1000.
const SDHCI_REG_BLOCK_LEN: u64 = 0x1000;

/// PL181 registers end with the FIFO register at 0x80 (4 bytes).
const PL181_REG_BLOCK_LEN: u64 = 0x84;

/// PL181 exposes two interrupt output lines (IRQ0 and IRQ1).
const PL181_MAX_IRQS: usize = 2;

/// SD memory card sector size in bytes.
const SECTOR_SIZE: u32 = 512;

const MMIO_REG_SPEC: DtPropSpec = DtPropSpec {
    name: "reg",
    kind: DtPropKind::U32List,
    required: true,
    description: "MMIO window of the controller register block",
};

const IRQ_SPEC: DtPropSpec = DtPropSpec {
    name: "interrupts",
    kind: DtPropKind::U32List,
    required: false,
    description: "Interrupt specifier(s) of the controller",
};

const DRIVE_SPEC: DtPropSpec = DtPropSpec {
    name: "machina,drive",
    kind: DtPropKind::U32,
    required: false,
    description: "Index of the backing drive for an inserted SD card",
};

static SDHCI_BINDING: DtBinding = DtBinding {
    compatible: &["snps,dwcmshc-sdhci"],
    description: "Synopsys DWC MSHC SDHCI controller",
    properties: &[MMIO_REG_SPEC, IRQ_SPEC, DRIVE_SPEC],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static PL181_BINDING: DtBinding = DtBinding {
    compatible: &["arm,pl181"],
    description: "ARM PrimeCell PL181 Multimedia Card Interface",
    properties: &[MMIO_REG_SPEC, IRQ_SPEC, DRIVE_SPEC],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static SSI_SD_BINDING: DtBinding = DtBinding {
    compatible: &["mmc-spi-slot"],
    description: "SPI-attached SD/MMC card slot",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32,
            required: true,
            description: "Chip-select index on the parent SPI bus",
        },
        DRIVE_SPEC,
    ],
    phandle_deps: &[],
    on_bus: Some("spi"),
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

fn device_error(path: String, err: impl std::fmt::Display) -> DtError {
    DtError::Device {
        node: path,
        reason: err.to_string(),
    }
}

/// An SD memory card backed by a dynamically dispatched block device.
type AttachedCard = Arc<SdMemoryCard<Arc<dyn BlockBackend>>>;

fn attach_optional_card(
    ctx: &DtProbeCtx<'_>,
    path: &str,
    name: &str,
    bus: &SdBus,
) -> Result<Option<AttachedCard>, DtError> {
    let drive = match ctx.drive() {
        Ok(Some(drive)) => drive,
        Ok(None) | Err(DtError::MissingBackend { .. }) => return Ok(None),
        Err(err) => return Err(err),
    };
    let media = BlockMedia::new(drive, SECTOR_SIZE)
        .map_err(|e| device_error(path.to_string(), e))?;
    let card_name = format!("{name}-card");
    let sd_card = Arc::new(
        SdMemoryCard::new_named(&card_name, media, SdCardConfig::default())
            .map_err(|e| device_error(path.to_string(), e))?,
    );
    bus.insert_card(Arc::clone(&sd_card) as Arc<dyn SdCard>);
    Ok(Some(sd_card))
}

struct SdhciDriver;

/// An SDHCI controller and its SD bus instantiated from a devicetree node.
pub struct SdhciDt {
    sdhci: Arc<Sdhci>,
    bus: Arc<SdBus>,
    card: Option<AttachedCard>,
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

impl DtDriver for SdhciDriver {
    fn binding(&self) -> &'static DtBinding {
        &SDHCI_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, SDHCI_REG_BLOCK_LEN)?;

        let sdhci = Arc::new(Sdhci::new_named(&name));
        let bus = Arc::new(SdBus::new());
        sdhci.connect_bus(Arc::clone(&bus));
        bus.set_host(Arc::clone(&sdhci) as Arc<dyn SdBusHost>);

        let card = attach_optional_card(ctx, &path, &name, &bus)?;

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
        self.sdhci.set_dma_address_space(ctx.dma_address_space());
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

struct Pl181Driver;

/// An ARM PL181 SD host controller instantiated from a devicetree node.
pub struct Pl181Dt {
    pl181: Arc<Pl181>,
    bus: Arc<SdBus>,
    card: Option<AttachedCard>,
}

impl Pl181Dt {
    /// Returns the probed PL181 controller.
    #[must_use]
    pub fn device(&self) -> &Arc<Pl181> {
        &self.pl181
    }

    /// Returns the SD bus attached to the controller.
    #[must_use]
    pub fn bus(&self) -> &Arc<SdBus> {
        &self.bus
    }
}

impl DtDriver for Pl181Driver {
    fn binding(&self) -> &'static DtBinding {
        &PL181_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let irq_count = ctx.irq_count()?;
        if irq_count > PL181_MAX_IRQS {
            return Err(DtError::InvalidProperty {
                node: path,
                prop: String::from("interrupts"),
                reason: format!(
                    "{irq_count} interrupts exceed the maximum \
                     {PL181_MAX_IRQS}"
                ),
            });
        }
        let (base, size) = ctx.mmio_min(0, PL181_REG_BLOCK_LEN)?;

        let pl181 = Arc::new(Pl181::new_named(&name));
        let bus = Arc::new(SdBus::new());
        pl181.connect_bus(Arc::clone(&bus));
        let card = attach_optional_card(ctx, &path, &name, &bus)?;

        pl181
            .attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(Pl181Mmio(Arc::clone(&pl181))),
        );
        pl181
            .register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(Pl181Dt { pl181, bus, card }),
        })
    }
}

impl DtDevice for Pl181Dt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        let count = ctx.irq_count()?;
        for idx in 0..count {
            let line = ctx.irq(idx)?;
            let irq = line.irq_num();
            self.pl181.connect_output(
                idx as u32,
                InterruptSource::new(Arc::new(LineSink(line)), irq),
            );
        }
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.pl181
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.pl181.reset_runtime();
        if let Some(card) = &self.card {
            card.reset_runtime();
        }
    }
}

struct SsiSdDriver;

/// A SPI-attached SD card slot instantiated from a devicetree node.
pub struct SsiSdDt {
    ssi_sd: Arc<SsiSd>,
    bus: Arc<SdBus>,
    card: Option<AttachedCard>,
}

impl SsiSdDt {
    /// Returns the probed SPI-SD bridge device.
    #[must_use]
    pub fn device(&self) -> &Arc<SsiSd> {
        &self.ssi_sd
    }

    /// Returns the SD bus attached to the bridge.
    #[must_use]
    pub fn bus(&self) -> &Arc<SdBus> {
        &self.bus
    }
}

impl DtDriver for SsiSdDriver {
    fn binding(&self) -> &'static DtBinding {
        &SSI_SD_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let cs = ctx.u32("reg")?;
        let cs_index =
            u8::try_from(cs).map_err(|_| DtError::InvalidProperty {
                node: path.clone(),
                prop: String::from("reg"),
                reason: format!("chip-select {cs} exceeds u8::MAX"),
            })?;
        let spi_bus = ctx.parent_bus::<SpiBus>()?;

        let ssi_sd = Arc::new(SsiSd::new_named(&name, cs_index));
        let bus = Arc::new(SdBus::new());
        ssi_sd.connect_sd_bus(Arc::clone(&bus));
        let card = attach_optional_card(ctx, &path, &name, &bus)?;

        spi_bus
            .attach(Arc::clone(&ssi_sd) as Arc<dyn SpiSlave>)
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(SsiSdDt { ssi_sd, bus, card }),
        })
    }
}

impl DtDevice for SsiSdDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        self.ssi_sd.realize().map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.ssi_sd.reset_runtime();
        if let Some(card) = &self.card {
            card.reset_runtime();
        }
    }
}

static SDHCI_DRIVER: SdhciDriver = SdhciDriver;
static PL181_DRIVER: Pl181Driver = Pl181Driver;
static SSI_SD_DRIVER: SsiSdDriver = SsiSdDriver;
static DRIVERS: [&dyn DtDriver; 3] =
    [&SDHCI_DRIVER, &PL181_DRIVER, &SSI_SD_DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
