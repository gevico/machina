//! Devicetree drivers for I2C temperature sensors.

use std::sync::Arc;

use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_hw_core::irq::{InterruptSource, IrqLine, IrqSink};
use machina_hw_i2c::{I2cBus, I2cSlave};

use crate::{Tmp105, Tmp421};

/// Maximum valid 7-bit I2C slave address.
const MAX_I2C_ADDR: u32 = 0x7f;

const I2C_REG_SPEC: DtPropSpec = DtPropSpec {
    name: "reg",
    kind: DtPropKind::U32,
    required: true,
    description: "7-bit I2C slave address on the parent bus",
};

static TMP105_BINDING: DtBinding = DtBinding {
    compatible: &["ti,tmp105"],
    description: "Texas Instruments TMP105 I2C temperature sensor",
    properties: &[
        I2C_REG_SPEC,
        DtPropSpec {
            name: "interrupts",
            kind: DtPropKind::U32List,
            required: false,
            description: "Optional alert interrupt specifier",
        },
    ],
    phandle_deps: &[],
    on_bus: Some("i2c"),
    provides_bus: None,
    device_type: None,
};

static TMP421_BINDING: DtBinding = DtBinding {
    compatible: &["ti,tmp421", "ti,tmp422", "ti,tmp423"],
    description: "Texas Instruments TMP421/422/423 I2C temperature sensor",
    properties: &[I2C_REG_SPEC],
    phandle_deps: &[],
    on_bus: Some("i2c"),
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

fn parse_i2c_addr(ctx: &DtProbeCtx<'_>) -> Result<u8, DtError> {
    let addr = ctx.u32("reg")?;
    if addr > MAX_I2C_ADDR {
        return Err(DtError::InvalidProperty {
            node: ctx.path(),
            prop: String::from("reg"),
            reason: format!(
                "I2C address {addr:#x} exceeds 7-bit range 0x00..=0x7f"
            ),
        });
    }
    Ok(addr as u8)
}

struct Tmp105Driver;

/// A TI TMP105 temperature sensor instantiated from a devicetree node.
pub struct Tmp105Dt {
    sensor: Arc<Tmp105>,
}

impl Tmp105Dt {
    /// Returns the probed TMP105 sensor device.
    #[must_use]
    pub fn device(&self) -> &Arc<Tmp105> {
        &self.sensor
    }
}

impl DtDriver for Tmp105Driver {
    fn binding(&self) -> &'static DtBinding {
        &TMP105_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let address = parse_i2c_addr(ctx)?;
        let bus = ctx.parent_bus::<I2cBus>()?;

        let sensor = Tmp105::new_named(&name, address);
        bus.attach(Arc::clone(&sensor) as Arc<dyn I2cSlave>)
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(Tmp105Dt { sensor }),
        })
    }
}

impl DtDevice for Tmp105Dt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        if ctx.irq_count()? == 0 {
            return Ok(());
        }
        let line = ctx.irq(0)?;
        let irq = line.irq_num();
        self.sensor
            .connect_alert(InterruptSource::new(Arc::new(LineSink(line)), irq));
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        self.sensor.realize().map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.sensor.reset_runtime();
    }
}

struct Tmp421Driver;

/// A TI TMP421/422/423 temperature sensor instantiated from a devicetree node.
pub struct Tmp421Dt {
    sensor: Arc<Tmp421>,
}

impl Tmp421Dt {
    /// Returns the probed TMP421 family sensor device.
    #[must_use]
    pub fn device(&self) -> &Arc<Tmp421> {
        &self.sensor
    }
}

impl DtDriver for Tmp421Driver {
    fn binding(&self) -> &'static DtBinding {
        &TMP421_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let address = parse_i2c_addr(ctx)?;
        let bus = ctx.parent_bus::<I2cBus>()?;

        let sensor = ctx
            .tree
            .compatible(ctx.node)
            .iter()
            .find_map(|compat| match compat.as_str() {
                "ti,tmp423" => Some(Tmp421::new_tmp423_named(&name, address)),
                "ti,tmp422" => Some(Tmp421::new_tmp422_named(&name, address)),
                "ti,tmp421" => Some(Tmp421::new_named(&name, address)),
                _ => None,
            })
            .unwrap_or_else(|| Tmp421::new_named(&name, address));

        bus.attach(Arc::clone(&sensor) as Arc<dyn I2cSlave>)
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(Tmp421Dt { sensor }),
        })
    }
}

impl DtDevice for Tmp421Dt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        self.sensor.realize().map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.sensor.reset_runtime();
    }
}

static TMP105_DRIVER: Tmp105Driver = Tmp105Driver;
static TMP421_DRIVER: Tmp421Driver = Tmp421Driver;
static DRIVERS: [&dyn DtDriver; 2] = [&TMP105_DRIVER, &TMP421_DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
