//! Devicetree driver for the Canaan K230 watchdog timer.

use std::sync::Arc;

use machina_core::address::GPA;
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_hw_core::irq::{InterruptSource, IrqLine, IrqSink};
use machina_memory::region::MemoryRegion;

use crate::k230::{K230Wdt, K230WdtMmio, DEFAULT_FREQ, MMIO_SIZE};

static BINDING: DtBinding = DtBinding {
    compatible: &["machina,k230-wdt"],
    description: "Canaan K230 DesignWare APB watchdog timer",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window of the watchdog register block",
        },
        DtPropSpec {
            name: "interrupts",
            kind: DtPropKind::U32List,
            required: false,
            description: "Interrupt specifier of the watchdog timeout",
        },
        DtPropSpec {
            name: "clocks",
            kind: DtPropKind::U32List,
            required: false,
            description: "Clock phandle specifier driving the watchdog",
        },
        DtPropSpec {
            name: "clock-frequency",
            kind: DtPropKind::U32,
            required: false,
            description: "Fallback watchdog input clock frequency in Hz",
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

struct K230WdtDriver;

/// A K230 watchdog instance built from a devicetree node.
pub struct K230WdtDt {
    wdt: Arc<K230Wdt>,
}

impl K230WdtDt {
    /// Returns the probed watchdog device.
    #[must_use]
    pub fn device(&self) -> &Arc<K230Wdt> {
        &self.wdt
    }
}

fn bus_error(path: String, err: impl std::fmt::Display) -> DtError {
    DtError::Bus {
        node: path,
        reason: err.to_string(),
    }
}

impl DtDriver for K230WdtDriver {
    fn binding(&self) -> &'static DtBinding {
        &BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, MMIO_SIZE)?;

        let wdt = K230Wdt::new_named(&name);
        let clock = ctx.resolve_clock_or_default(u64::from(DEFAULT_FREQ));
        wdt.attach_device_clock(clock);
        wdt.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(K230WdtMmio(Arc::clone(&wdt))),
        );
        wdt.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(K230WdtDt { wdt }),
        })
    }
}

impl DtDevice for K230WdtDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        if ctx.irq_count()? == 0 {
            return Ok(());
        }
        let line = ctx.irq(0)?;
        let irq = line.irq_num();
        self.wdt
            .connect_irq(InterruptSource::new(Arc::new(LineSink(line)), irq));
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.wdt
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.wdt.reset_runtime();
    }
}

static DRIVER: K230WdtDriver = K230WdtDriver;
static DRIVERS: [&dyn DtDriver; 1] = [&DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
