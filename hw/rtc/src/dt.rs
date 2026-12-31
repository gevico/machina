//! Devicetree drivers for real-time clock devices.

use std::sync::Arc;

use machina_core::address::GPA;
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_hw_core::irq::{InterruptSource, IrqLine, IrqSink};
use machina_hw_i2c::{I2cBus, I2cSlave};
use machina_memory::region::MemoryRegion;

use crate::ds1338::Ds1338;
use crate::goldfish_rtc::{GoldfishRtc, GoldfishRtcMmio};
use crate::ls7a_rtc::{Ls7aRtc, Ls7aRtcMmio};
use crate::pl031::{Pl031, Pl031Mmio};

const REG_SPEC: DtPropSpec = DtPropSpec {
    name: "reg",
    kind: DtPropKind::U32List,
    required: true,
    description: "MMIO window of the register block",
};

const IRQ_SPEC: DtPropSpec = DtPropSpec {
    name: "interrupts",
    kind: DtPropKind::U32List,
    required: false,
    description: "Interrupt specifier of the alarm",
};

static GOLDFISH_BINDING: DtBinding = DtBinding {
    compatible: &["google,goldfish-rtc"],
    description: "Google Goldfish real-time clock",
    properties: &[REG_SPEC, IRQ_SPEC],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static LS7A_BINDING: DtBinding = DtBinding {
    compatible: &["loongson,ls7a-rtc"],
    description: "Loongson LS7A real-time clock",
    properties: &[REG_SPEC, IRQ_SPEC],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static PL031_BINDING: DtBinding = DtBinding {
    compatible: &["arm,pl031"],
    description: "ARM PrimeCell PL031 real-time clock",
    properties: &[REG_SPEC, IRQ_SPEC],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static DS1338_BINDING: DtBinding = DtBinding {
    compatible: &["dallas,ds1338"],
    description: "Dallas/Maxim DS1338 I2C real-time clock",
    properties: &[DtPropSpec {
        name: "reg",
        kind: DtPropKind::U32,
        required: true,
        description: "7-bit I2C slave address on the parent bus",
    }],
    phandle_deps: &[],
    on_bus: Some("i2c"),
    provides_bus: None,
    device_type: None,
};

/// Maximum valid 7-bit I2C slave address.
const MAX_I2C_ADDR: u32 = 0x7f;

/// Forwards a level to a resolved devicetree interrupt line.
///
/// The line already carries its downstream input number, so the number
/// passed by the caller is ignored.
struct LineSink(IrqLine);

impl IrqSink for LineSink {
    fn set_irq(&self, _irq: u32, level: bool) {
        self.0.set(level);
    }
}

/// Goldfish registers end with RTC_CLEAR_INTERRUPT at 0x1c (4 bytes).
const GOLDFISH_REG_BLOCK_LEN: u64 = 0x20;
/// LS7A registers end with SYS_RTCMATCH2 at 0x74 (4 bytes).
const LS7A_REG_BLOCK_LEN: u64 = 0x78;
/// PL031 PrimeCell IDs occupy 0xfe0..0x1000.
const PL031_REG_BLOCK_LEN: u64 = 0x1000;

struct GoldfishRtcDriver;

/// A Goldfish RTC instance built from a devicetree node.
pub struct GoldfishRtcDt {
    rtc: Arc<GoldfishRtc>,
}

impl GoldfishRtcDt {
    /// Returns the probed Goldfish RTC device.
    #[must_use]
    pub fn device(&self) -> &Arc<GoldfishRtc> {
        &self.rtc
    }
}

fn bus_error(path: String, err: impl std::fmt::Display) -> DtError {
    DtError::Bus {
        node: path,
        reason: err.to_string(),
    }
}

impl DtDriver for GoldfishRtcDriver {
    fn binding(&self) -> &'static DtBinding {
        &GOLDFISH_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, GOLDFISH_REG_BLOCK_LEN)?;

        let rtc = Arc::new(GoldfishRtc::new_named(&name));
        rtc.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(GoldfishRtcMmio(Arc::clone(&rtc))),
        );
        rtc.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(GoldfishRtcDt { rtc }),
        })
    }
}

