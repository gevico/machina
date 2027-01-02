//! Devicetree drivers for character devices.

use std::sync::{Arc, Mutex};

use machina_core::address::GPA;
use machina_hw_core::chardev::ByteCb;
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec, PowerRequest,
};
use machina_hw_core::irq::{InterruptSource, IrqLine, IrqSink};
use machina_memory::region::MemoryRegion;

use crate::pl011::{Pl011, Pl011Mmio};
use crate::riscv_htif::{Htif, HtifMmio};
use crate::sifive_uart::{SiFiveUart, SiFiveUartMmio};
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

/// An NS16550A / DW-APB UART instance probed from a devicetree node.
pub struct Uart16550Dt {
    uart: Arc<Uart16550>,
}

impl Uart16550Dt {
    /// Returns the underlying UART device.
    #[must_use]
    pub fn device(&self) -> &Arc<Uart16550> {
        &self.uart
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
        let uart = Arc::downgrade(&self.uart);
        let rx_cb: ByteCb = Arc::new(Mutex::new(move |byte: u8| {
            if let Some(uart) = uart.upgrade() {
                uart.receive(byte);
            }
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

/// Forwards a level to a resolved devicetree interrupt line.
struct LineSink(IrqLine);

impl IrqSink for LineSink {
    fn set_irq(&self, _irq: u32, level: bool) {
        self.0.set(level);
    }
}

/// PL011 PrimeCell ID registers occupy 0xfe0..0x1000.
const PL011_REG_BLOCK_LEN: u64 = 0x1000;
/// PL011 provides combined + 5 individual IRQ lines.
const PL011_MAX_IRQS: usize = 6;
/// SiFive UART registers end with DIV at 0x18 (4 bytes).
const SIFIVE_UART_REG_BLOCK_LEN: u64 = 0x1c;
/// HTIF exposes 64-bit fromhost (0x00) and tohost (0x08).
const HTIF_REG_BLOCK_LEN: u64 = 0x10;

static PL011_BINDING: DtBinding = DtBinding {
    compatible: &["arm,pl011"],
    description: "ARM PrimeCell PL011 UART",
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
            description: "Interrupt specifier(s) of the UART",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct Pl011Driver;

/// An ARM PL011 UART instance built from a devicetree node.
pub struct Pl011Dt {
    uart: Arc<Pl011>,
}

impl Pl011Dt {
    /// Returns the probed PL011 device.
    #[must_use]
    pub fn device(&self) -> &Arc<Pl011> {
        &self.uart
    }
}

impl DtDriver for Pl011Driver {
    fn binding(&self) -> &'static DtBinding {
        &PL011_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let irq_count = ctx.irq_count()?;
        if irq_count > PL011_MAX_IRQS {
            return Err(DtError::InvalidProperty {
                node: path,
                prop: String::from("interrupts"),
                reason: format!(
                    "{irq_count} interrupts exceed the maximum \
                     {PL011_MAX_IRQS}"
                ),
            });
        }
        let (base, size) = ctx.mmio_min(0, PL011_REG_BLOCK_LEN)?;

        let uart = Arc::new(Pl011::new_named(&name));
        match ctx.chardev() {
            Ok(frontend) => uart
                .attach_chardev(frontend)
                .map_err(|e| device_error(path.clone(), e))?,
            Err(DtError::MissingBackend { .. }) => {}
            Err(err) => return Err(err),
        }
        uart.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(Pl011Mmio(Arc::clone(&uart))),
        );
        uart.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(Pl011Dt { uart }),
        })
    }
}

impl DtDevice for Pl011Dt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        let count = ctx.irq_count()?;
        for index in 0..count {
            let line = ctx.irq(index)?;
            let irq = line.irq_num();
            self.uart.connect_output(
                index as u32,
                InterruptSource::new(Arc::new(LineSink(line)), irq),
            );
        }
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.uart
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))?;
        let uart = Arc::downgrade(&self.uart);
        let rx_cb: ByteCb = Arc::new(Mutex::new(move |byte: u8| {
            if let Some(uart) = uart.upgrade() {
                uart.receive(byte);
            }
        }));
        self.uart.realize_with_chardev_rx(rx_cb);
        Ok(())
    }

    fn reset(&self) {
        self.uart.reset_runtime();
    }
}

