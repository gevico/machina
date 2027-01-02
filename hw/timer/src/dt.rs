//! Devicetree drivers for timer and counter devices.

use std::sync::Arc;

use machina_core::address::GPA;
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_hw_core::irq::{InterruptSource, IrqLine, IrqSink};
use machina_memory::region::MemoryRegion;

use crate::arm_generic::{ArmGenericTimer, ARM_TIMER_DEFAULT_FREQ_HZ};
use crate::sifive_pwm::{SiFivePwm, SiFivePwmMmio};
use crate::sse_counter::{
    SseCounter, SseCounterControlMmio, SseCounterStatusMmio,
};
use crate::sse_timer::{SseTimer, SseTimerMmio};

/// SiFive PWM registers end with PWMCMP3 at 0x2c (4 bytes).
const SIFIVE_PWM_REG_BLOCK_LEN: u64 = 0x30;
/// SiFive PWM has 4 comparator channels.
const SIFIVE_PWM_MAX_IRQS: usize = 4;
/// Default SiFive PWM input clock frequency in Hz.
const SIFIVE_PWM_DEFAULT_FREQ: u32 = 500_000_000;
/// ARM SSE counter and timer PrimeCell ID registers occupy 0xfd0..0x1000.
const SSE_FRAME_LEN: u64 = 0x1000;
/// Default ARM SSE counter frequency in Hz.
const SSE_COUNTER_DEFAULT_FREQ: u32 = 1_000_000;

static SIFIVE_PWM_BINDING: DtBinding = DtBinding {
    compatible: &["sifive,pwm0"],
    description: "SiFive pulse-width modulation timer",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window of the PWM register block",
        },
        DtPropSpec {
            name: "interrupts",
            kind: DtPropKind::U32List,
            required: false,
            description:
                "Per-channel comparator interrupt specifiers (up to 4)",
        },
        DtPropSpec {
            name: "clock-frequency",
            kind: DtPropKind::U32,
            required: false,
            description: "Input clock frequency in Hz",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static SSE_COUNTER_BINDING: DtBinding = DtBinding {
    compatible: &["arm,sse-counter"],
    description: "ARM SSE-200 system counter",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window(s): control frame, optional status frame",
        },
        DtPropSpec {
            name: "reg-names",
            kind: DtPropKind::Strs,
            required: false,
            description: "Names of the MMIO frames (\"control\", \"status\")",
        },
        DtPropSpec {
            name: "clock-frequency",
            kind: DtPropKind::U32,
            required: false,
            description: "Counter frequency in Hz",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static SSE_TIMER_BINDING: DtBinding = DtBinding {
    compatible: &["arm,sse-timer"],
    description: "ARM SSE-200 system timer",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window of the timer frame",
        },
        DtPropSpec {
            name: "interrupts",
            kind: DtPropKind::U32List,
            required: false,
            description: "Interrupt specifier of the timer",
        },
        DtPropSpec {
            name: "arm,counter",
            kind: DtPropKind::Phandle,
            required: false,
            description: "Phandle of the backing arm,sse-counter node",
        },
    ],
    phandle_deps: &["arm,counter"],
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

fn invalid(path: &str, prop: &str, reason: impl Into<String>) -> DtError {
    DtError::InvalidProperty {
        node: path.to_string(),
        prop: prop.to_string(),
        reason: reason.into(),
    }
}

struct SifivePwmDriver;

/// A SiFive PWM instance built from a devicetree node.
pub struct SifivePwmDt {
    pwm: Arc<SiFivePwm>,
}

impl SifivePwmDt {
    /// Returns the probed SiFive PWM device.
    #[must_use]
    pub fn device(&self) -> &Arc<SiFivePwm> {
        &self.pwm
    }
}

impl DtDriver for SifivePwmDriver {
    fn binding(&self) -> &'static DtBinding {
        &SIFIVE_PWM_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let irq_count = ctx.irq_count()?;
        if irq_count > SIFIVE_PWM_MAX_IRQS {
            return Err(invalid(
                &path,
                "interrupts",
                format!(
                    "{irq_count} interrupts exceed the maximum \
                     {SIFIVE_PWM_MAX_IRQS}"
                ),
            ));
        }
        let freq = ctx.u32_or("clock-frequency", SIFIVE_PWM_DEFAULT_FREQ)?;
        if freq == 0 {
            return Err(invalid(
                &path,
                "clock-frequency",
                "clock-frequency must be non-zero",
            ));
        }
        let (base, size) = ctx.mmio_min(0, SIFIVE_PWM_REG_BLOCK_LEN)?;

        let pwm =
            Arc::new(SiFivePwm::new_named_with_freq(&name, u64::from(freq)));
        pwm.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(SiFivePwmMmio(Arc::clone(&pwm))),
        );
        pwm.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(SifivePwmDt { pwm }),
        })
    }
}

