//! Devicetree drivers for I2C buses and I2C/SMBus EEPROM devices.

use std::sync::Arc;

use machina_hw_core::block::BlockBackend;
use machina_hw_core::dt::{
    DtBinding, DtDevice, DtDriver, DtError, DtInstance, DtPostBuildCtx,
    DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_hw_storage::MemBackend;

use crate::eeprom_at24c::{At24cEeprom, At24cEepromConfig};
use crate::smbus_eeprom::SmbusEeprom;
use crate::{I2cBus, I2cSlave};

/// Maximum valid 7-bit I2C slave address.
const MAX_I2C_ADDR: u32 = 0x7f;
/// Default in-memory backing size for an SMBus EEPROM.
const SMBUS_DEFAULT_SIZE: usize = 256;

const I2C_REG_SPEC: DtPropSpec = DtPropSpec {
    name: "reg",
    kind: DtPropKind::U32,
    required: true,
    description: "7-bit I2C slave address on the parent bus",
};

const READ_ONLY_SPEC: DtPropSpec = DtPropSpec {
    name: "read-only",
    kind: DtPropKind::Bool,
    required: false,
    description: "Marks the default in-memory EEPROM backing read-only",
};

const DRIVE_SPEC: DtPropSpec = DtPropSpec {
    name: "machina,drive",
    kind: DtPropKind::U32,
    required: false,
    description: "Index of the backing drive; erased memory if absent",
};

static I2C_BUS_BINDING: DtBinding = DtBinding {
    compatible: &["machina,i2c-bus"],
    description: "Machina generic I2C bus container",
    properties: &[
        DtPropSpec {
            name: "#address-cells",
            kind: DtPropKind::U32,
            required: false,
            description: "Address cells for I2C child nodes",
        },
        DtPropSpec {
            name: "#size-cells",
            kind: DtPropKind::U32,
            required: false,
            description: "Size cells for I2C child nodes",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: Some("i2c"),
    device_type: None,
};

static AT24C_BINDING: DtBinding = DtBinding {
    compatible: &[
        "atmel,24c02",
        "atmel,24c04",
        "atmel,24c08",
        "atmel,24c16",
        "atmel,24c32",
        "atmel,24c64",
        "atmel,24c128",
        "atmel,24c256",
        "atmel,24c512",
    ],
    description: "Atmel AT24C-compatible I2C EEPROM",
    properties: &[
        I2C_REG_SPEC,
        DtPropSpec {
            name: "pagesize",
            kind: DtPropKind::U32,
            required: false,
            description: "EEPROM page size in bytes",
        },
        READ_ONLY_SPEC,
        DRIVE_SPEC,
    ],
    phandle_deps: &[],
    on_bus: Some("i2c"),
    provides_bus: None,
    device_type: None,
};

static SMBUS_EEPROM_BINDING: DtBinding = DtBinding {
    compatible: &["smbus-eeprom"],
    description: "Byte-wide SMBus EEPROM",
    properties: &[I2C_REG_SPEC, READ_ONLY_SPEC, DRIVE_SPEC],
    phandle_deps: &[],
    on_bus: Some("i2c"),
    provides_bus: None,
    device_type: None,
};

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

fn parse_i2c_addr(ctx: &DtProbeCtx<'_>) -> Result<u8, DtError> {
    let addr = ctx.u32("reg")?;
    if addr > MAX_I2C_ADDR {
        return Err(invalid(
            ctx.path(),
            "reg",
            format!("I2C address {addr:#x} exceeds 7-bit range 0x00..=0x7f"),
        ));
    }
    Ok(addr as u8)
}

fn at24c_geometry(compatibles: &[String]) -> (u32, u8, u16) {
    for compat in compatibles {
        match compat.as_str() {
            "atmel,24c02" => return (256, 1, 8),
            "atmel,24c04" => return (512, 1, 16),
            "atmel,24c08" => return (1024, 1, 16),
            "atmel,24c16" => return (2048, 1, 16),
            "atmel,24c32" => return (4096, 2, 32),
            "atmel,24c64" => return (8192, 2, 32),
            "atmel,24c128" => return (16384, 2, 64),
            "atmel,24c256" => return (32768, 2, 64),
            "atmel,24c512" => return (65536, 2, 128),
            _ => {}
        }
    }
    (256, 1, 8)
}

struct I2cBusDriver;

/// A generic I2C bus instantiated from a devicetree node.
pub struct I2cBusDt {
    bus: Arc<I2cBus>,
}

impl I2cBusDt {
    /// Returns the I2C bus provided by this node.
    #[must_use]
    pub fn bus(&self) -> &Arc<I2cBus> {
        &self.bus
    }
}

impl DtDriver for I2cBusDriver {
    fn binding(&self) -> &'static DtBinding {
        &I2C_BUS_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let bus = Arc::new(I2cBus::new());
        ctx.provide_bus(Arc::clone(&bus))?;
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(I2cBusDt { bus }),
        })
    }
}

