//! Devicetree driver for the 16550 UART.

use std::sync::{Arc, Mutex};

use machina_core::address::GPA;
use machina_hw_core::chardev::ByteCb;
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_memory::region::MemoryRegion;

use crate::uart::{Uart16550, Uart16550Mmio, Uart16550ShiftedMmio};

static BINDING: DtBinding = DtBinding {
    compatible: &["ns16550a", "ns16550", "snps,dw-apb-uart"],
    description: "NS16550A compatible UART",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window of the register block",
        },
        DtPropSpec {
            name: "interrupts",
            kind: DtPropKind::U32List,
            required: false,
            description: "Interrupt specifier of the UART",
        },
        DtPropSpec {
            name: "clock-frequency",
            kind: DtPropKind::U32,
            required: false,
            description: "Input clock frequency in Hz",
        },
        DtPropSpec {
            name: "current-speed",
            kind: DtPropKind::U32,
            required: false,
            description: "Initial baud rate",
        },
        DtPropSpec {
            name: "reg-shift",
            kind: DtPropKind::U32,
            required: false,
            description: "Register stride as a power of two",
        },
        DtPropSpec {
            name: "reg-io-width",
            kind: DtPropKind::U32,
            required: false,
            description: "Register access width in bytes",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

/// Number of registers of a 16550.
const REG_COUNT: u64 = 8;

struct Uart16550Driver;

struct Uart16550Dt {
    uart: Arc<Uart16550>,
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

impl DtDriver for Uart16550Driver {
    fn binding(&self) -> &'static DtBinding {
        &BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let shift = ctx.u32_or("reg-shift", 0)?;
        let shift =
            u8::try_from(shift).ok().filter(|s| *s < 8).ok_or_else(|| {
                DtError::InvalidProperty {
                    node: path.clone(),
                    prop: String::from("reg-shift"),
                    reason: format!(
                        "{shift} is not a supported register shift"
                    ),
                }
            })?;
        // The eight registers sit 1 << shift bytes apart.
        let (base, size) = ctx.mmio_min(0, REG_COUNT << shift)?;

        let uart = Arc::new(Uart16550::new_named(&name));
        // Not every serial port has a backend; it then stays unattached.
        match ctx.chardev() {
            Ok(frontend) => uart
                .attach_chardev(frontend)
                .map_err(|e| device_error(path.clone(), e))?,
            Err(DtError::MissingBackend { .. }) => {}
            Err(err) => return Err(err),
        }
        uart.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = if shift == 0 {
            MemoryRegion::io(
                &name,
                size,
                Arc::new(Uart16550Mmio(Arc::clone(&uart))),
            )
        } else {
            MemoryRegion::io(
                &name,
                size,
                Arc::new(Uart16550ShiftedMmio::new(Arc::clone(&uart), shift)),
            )
        };
        uart.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(Uart16550Dt { uart }),
        })
    }
}

impl DtDevice for Uart16550Dt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        if ctx.irq_count()? == 0 {
            return Ok(());
        }
        let line = ctx.irq(0)?;
        self.uart
            .attach_irq(line)
            .map_err(|e| bus_error(ctx.path(), e))
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let uart = Arc::clone(&self.uart);
        let rx_cb: ByteCb = Arc::new(Mutex::new(move |byte: u8| {
            uart.receive(byte);
        }));
        let (sysbus, space) = ctx.bus_and_space();
        self.uart
            .realize_onto(sysbus, space, rx_cb)
            .map_err(|e| device_error(path, e))
    }

    fn reset(&self) {
        self.uart.reset_runtime();
    }
}

static DRIVER: Uart16550Driver = Uart16550Driver;
static DRIVERS: [&dyn DtDriver; 1] = [&DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