impl DtDevice for SifivePwmDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        let count = ctx.irq_count()?;
        for chan in 0..count {
            let line = ctx.irq(chan)?;
            let irq = line.irq_num();
            self.pwm.connect_output(
                chan,
                InterruptSource::new(Arc::new(LineSink(line)), irq),
            );
        }
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.pwm
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.pwm.reset_runtime();
    }
}

fn find_optional_reg(
    path: &str,
    names: &[String],
    target: &str,
) -> Result<Option<usize>, DtError> {
    let mut matches = names
        .iter()
        .enumerate()
        .filter_map(|(idx, name)| (name == target).then_some(idx));
    let first = matches.next();
    if matches.next().is_some() {
        return Err(invalid(
            path,
            "reg-names",
            format!("duplicate \"{target}\" entry"),
        ));
    }
    Ok(first)
}

struct SseCounterDriver;

/// An ARM SSE system counter instance built from a devicetree node.
pub struct SseCounterDt {
    counter: Arc<SseCounter>,
}

impl SseCounterDt {
    /// Returns the probed SSE counter device.
    #[must_use]
    pub fn device(&self) -> &Arc<SseCounter> {
        &self.counter
    }
}

impl DtDriver for SseCounterDriver {
    fn binding(&self) -> &'static DtBinding {
        &SSE_COUNTER_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let freq = ctx.u32_or("clock-frequency", SSE_COUNTER_DEFAULT_FREQ)?;
        if freq == 0 {
            return Err(invalid(
                &path,
                "clock-frequency",
                "clock-frequency must be non-zero",
            ));
        }

        let reg_count = ctx.mmio_count()?;
        if reg_count == 0 || reg_count > 2 {
            return Err(invalid(
                &path,
                "reg",
                format!("expected 1 or 2 MMIO frames, found {reg_count}"),
            ));
        }
        let (ctrl_idx, status_idx) =
            if ctx.tree.property(ctx.node, "reg-names").is_ok() {
                let names = ctx.tree.get_strs(ctx.node, "reg-names").map_err(
                    |err| invalid(&path, "reg-names", err.to_string()),
                )?;
                let ctrl = find_optional_reg(&path, &names, "control")?
                    .ok_or_else(|| {
                        invalid(&path, "reg-names", "missing \"control\" entry")
                    })?;
                let status = find_optional_reg(&path, &names, "status")?;
                (ctrl, status)
            } else {
                (0, (reg_count == 2).then_some(1))
            };

        let (ctrl_base, ctrl_size) = ctx.mmio_min(ctrl_idx, SSE_FRAME_LEN)?;
        let status_win = match status_idx {
            Some(idx) => Some(ctx.mmio_min(idx, SSE_FRAME_LEN)?),
            None => None,
        };

        let counter =
            Arc::new(SseCounter::new_named_with_freq(&name, u64::from(freq)));
        counter
            .attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let ctrl_name = if status_win.is_some() {
            format!("{name}.control")
        } else {
            name.clone()
        };
        let ctrl_region = MemoryRegion::io(
            &ctrl_name,
            ctrl_size,
            Arc::new(SseCounterControlMmio(Arc::clone(&counter))),
        );
        counter
            .register_mmio(ctrl_region, GPA::new(ctrl_base))
            .map_err(|e| bus_error(path.clone(), e))?;
        if let Some((status_base, status_size)) = status_win {
            let status_region = MemoryRegion::io(
                &format!("{name}.status"),
                status_size,
                Arc::new(SseCounterStatusMmio(Arc::clone(&counter))),
            );
            counter
                .register_mmio(status_region, GPA::new(status_base))
                .map_err(|e| bus_error(path, e))?;
        }

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(SseCounterDt { counter }),
        })
    }
}

impl DtDevice for SseCounterDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.counter
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.counter.reset_runtime();
    }
}

struct SseTimerDriver;

/// An ARM SSE system timer instance built from a devicetree node.
pub struct SseTimerDt {
    timer: Arc<SseTimer>,
}

impl SseTimerDt {
    /// Returns the probed SSE timer device.
    #[must_use]
    pub fn device(&self) -> &Arc<SseTimer> {
        &self.timer
    }
}