impl DtDevice for I2cBusDt {}

struct At24cDriver;

/// An AT24C I2C EEPROM instantiated from a devicetree node.
pub struct At24cEepromDt {
    eeprom: Arc<At24cEeprom<Arc<dyn BlockBackend>>>,
}

impl At24cEepromDt {
    /// Returns the probed AT24C EEPROM device.
    #[must_use]
    pub fn device(&self) -> &Arc<At24cEeprom<Arc<dyn BlockBackend>>> {
        &self.eeprom
    }
}

impl DtDriver for At24cDriver {
    fn binding(&self) -> &'static DtBinding {
        &AT24C_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let address = parse_i2c_addr(ctx)?;
        let bus = ctx.parent_bus::<I2cBus>()?;

        let (size, address_width, default_page) =
            at24c_geometry(&ctx.tree.compatible(ctx.node));
        let page_raw = ctx.u32_or("pagesize", u32::from(default_page))?;
        let page_size = u16::try_from(page_raw).map_err(|_| {
            invalid(
                path.clone(),
                "pagesize",
                format!("page size {page_raw} exceeds u16::MAX"),
            )
        })?;

        let config = At24cEepromConfig {
            address,
            size,
            address_width,
            page_size,
        };
        let backend: Arc<dyn BlockBackend> = match ctx.drive()? {
            Some(drive) => drive,
            None => Arc::new(MemBackend::new(
                vec![0xff; size as usize],
                ctx.bool("read-only"),
            )),
        };

        let eeprom = Arc::new(
            At24cEeprom::new_named(&name, backend, config)
                .map_err(|e| device_error(path.clone(), e))?,
        );
        bus.attach(Arc::clone(&eeprom) as Arc<dyn I2cSlave>)
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(At24cEepromDt { eeprom }),
        })
    }
}

impl DtDevice for At24cEepromDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        self.eeprom.realize().map_err(|e| bus_error(path, e))
    }
}

struct SmbusEepromDriver;

/// An SMBus EEPROM instantiated from a devicetree node.
pub struct SmbusEepromDt {
    eeprom: Arc<SmbusEeprom<Arc<dyn BlockBackend>>>,
}

impl SmbusEepromDt {
    /// Returns the probed SMBus EEPROM device.
    #[must_use]
    pub fn device(&self) -> &Arc<SmbusEeprom<Arc<dyn BlockBackend>>> {
        &self.eeprom
    }
}

impl DtDriver for SmbusEepromDriver {
    fn binding(&self) -> &'static DtBinding {
        &SMBUS_EEPROM_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let address = parse_i2c_addr(ctx)?;
        let bus = ctx.parent_bus::<I2cBus>()?;

        let backend: Arc<dyn BlockBackend> = match ctx.drive()? {
            Some(drive) => drive,
            None => Arc::new(MemBackend::new(
                vec![0xff; SMBUS_DEFAULT_SIZE],
                ctx.bool("read-only"),
            )),
        };

        let eeprom = Arc::new(
            SmbusEeprom::new_named(&name, address, backend)
                .map_err(|e| device_error(path.clone(), e))?,
        );
        bus.attach(Arc::clone(&eeprom) as Arc<dyn I2cSlave>)
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(SmbusEepromDt { eeprom }),
        })
    }
}

impl DtDevice for SmbusEepromDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        self.eeprom.realize().map_err(|e| bus_error(path, e))
    }
}

static I2C_BUS_DRIVER: I2cBusDriver = I2cBusDriver;
static AT24C_DRIVER: At24cDriver = At24cDriver;
static SMBUS_EEPROM_DRIVER: SmbusEepromDriver = SmbusEepromDriver;
static DRIVERS: [&dyn DtDriver; 3] =
    [&I2C_BUS_DRIVER, &AT24C_DRIVER, &SMBUS_EEPROM_DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