static SIFIVE_UART_BINDING: DtBinding = DtBinding {
    compatible: &["sifive,uart0"],
    description: "SiFive UART",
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
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct SifiveUartDriver;

/// A SiFive UART instance built from a devicetree node.
pub struct SifiveUartDt {
    uart: Arc<SiFiveUart>,
}

impl SifiveUartDt {
    /// Returns the probed SiFive UART device.
    #[must_use]
    pub fn device(&self) -> &Arc<SiFiveUart> {
        &self.uart
    }
}

impl DtDriver for SifiveUartDriver {
    fn binding(&self) -> &'static DtBinding {
        &SIFIVE_UART_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, SIFIVE_UART_REG_BLOCK_LEN)?;

        let uart = Arc::new(SiFiveUart::new_named(&name));
        match ctx.chardev() {
            Ok(frontend) => uart
                .attach_chardev(frontend)
                .map_err(|e| device_error(path.clone(), e))?,
            Err(DtError::MissingBackend { .. }) => {}
            Err(err) => return Err(err),
        }
        uart.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(SiFiveUartMmio(Arc::clone(&uart))),
        );
        uart.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(SifiveUartDt { uart }),
        })
    }
}

impl DtDevice for SifiveUartDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        if ctx.irq_count()? == 0 {
            return Ok(());
        }
        let line = ctx.irq(0)?;
        let irq = line.irq_num();
        self.uart.connect_output(InterruptSource::new(
            Arc::new(LineSink(line)),
            irq,
        ));
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.uart
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))?;
        let uart = Arc::downgrade(&self.uart);
        let rx_cb: ByteCb = Arc::new(Mutex::new(move |byte: u8| {
            if let Some(uart) = uart.upgrade() {
                uart.receive(byte);
            }
        }));
        self.uart.start_chardev_input(rx_cb);
        Ok(())
    }

    fn reset(&self) {
        self.uart.reset_runtime();
    }
}

static HTIF_BINDING: DtBinding = DtBinding {
    compatible: &["ucb,htif0"],
    description: "RISC-V Host-Target Interface (HTIF)",
    properties: &[DtPropSpec {
        name: "reg",
        kind: DtPropKind::U32List,
        required: true,
        description: "MMIO window holding fromhost (0x0) and tohost (0x8)",
    }],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct HtifDriver;

/// A RISC-V HTIF instance built from a devicetree node.
pub struct HtifDt {
    htif: Arc<Htif>,
}

impl HtifDt {
    /// Returns the probed HTIF device.
    #[must_use]
    pub fn device(&self) -> &Arc<Htif> {
        &self.htif
    }
}

impl DtDriver for HtifDriver {
    fn binding(&self) -> &'static DtBinding {
        &HTIF_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, HTIF_REG_BLOCK_LEN)?;

        let htif = Arc::new(Htif::new_named(&name));
        match ctx.chardev() {
            Ok(frontend) => htif
                .attach_chardev(frontend)
                .map_err(|e| device_error(path.clone(), e))?,
            Err(DtError::MissingBackend { .. }) => {}
            Err(err) => return Err(err),
        }
        match ctx.power() {
            Ok(power) => htif.set_exit_callback(Box::new(move |code| {
                power(if code == 0 {
                    PowerRequest::Shutdown
                } else {
                    PowerRequest::Fail(code as u32)
                });
            })),
            Err(DtError::MissingBackend { .. }) => {}
            Err(err) => return Err(err),
        }
        htif.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(HtifMmio(Arc::clone(&htif))),
        );
        htif.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(HtifDt { htif }),
        })
    }
}

impl DtDevice for HtifDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.htif
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))?;
        let htif = Arc::downgrade(&self.htif);
        let rx_cb: ByteCb = Arc::new(Mutex::new(move |byte: u8| {
            if let Some(htif) = htif.upgrade() {
                htif.receive(byte);
            }
        }));
        self.htif.start_chardev_input(rx_cb);
        Ok(())
    }

    fn reset(&self) {
        self.htif.reset_runtime();
    }
}

static DRIVER: Uart16550Driver = Uart16550Driver;
static PL011_DRIVER: Pl011Driver = Pl011Driver;
static SIFIVE_UART_DRIVER: SifiveUartDriver = SifiveUartDriver;
static HTIF_DRIVER: HtifDriver = HtifDriver;
static DRIVERS: [&dyn DtDriver; 4] =
    [&DRIVER, &PL011_DRIVER, &SIFIVE_UART_DRIVER, &HTIF_DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