impl DtDriver for SseTimerDriver {
    fn binding(&self) -> &'static DtBinding {
        &SSE_TIMER_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, SSE_FRAME_LEN)?;

        let counter = if ctx.tree.property(ctx.node, "arm,counter").is_ok() {
            match ctx.phandle_nodes("arm,counter")?.as_slice() {
                [node] => {
                    Arc::clone(ctx.device_as::<SseCounterDt>(*node)?.device())
                }
                other => {
                    return Err(invalid(
                        &path,
                        "arm,counter",
                        format!("expected 1 phandle, found {}", other.len()),
                    ));
                }
            }
        } else {
            Arc::new(SseCounter::new())
        };

        let timer = Arc::new(SseTimer::new_named(&name, Arc::clone(&counter)));
        let weak_timer = Arc::downgrade(&timer);
        counter.register_callback(Box::new(move || {
            if let Some(timer) = weak_timer.upgrade() {
                timer.tick();
            }
        }));
        timer
            .attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(SseTimerMmio(Arc::clone(&timer))),
        );
        timer
            .register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(SseTimerDt { timer }),
        })
    }
}

impl DtDevice for SseTimerDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        if ctx.irq_count()? == 0 {
            return Ok(());
        }
        let line = ctx.irq(0)?;
        let irq = line.irq_num();
        self.timer.connect_output(InterruptSource::new(
            Arc::new(LineSink(line)),
            irq,
        ));
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.timer
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.timer.reset_runtime();
    }
}

static ARM_GENERIC_TIMER_BINDING: DtBinding = DtBinding {
    compatible: &["arm,armv8-timer", "arm,armv7-timer"],
    description: "ARM Architected Generic Timer",
    properties: &[
        DtPropSpec {
            name: "interrupts",
            kind: DtPropKind::U32List,
            required: false,
            description:
                "PPI specifiers (secure phys, non-secure phys, virt, hyp)",
        },
        DtPropSpec {
            name: "clock-frequency",
            kind: DtPropKind::U32,
            required: false,
            description: "Architectural counter frequency in Hz",
        },
        DtPropSpec {
            name: "always-on",
            kind: DtPropKind::Bool,
            required: false,
            description: "Timer remains active across low-power states",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct ArmGenericTimerDriver;

/// Devicetree-probed ARMv8 Architected Generic Timer.
pub struct ArmGenericTimerDt {
    timer: Arc<ArmGenericTimer>,
}

impl ArmGenericTimerDt {
    /// Returns the underlying [`ArmGenericTimer`] instance.
    #[must_use]
    pub fn device(&self) -> &Arc<ArmGenericTimer> {
        &self.timer
    }
}

impl DtDriver for ArmGenericTimerDriver {
    fn binding(&self) -> &'static DtBinding {
        &ARM_GENERIC_TIMER_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let freq_hz = ctx
            .tree
            .get_u32(ctx.node, "clock-frequency")
            .map(u64::from)
            .unwrap_or(ARM_TIMER_DEFAULT_FREQ_HZ);
        let timer = ArmGenericTimer::new(freq_hz, ctx.clock_source());
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(ArmGenericTimerDt { timer }),
        })
    }
}

impl DtDevice for ArmGenericTimerDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        let count = ctx.irq_count()?;
        // Standard DT order: 0 = secure phys, 1 = non-secure phys, 2 = virt.
        if count >= 2 {
            let line = ctx.irq(1)?;
            let irq = line.irq_num();
            self.timer.connect_phys_irq(InterruptSource::new(
                Arc::new(LineSink(line)),
                irq,
            ));
        }
        if count >= 3 {
            let line = ctx.irq(2)?;
            let irq = line.irq_num();
            self.timer.connect_virt_irq(InterruptSource::new(
                Arc::new(LineSink(line)),
                irq,
            ));
        }
        Ok(())
    }

    fn reset(&self) {
        self.timer.reset();
    }
}

static SIFIVE_PWM_DRIVER: SifivePwmDriver = SifivePwmDriver;
static SSE_COUNTER_DRIVER: SseCounterDriver = SseCounterDriver;
static SSE_TIMER_DRIVER: SseTimerDriver = SseTimerDriver;
static ARM_GENERIC_TIMER_DRIVER: ArmGenericTimerDriver = ArmGenericTimerDriver;
static DRIVERS: [&dyn DtDriver; 4] = [
    &SIFIVE_PWM_DRIVER,
    &SSE_COUNTER_DRIVER,
    &SSE_TIMER_DRIVER,
    &ARM_GENERIC_TIMER_DRIVER,
];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
