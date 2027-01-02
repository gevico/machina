//! Devicetree driver for fixed frequency clock sources (`fixed-clock`).

use std::sync::{Arc, Mutex};

use machina_core::mobject::MObjectInfo;
use machina_hw_core::clock::DeviceClock;
use machina_hw_core::dt::{
    DtBinding, DtDevice, DtDriver, DtError, DtInstance, DtProbeCtx, DtPropKind,
    DtPropSpec,
};

static FIXED_CLOCK_BINDING: DtBinding = DtBinding {
    compatible: &["fixed-clock"],
    description: "Fixed frequency devicetree clock source",
    properties: &[
        DtPropSpec {
            name: "clock-frequency",
            kind: DtPropKind::U32,
            required: true,
            description: "Fixed output clock frequency in Hz",
        },
        DtPropSpec {
            name: "#clock-cells",
            kind: DtPropKind::U32,
            required: false,
            description: "Number of clock specifier cells (0 for fixed clock)",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

/// Driver binding `fixed-clock` devicetree nodes into [`ClockRegistry`].
///
/// [`ClockRegistry`]: machina_hw_core::clock::ClockRegistry
pub struct FixedClockDriver;

/// Static driver instance registered by [`crate::dt::dt_drivers`].
pub static FIXED_CLOCK_DRIVER: FixedClockDriver = FixedClockDriver;

/// Fixed frequency clock instance built from a `fixed-clock` devicetree node.
pub struct FixedClockDt {
    name: String,
    clock: Arc<Mutex<DeviceClock>>,
}

impl FixedClockDt {
    /// Returns the registered name of this clock.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the underlying [`DeviceClock`].
    #[must_use]
    pub fn clock(&self) -> &Arc<Mutex<DeviceClock>> {
        &self.clock
    }
}

impl DtDriver for FixedClockDriver {
    fn binding(&self) -> &'static DtBinding {
        &FIXED_CLOCK_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let node_name = ctx.tree.name(ctx.node)?;
        let name = ctx
            .str("clock-output-names")
            .unwrap_or(node_name)
            .to_string();
        let freq_hz = u64::from(ctx.u32("clock-frequency")?);
        let _clock_cells = ctx.u32_or("#clock-cells", 0)?;
        let phandle = ctx
            .u32("phandle")
            .or_else(|_| ctx.u32("linux,phandle"))
            .ok();

        let clock = Arc::new(Mutex::new(DeviceClock::new(freq_hz)));
        ctx.clocks()
            .register(phandle, name.clone(), Arc::clone(&clock));

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(FixedClockDt { name, clock }),
        })
    }
}

impl DtDevice for FixedClockDt {
    fn object_info(&self) -> Option<MObjectInfo> {
        Some(MObjectInfo {
            local_id: self.name.clone(),
            object_path: None,
            parent_path: None,
            child_paths: Vec::new(),
        })
    }
}
