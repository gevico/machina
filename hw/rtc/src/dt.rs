//! Devicetree driver for the Goldfish RTC.

use std::sync::Arc;

use machina_core::address::GPA;
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_hw_core::irq::{InterruptSource, IrqLine, IrqSink};
use machina_memory::region::MemoryRegion;

use crate::goldfish_rtc::{GoldfishRtc, GoldfishRtcMmio};

static BINDING: DtBinding = DtBinding {
    compatible: &["google,goldfish-rtc"],
    description: "Google Goldfish real-time clock",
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
            description: "Interrupt specifier of the alarm",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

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

/// Registers end with RTC_CLEAR_INTERRUPT at 0x1c, a 32-bit register.
const REG_BLOCK_LEN: u64 = 0x20;

struct GoldfishRtcDriver;

struct GoldfishRtcDt {
    rtc: Arc<GoldfishRtc>,
}

fn bus_error(path: String, err: impl std::fmt::Display) -> DtError {
    DtError::Bus {
        node: path,
        reason: err.to_string(),
    }
}

impl DtDriver for GoldfishRtcDriver {
    fn binding(&self) -> &'static DtBinding {
        &BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, REG_BLOCK_LEN)?;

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

static DRIVER: GoldfishRtcDriver = GoldfishRtcDriver;
static DRIVERS: [&dyn DtDriver; 1] = [&DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
