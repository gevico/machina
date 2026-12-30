//! Devicetree drivers for SPI controllers and SPI NOR flash devices.

use std::sync::Arc;

use machina_core::address::GPA;
use machina_hw_core::block::BlockBackend;
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_hw_core::irq::{InterruptSource, IrqLine, IrqSink};
use machina_hw_storage::{FlashMedia, MemBackend};
use machina_memory::region::MemoryRegion;

use crate::m25p80::M25p80;
use crate::pl022::{Pl022, Pl022Mmio};
use crate::sifive_spi::{SiFiveSpi, SiFiveSpiMmio};
use crate::{SpiBus, SpiSlave};

/// PL022 PrimeCell IDs occupy 0xfe0..0x1000.
const PL022_REG_BLOCK_LEN: u64 = 0x1000;
/// SiFive SPI registers end with IP at 0x74 (4 bytes).
const SIFIVE_SPI_REG_BLOCK_LEN: u64 = 0x78;
/// SiFive SPI CSDEF bitmask requires 1..=31 chip-select lines.
const SIFIVE_SPI_MAX_CS: u32 = 31;
/// Default in-memory flash size for `jedec,spi-nor` (64 KiB).
const DEFAULT_FLASH_SIZE: u32 = 64 * 1024;
/// Erase block size for `jedec,spi-nor` (4 KiB).
const FLASH_ERASE_BLOCK: u32 = 4096;
/// Default JEDEC ID (Micron N25Q128) when neither compatible nor
/// `jedec-id` overrides it.
const DEFAULT_JEDEC_ID: [u8; 3] = [0x20, 0xba, 0x18];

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
    description: "Interrupt specifier of the controller",
};

const ADDR_CELLS_SPEC: DtPropSpec = DtPropSpec {
    name: "#address-cells",
    kind: DtPropKind::U32,
    required: false,
    description: "Address cells for SPI child nodes",
};

const SIZE_CELLS_SPEC: DtPropSpec = DtPropSpec {
    name: "#size-cells",
    kind: DtPropKind::U32,
    required: false,
    description: "Size cells for SPI child nodes",
};

static PL022_BINDING: DtBinding = DtBinding {
    compatible: &["arm,pl022"],
    description: "ARM PrimeCell PL022 SPI controller",
    properties: &[MMIO_REG_SPEC, IRQ_SPEC, ADDR_CELLS_SPEC, SIZE_CELLS_SPEC],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: Some("spi"),
    device_type: None,
};

static SIFIVE_SPI_BINDING: DtBinding = DtBinding {
    compatible: &["sifive,spi0"],
    description: "SiFive QSPI/SPI controller",
    properties: &[
        MMIO_REG_SPEC,
        IRQ_SPEC,
        DtPropSpec {
            name: "num-cs",
            kind: DtPropKind::U32,
            required: false,
            description: "Number of chip-select lines (1..=31, default 1)",
        },
        ADDR_CELLS_SPEC,
        SIZE_CELLS_SPEC,
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: Some("spi"),
    device_type: None,
};

static M25P80_BINDING: DtBinding = DtBinding {
    compatible: &["jedec,spi-nor"],
    description: "JEDEC SPI NOR flash (M25P80)",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32,
            required: true,
            description: "Chip-select index on the parent SPI bus",
        },
        DtPropSpec {
            name: "jedec-id",
            kind: DtPropKind::Bytes,
            required: false,
            description: "3-byte JEDEC manufacturer/device identifier",
        },
        DtPropSpec {
            name: "machina,size",
            kind: DtPropKind::U32,
            required: false,
            description: "Flash size in bytes when no backing drive is set",
        },
        DtPropSpec {
            name: "machina,drive",
            kind: DtPropKind::U32,
            required: false,
            description: "Index of the backing drive; erased flash if absent",
        },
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

fn invalid(path: String, prop: &str, reason: impl Into<String>) -> DtError {
    DtError::InvalidProperty {
        node: path,
        prop: prop.to_string(),
        reason: reason.into(),
    }
}

struct Pl022Driver;

/// An ARM PL022 SPI controller instantiated from a devicetree node.
pub struct Pl022Dt {
    spi: Arc<Pl022>,
    bus: Arc<SpiBus>,
}

impl Pl022Dt {
    /// Returns the probed PL022 controller.
    #[must_use]
    pub fn device(&self) -> &Arc<Pl022> {
        &self.spi
    }

    /// Returns the SPI bus provided by this controller.
    #[must_use]
    pub fn bus(&self) -> &Arc<SpiBus> {
        &self.bus
    }
}

impl DtDriver for Pl022Driver {
    fn binding(&self) -> &'static DtBinding {
        &PL022_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, PL022_REG_BLOCK_LEN)?;

        let spi = Arc::new(Pl022::new_named(&name));
        let bus = Arc::new(SpiBus::new());
        spi.connect_ssi_bus(Arc::clone(&bus));
        ctx.provide_bus(Arc::clone(&bus))?;

        spi.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(Pl022Mmio(Arc::clone(&spi))),
        );
        spi.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(Pl022Dt { spi, bus }),
        })
    }
}

impl DtDevice for Pl022Dt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        if ctx.irq_count()? == 0 {
            return Ok(());
        }
        let line = ctx.irq(0)?;
        let irq = line.irq_num();
        self.spi
            .connect_irq(InterruptSource::new(Arc::new(LineSink(line)), irq));
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.spi
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.spi.reset_runtime();
    }
}

