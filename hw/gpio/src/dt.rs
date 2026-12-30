//! Devicetree drivers for GPIO controllers.

use std::sync::Arc;

use machina_core::address::GPA;
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_hw_core::irq::{InterruptSource, IrqLine, IrqSink};
use machina_memory::region::MemoryRegion;

use crate::pl061::{Pl061, Pl061Mmio};
use crate::sifive_gpio::{SiFiveGpio, SiFiveGpioMmio};

/// PL061 PrimeCell ID registers occupy 0xfd0..0x1000.
const PL061_REG_BLOCK_LEN: u64 = 0x1000;
/// SiFive GPIO registers end with OUT_XOR at 0x40 (4 bytes).
const SIFIVE_GPIO_REG_BLOCK_LEN: u64 = 0x44;
/// SiFive GPIO has 32 pins with one IRQ line per pin.
const SIFIVE_GPIO_MAX_IRQS: usize = 32;

const REG_SPEC: DtPropSpec = DtPropSpec {
    name: "reg",
    kind: DtPropKind::U32List,
    required: true,
    description: "MMIO window of the GPIO register block",
};

const IRQ_SPEC: DtPropSpec = DtPropSpec {
    name: "interrupts",
    kind: DtPropKind::U32List,
    required: false,
    description: "Interrupt specifier(s) of the GPIO controller",
};

const GPIO_CONTROLLER_SPEC: DtPropSpec = DtPropSpec {
    name: "gpio-controller",
    kind: DtPropKind::Bool,
    required: false,
    description: "Marks the node as a GPIO controller",
};

const GPIO_CELLS_SPEC: DtPropSpec = DtPropSpec {
    name: "#gpio-cells",
    kind: DtPropKind::U32,
    required: false,
    description: "Cells of a GPIO specifier",
};

static PL061_BINDING: DtBinding = DtBinding {
    compatible: &["arm,pl061"],
    description: "ARM PrimeCell PL061 GPIO controller",
    properties: &[REG_SPEC, IRQ_SPEC, GPIO_CONTROLLER_SPEC, GPIO_CELLS_SPEC],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static SIFIVE_GPIO_BINDING: DtBinding = DtBinding {
    compatible: &["sifive,gpio0"],
    description: "SiFive 32-pin GPIO controller",
    properties: &[REG_SPEC, IRQ_SPEC, GPIO_CONTROLLER_SPEC, GPIO_CELLS_SPEC],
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

struct Pl061Driver;

/// An ARM PL061 GPIO instance built from a devicetree node.
pub struct Pl061Dt {
    gpio: Arc<Pl061>,
}

impl Pl061Dt {
    /// Returns the probed PL061 GPIO device.
    #[must_use]
    pub fn device(&self) -> &Arc<Pl061> {
        &self.gpio
    }
}

impl DtDriver for Pl061Driver {
    fn binding(&self) -> &'static DtBinding {
        &PL061_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, PL061_REG_BLOCK_LEN)?;

        let gpio = Arc::new(Pl061::new_named(&name));
        gpio.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(Pl061Mmio(Arc::clone(&gpio))),
        );
        gpio.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(Pl061Dt { gpio }),
        })
    }
}

impl DtDevice for Pl061Dt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        if ctx.irq_count()? == 0 {
            return Ok(());
        }
        let line = ctx.irq(0)?;
        let irq = line.irq_num();
        self.gpio.connect_output(InterruptSource::new(
            Arc::new(LineSink(line)),
            irq,
        ));
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.gpio
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.gpio.reset_runtime();
    }
}

struct SifiveGpioDriver;

/// A SiFive GPIO instance built from a devicetree node.
pub struct SifiveGpioDt {
    gpio: Arc<SiFiveGpio>,
}

impl SifiveGpioDt {
    /// Returns the probed SiFive GPIO device.
    #[must_use]
    pub fn device(&self) -> &Arc<SiFiveGpio> {
        &self.gpio
    }
}

impl DtDriver for SifiveGpioDriver {
    fn binding(&self) -> &'static DtBinding {
        &SIFIVE_GPIO_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let irq_count = ctx.irq_count()?;
        if irq_count > SIFIVE_GPIO_MAX_IRQS {
            return Err(DtError::InvalidProperty {
                node: path,
                prop: String::from("interrupts"),
                reason: format!(
                    "{irq_count} interrupts exceed the maximum \
                     {SIFIVE_GPIO_MAX_IRQS}"
                ),
            });
        }
        let (base, size) = ctx.mmio_min(0, SIFIVE_GPIO_REG_BLOCK_LEN)?;

        let gpio = Arc::new(SiFiveGpio::new_named(&name));
        gpio.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(SiFiveGpioMmio(Arc::clone(&gpio))),
        );
        gpio.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(SifiveGpioDt { gpio }),
        })
    }
}

impl DtDevice for SifiveGpioDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        let count = ctx.irq_count()?;
        for pin in 0..count {
            let line = ctx.irq(pin)?;
            let irq = line.irq_num();
            self.gpio.connect_output(
                pin,
                InterruptSource::new(Arc::new(LineSink(line)), irq),
            );
        }
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.gpio
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.gpio.reset_runtime();
    }
}

static PL061_DRIVER: Pl061Driver = Pl061Driver;
static SIFIVE_GPIO_DRIVER: SifiveGpioDriver = SifiveGpioDriver;
static DRIVERS: [&dyn DtDriver; 2] = [&PL061_DRIVER, &SIFIVE_GPIO_DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