impl DtDevice for GoldfishRtcDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        if ctx.irq_count()? == 0 {
            return Ok(());
        }
        let line = ctx.irq(0)?;
        let irq = line.irq_num();
        self.rtc.connect_output(InterruptSource::new(
            Arc::new(LineSink(line)),
            irq,
        ));
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.rtc
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.rtc.reset_runtime();
    }
}

struct Ls7aRtcDriver;

/// A Loongson LS7A RTC instance built from a devicetree node.
pub struct Ls7aRtcDt {
    rtc: Arc<Ls7aRtc>,
}

impl Ls7aRtcDt {
    /// Returns the probed LS7A RTC device.
    #[must_use]
    pub fn device(&self) -> &Arc<Ls7aRtc> {
        &self.rtc
    }
}

impl DtDriver for Ls7aRtcDriver {
    fn binding(&self) -> &'static DtBinding {
        &LS7A_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, LS7A_REG_BLOCK_LEN)?;

        let rtc = Arc::new(Ls7aRtc::new_named(&name));
        rtc.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(Ls7aRtcMmio(Arc::clone(&rtc))),
        );
        rtc.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(Ls7aRtcDt { rtc }),
        })
    }
}

impl DtDevice for Ls7aRtcDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        if ctx.irq_count()? == 0 {
            return Ok(());
        }
        let line = ctx.irq(0)?;
        let irq = line.irq_num();
        self.rtc.connect_output(InterruptSource::new(
            Arc::new(LineSink(line)),
            irq,
        ));
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.rtc
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.rtc.reset_runtime();
    }
}

struct Pl031Driver;

/// An ARM PL031 RTC instance built from a devicetree node.
pub struct Pl031Dt {
    rtc: Arc<Pl031>,
}

impl Pl031Dt {
    /// Returns the probed PL031 RTC device.
    #[must_use]
    pub fn device(&self) -> &Arc<Pl031> {
        &self.rtc
    }
}

impl DtDriver for Pl031Driver {
    fn binding(&self) -> &'static DtBinding {
        &PL031_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, PL031_REG_BLOCK_LEN)?;

        let rtc = Arc::new(Pl031::new_named(&name));
        rtc.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(Pl031Mmio(Arc::clone(&rtc))),
        );
        rtc.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(Pl031Dt { rtc }),
        })
    }
}

impl DtDevice for Pl031Dt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        if ctx.irq_count()? == 0 {
            return Ok(());
        }
        let line = ctx.irq(0)?;
        let irq = line.irq_num();
        self.rtc.connect_output(InterruptSource::new(
            Arc::new(LineSink(line)),
            irq,
        ));
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.rtc
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.rtc.reset_runtime();
    }
}

struct Ds1338Driver;

/// A Dallas DS1338 I2C RTC instance built from a devicetree node.
pub struct Ds1338Dt {
    rtc: Arc<Ds1338>,
}

impl Ds1338Dt {
    /// Returns the probed DS1338 RTC device.
    #[must_use]
    pub fn device(&self) -> &Arc<Ds1338> {
        &self.rtc
    }
}

impl DtDriver for Ds1338Driver {
    fn binding(&self) -> &'static DtBinding {
        &DS1338_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let addr = ctx.u32("reg")?;
        if addr > MAX_I2C_ADDR {
            return Err(DtError::InvalidProperty {
                node: path,
                prop: String::from("reg"),
                reason: format!(
                    "I2C address {addr:#x} exceeds 7-bit range 0x00..=0x7f"
                ),
            });
        }
        let bus = ctx.parent_bus::<I2cBus>()?;
        let rtc = Arc::new(Ds1338::new_named(&name, addr as u8));
        bus.attach(Arc::clone(&rtc) as Arc<dyn I2cSlave>)
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(Ds1338Dt { rtc }),
        })
    }
}

impl DtDevice for Ds1338Dt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        self.rtc.realize().map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.rtc.reset_runtime();
    }
}

static GOLDFISH_DRIVER: GoldfishRtcDriver = GoldfishRtcDriver;
static LS7A_DRIVER: Ls7aRtcDriver = Ls7aRtcDriver;
static PL031_DRIVER: Pl031Driver = Pl031Driver;
static DS1338_DRIVER: Ds1338Driver = Ds1338Driver;
static DRIVERS: [&dyn DtDriver; 4] = [
    &GOLDFISH_DRIVER,
    &LS7A_DRIVER,
    &PL031_DRIVER,
    &DS1338_DRIVER,
];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