struct SifiveSpiDriver;

/// A SiFive SPI controller instantiated from a devicetree node.
pub struct SifiveSpiDt {
    spi: Arc<SiFiveSpi>,
    bus: Arc<SpiBus>,
}

impl SifiveSpiDt {
    /// Returns the probed SiFive SPI controller.
    #[must_use]
    pub fn device(&self) -> &Arc<SiFiveSpi> {
        &self.spi
    }

    /// Returns the SPI bus provided by this controller.
    #[must_use]
    pub fn bus(&self) -> &Arc<SpiBus> {
        &self.bus
    }
}

impl DtDriver for SifiveSpiDriver {
    fn binding(&self) -> &'static DtBinding {
        &SIFIVE_SPI_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, SIFIVE_SPI_REG_BLOCK_LEN)?;
        let num_cs = ctx.u32_or("num-cs", 1)?;
        if num_cs == 0 || num_cs > SIFIVE_SPI_MAX_CS {
            return Err(invalid(
                path,
                "num-cs",
                format!("must be in 1..={SIFIVE_SPI_MAX_CS}, got {num_cs}"),
            ));
        }

        let spi = Arc::new(SiFiveSpi::with_num_cs_named(&name, num_cs));
        let bus = Arc::new(SpiBus::new());
        spi.connect_ssi_bus(Arc::clone(&bus));
        ctx.provide_bus(Arc::clone(&bus))?;

        spi.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(SiFiveSpiMmio(Arc::clone(&spi))),
        );
        spi.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(SifiveSpiDt { spi, bus }),
        })
    }
}

impl DtDevice for SifiveSpiDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        if ctx.irq_count()? == 0 {
            return Ok(());
        }
        let line = ctx.irq(0)?;
        let irq = line.irq_num();
        self.spi
            .connect_irq(InterruptSource::new(Arc::new(LineSink(line)), irq));
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.spi
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.spi.reset_runtime();
    }
}

struct M25p80Driver;

/// An M25P80 SPI NOR flash instantiated from a devicetree node.
pub struct M25p80Dt {
    flash: Arc<M25p80<Arc<dyn BlockBackend>>>,
}

impl M25p80Dt {
    /// Returns the probed M25P80 flash device.
    #[must_use]
    pub fn device(&self) -> &Arc<M25p80<Arc<dyn BlockBackend>>> {
        &self.flash
    }
}

fn jedec_id_from_compatible(compatibles: &[String]) -> [u8; 3] {
    for compat in compatibles {
        match compat.as_str() {
            "st,m25p80" => return [0x20, 0x20, 0x14],
            "micron,n25q128" | "micron,n25q128a13" => {
                return [0x20, 0xba, 0x18]
            }
            "winbond,w25q128" => return [0xef, 0x40, 0x18],
            "macronix,mx25l12805d" => return [0xc2, 0x20, 0x18],
            "spansion,s25fl128s" => return [0x01, 0x20, 0x18],
            _ => {}
        }
    }
    DEFAULT_JEDEC_ID
}

impl DtDriver for M25p80Driver {
    fn binding(&self) -> &'static DtBinding {
        &M25P80_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let cs = ctx.u32("reg")?;
        let cs_index = u8::try_from(cs).map_err(|_| {
            invalid(
                path.clone(),
                "reg",
                format!("chip-select {cs} exceeds u8::MAX"),
            )
        })?;
        let bus = ctx.parent_bus::<SpiBus>()?;

        let jedec_id = match ctx.tree.property(ctx.node, "jedec-id") {
            Ok(bytes) => {
                let Ok(id) = <[u8; 3]>::try_from(bytes) else {
                    return Err(invalid(
                        path,
                        "jedec-id",
                        format!("expected 3 bytes, got {}", bytes.len()),
                    ));
                };
                id
            }
            Err(_) => jedec_id_from_compatible(&ctx.tree.compatible(ctx.node)),
        };

        let backend: Arc<dyn BlockBackend> = match ctx.drive()? {
            Some(drive) => drive,
            None => {
                let len = ctx.u32_or("machina,size", DEFAULT_FLASH_SIZE)?;
                let len = usize::try_from(len)
                    .ok()
                    .filter(|n| *n > 0 && *n <= MemBackend::MAX_SIZE)
                    .ok_or_else(|| {
                        invalid(
                            path.clone(),
                            "machina,size",
                            "size must be positive and within MemBackend limit",
                        )
                    })?;
                Arc::new(MemBackend::new(vec![0xff; len], false))
            }
        };

        let media = FlashMedia::new(backend, FLASH_ERASE_BLOCK)
            .map_err(|e| device_error(path.clone(), e))?;
        let flash =
            Arc::new(M25p80::new_named(&name, cs_index, media, jedec_id));
        bus.attach(Arc::clone(&flash) as Arc<dyn SpiSlave>)
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(M25p80Dt { flash }),
        })
    }
}

impl DtDevice for M25p80Dt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        self.flash.realize().map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.flash.reset_runtime();
    }
}

static PL022_DRIVER: Pl022Driver = Pl022Driver;
static SIFIVE_SPI_DRIVER: SifiveSpiDriver = SifiveSpiDriver;
static M25P80_DRIVER: M25p80Driver = M25p80Driver;
static DRIVERS: [&dyn DtDriver; 3] =
    [&PL022_DRIVER, &SIFIVE_SPI_DRIVER, &M25P80_DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
