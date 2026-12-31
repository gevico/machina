//! Devicetree drivers for LoongArch CPUs and their interrupt wiring.

use std::sync::{Arc, Mutex};

use machina_core::address::GPA;
use machina_guest_loongarch::loongarch::cpu::{
    LoongArchCpu, LoongArchCpuInterruptState,
};
use machina_hw_core::dt::{
    CpuResetSlot, DtBinding, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec, IrqDomain,
    PowerRequest,
};
use machina_hw_core::irq::{empty_sink, InterruptSource, IrqLine, IrqSink};
use machina_hw_intc::eiointc::Eiointc;
use machina_memory::region::MemoryRegion;

use crate::dt_intc;
pub use crate::dt_intc::{EiointcDt, LoongArchIpiDt, PchMsiDt, PchPicDt};
use crate::interrupt::{LoongArchCpuHwiSink, LoongArchInterruptCascade};
use crate::test_finisher::{LoongArchTestFinisher, LoongArchTestFinisherMmio};

static CPU_BINDING: DtBinding = DtBinding {
    compatible: &["loongarch,la464", "loongson,la464"],
    description: "LoongArch LA464 core",
    properties: &[
        DtPropSpec {
            name: "device_type",
            kind: DtPropKind::Str,
            required: true,
            description: "Must be \"cpu\"",
        },
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32,
            required: true,
            description: "Core id, as read back through the CPUID CSR",
        },
        DtPropSpec {
            name: "status",
            kind: DtPropKind::Str,
            required: false,
            description: "Operational status of the core",
        },
        DtPropSpec {
            name: "machina,start-powered-off",
            kind: DtPropKind::Bool,
            required: false,
            description: "Keep this core powered off until released",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct LoongArchCpuDriver;

/// A CPU instantiated from a devicetree `cpu` node.
pub struct LoongArchCpuDt {
    cpu_id: u32,
    cpu: Arc<Mutex<LoongArchCpu>>,
    interrupts: Arc<LoongArchCpuInterruptState>,
    reset_slot: Arc<CpuResetSlot>,
}

impl LoongArchCpuDt {
    /// Returns the core id read from the `reg` property.
    #[must_use]
    pub fn cpu_id(&self) -> u32 {
        self.cpu_id
    }

    /// Returns the CPU, shared with the interrupt wiring.
    #[must_use]
    pub fn cpu(&self) -> Arc<Mutex<LoongArchCpu>> {
        Arc::clone(&self.cpu)
    }

    /// Returns the async interrupt state shared with the live runtime CPU.
    #[must_use]
    pub fn interrupt_state(&self) -> &Arc<LoongArchCpuInterruptState> {
        &self.interrupts
    }

    /// Returns the cross-cluster CPU reset/power control slot for this core.
    #[must_use]
    pub fn reset_slot(&self) -> &Arc<CpuResetSlot> {
        &self.reset_slot
    }
}

impl DtDevice for LoongArchCpuDt {
    fn cpu_reset_slot(&self) -> Option<Arc<CpuResetSlot>> {
        Some(Arc::clone(&self.reset_slot))
    }
}

impl DtDriver for LoongArchCpuDriver {
    fn binding(&self) -> &'static DtBinding {
        &CPU_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let device_type = ctx.str("device_type")?;
        if device_type != "cpu" {
            return Err(DtError::InvalidProperty {
                node: ctx.path(),
                prop: String::from("device_type"),
                reason: format!("expected \"cpu\", found \"{device_type}\""),
            });
        }
        let cpu_id = ctx.u32("reg")?;

        let mut cpu = LoongArchCpu::new();
        cpu.set_cpuid(u64::from(cpu_id));
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(LoongArchCpuDt {
                cpu_id,
                cpu: Arc::new(Mutex::new(cpu)),
                interrupts: Arc::new(LoongArchCpuInterruptState::default()),
                reset_slot: Arc::new(CpuResetSlot::new()),
            }),
        })
    }
}

static CPUIC_BINDING: DtBinding = DtBinding {
    compatible: &["loongson,cpu-interrupt-controller"],
    description: "LoongArch CPU interrupt controller",
    properties: &[
        DtPropSpec {
            name: "cpus",
            kind: DtPropKind::U32List,
            required: true,
            description: "Phandles of the CPUs the controller serves",
        },
        DtPropSpec {
            name: "interrupt-controller",
            kind: DtPropKind::Bool,
            required: false,
            description: "Marks the node as an interrupt controller",
        },
        DtPropSpec {
            name: "#interrupt-cells",
            kind: DtPropKind::U32,
            required: false,
            description: "Cells of an interrupt specifier",
        },
    ],
    phandle_deps: &["cpus"],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

/// Hardware interrupt pins of a CPU, `HWI0` to `HWI7`.
const HWI_COUNT: u32 = 8;

/// Interrupt cell of `HWI0`. The cell is the interrupt number of the
/// CPU, as in the `ECFG` and `ESTAT` bit layout, where the two software
/// interrupts come first.
const HWI_FIRST_CELL: u32 = 2;

/// Interrupt endpoints of one enabled LoongArch CPU: both the probed CPU
/// (for unit inspection) and the async interrupt state (for runtime vCPUs).
pub(crate) struct CpuEndpoint {
    pub cpu: Arc<Mutex<LoongArchCpu>>,
    pub interrupts: Arc<LoongArchCpuInterruptState>,
}

/// Sink that delivers a hardware interrupt pin update to both the probed
/// CPU and the runtime async interrupt state.
struct DualHwiSink {
    cpu_sink: LoongArchCpuHwiSink,
    interrupts: Arc<LoongArchCpuInterruptState>,
}

impl IrqSink for DualHwiSink {
    fn set_irq(&self, irq: u32, level: bool) {
        self.cpu_sink.set_irq(irq, level);
        if let Ok(hwi) = u8::try_from(irq) {
            self.interrupts.set_hwi_interrupt_pending(hwi, level);
        }
    }
}

/// CPUs by core id.
pub(crate) type CpuList = Vec<(u32, CpuEndpoint)>;

struct LoongArchCpuIcDriver;

/// The CPU interrupt controller of a devicetree machine.
///
/// A real LoongArch device tree has one controller node for all cores,
/// because the target core of an external interrupt is chosen at run
/// time by the EIOINTC, not by the tree.
pub struct LoongArchCpuIcDt {
    /// Core slots by core id, in ascending order. A disabled core
    /// keeps its slot, so its outputs stay in place.
    slots: CpuSlots,
}

impl LoongArchCpuIcDt {
    /// Returns the core ids of the enabled CPUs the controller serves.
    #[must_use]
    pub fn cpu_ids(&self) -> Vec<u32> {
        self.slots
            .iter()
            .filter(|(_, cpu)| cpu.is_some())
            .map(|(id, _)| *id)
            .collect()
    }

    /// Returns the number of core slots, up to the last listed core
    /// whether it is enabled or not.
    #[must_use]
    pub fn core_count(&self) -> u32 {
        core_count(&self.slots)
    }

    /// Connects hardware interrupt pin `hwi` of every CPU to the
    /// outputs of the EIOINTC in `cascade`, which then picks the
    /// target core from its coremap.
    pub fn connect_cascade(
        &self,
        cascade: &LoongArchInterruptCascade,
        hwi: u8,
    ) {
        self.connect_eiointc(&cascade.eiointc(), hwi);
    }

    /// Connects hardware interrupt pin `hwi` of every CPU to the
    /// outputs of `eiointc`, which then picks the target core from
    /// its coremap. The output of a disabled core takes an empty sink.
    pub fn connect_eiointc(&self, eiointc: &Arc<Eiointc>, hwi: u8) {
        for (cpu_id, ep) in &self.slots {
            let sink = match ep {
                Some(ep) => Arc::new(DualHwiSink {
                    cpu_sink: LoongArchCpuHwiSink::new(Arc::clone(&ep.cpu)),
                    interrupts: Arc::clone(&ep.interrupts),
                }) as Arc<dyn IrqSink>,
                None => empty_sink(),
            };
            eiointc.connect_hwi_output(
                *cpu_id,
                hwi,
                InterruptSource::new(sink, u32::from(hwi)),
            );
        }
    }
}

impl DtDevice for LoongArchCpuIcDt {}

/// Core slots by core id; a disabled core has a slot without a CPU.
pub(crate) type CpuSlots = Vec<(u32, Option<CpuEndpoint>)>;

/// Returns the CPUs the phandle list `prop` of the probed node names,
/// by ascending core id.
///
/// `-smp` disables the CPUs it does not run. They have no device, so
/// their slot holds no CPU, but the core id still takes its position.
///
/// # Errors
///
/// Returns the error of the lookup of a CPU, and
/// [`DtError::InvalidProperty`] when the list names a core twice.
pub(crate) fn listed_cpus(
    ctx: &DtProbeCtx<'_>,
    prop: &'static str,
) -> Result<CpuSlots, DtError> {
    let mut slots = CpuSlots::new();
    for node in ctx.phandle_nodes(prop)? {
        let (id, ep) = if ctx.tree.is_enabled(node) {
            let cpu = ctx.device_as::<LoongArchCpuDt>(node)?;
            (
                cpu.cpu_id(),
                Some(CpuEndpoint {
                    cpu: cpu.cpu(),
                    interrupts: Arc::clone(cpu.interrupt_state()),
                }),
            )
        } else {
            (ctx.tree.get_u32(node, "reg")?, None)
        };
        if slots.iter().any(|(other, _)| *other == id) {
            return Err(DtError::InvalidProperty {
                node: ctx.path(),
                prop: String::from(prop),
                reason: format!(
                    "{} lists core {id} twice",
                    ctx.tree.path(node)?
                ),
            });
        }
        slots.push((id, ep));
    }
    slots.sort_by_key(|(id, _)| *id);
    Ok(slots)
}

/// Returns the enabled CPUs of `slots`, by ascending core id.
pub(crate) fn enabled_of(slots: &CpuSlots) -> CpuList {
    slots
        .iter()
        .filter_map(|(id, ep)| {
            ep.as_ref().map(|ep| {
                (
                    *id,
                    CpuEndpoint {
                        cpu: Arc::clone(&ep.cpu),
                        interrupts: Arc::clone(&ep.interrupts),
                    },
                )
            })
        })
        .collect()
}

/// Returns the number of core slots up to the last listed core.
pub(crate) fn core_count(slots: &CpuSlots) -> u32 {
    slots.last().map_or(1, |(id, _)| id + 1)
}

/// Maps the single interrupt cell to a hardware interrupt pin of the
/// boot CPU, the lowest core id, for devices wired straight to the
/// CPU pins. Interrupts the EIOINTC routes use [`connect_eiointc`].
///
/// [`connect_eiointc`]: LoongArchCpuIcDt::connect_eiointc
struct CpuIcDomain {
    path: String,
    boot_cpu: CpuEndpoint,
}

impl IrqDomain for CpuIcDomain {
    fn map(&self, cells: &[u32]) -> Result<IrqLine, DtError> {
        let invalid = |reason: String| DtError::InvalidProperty {
            node: self.path.clone(),
            prop: String::from("interrupts"),
            reason,
        };
        let [hwi] = cells else {
            return Err(invalid(format!(
                "expected 1 interrupt cell, found {}",
                cells.len()
            )));
        };
        let pin = hwi
            .checked_sub(HWI_FIRST_CELL)
            .filter(|pin| *pin < HWI_COUNT)
            .ok_or_else(|| {
                invalid(format!("interrupt {hwi} is not a hardware interrupt"))
            })?;
        let sink: Arc<dyn IrqSink> = Arc::new(DualHwiSink {
            cpu_sink: LoongArchCpuHwiSink::new(Arc::clone(&self.boot_cpu.cpu)),
            interrupts: Arc::clone(&self.boot_cpu.interrupts),
        });
        Ok(IrqLine::new(sink, pin))
    }
}

impl DtDriver for LoongArchCpuIcDriver {
    fn binding(&self) -> &'static DtBinding {
        &CPUIC_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let cells = ctx.u32_or("#interrupt-cells", 1)?;
        if cells != 1 {
            return Err(DtError::InvalidProperty {
                node: ctx.path(),
                prop: String::from("#interrupt-cells"),
                reason: format!("expected 1 cell, found {cells}"),
            });
        }

        let slots = listed_cpus(ctx, "cpus")?;
        let Some((_, boot_cpu)) = enabled_of(&slots).into_iter().next() else {
            return Err(DtError::InvalidProperty {
                node: ctx.path(),
                prop: String::from("cpus"),
                reason: String::from("no enabled CPU"),
            });
        };

        ctx.register_irq_domain(Arc::new(CpuIcDomain {
            path: ctx.path(),
            boot_cpu,
        }))?;
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(LoongArchCpuIcDt { slots }),
        })
    }
}

static TEST_FINISHER_BINDING: DtBinding = DtBinding {
    compatible: &["machina,loongarch-test-finisher"],
    description: "LoongArch test finisher",
    properties: &[DtPropSpec {
        name: "reg",
        kind: DtPropKind::U32List,
        required: true,
        description: "MMIO window of the finisher register",
    }],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

/// The finisher is a single 32-bit register at offset zero.
const TEST_FINISHER_REG_LEN: u64 = 4;

struct LoongArchTestFinisherDriver;

/// A LoongArch test finisher instantiated from a devicetree node.
pub struct LoongArchTestFinisherDt {
    device: Arc<LoongArchTestFinisher>,
}

impl LoongArchTestFinisherDt {
    /// Returns the probed test finisher device.
    #[must_use]
    pub fn device(&self) -> &Arc<LoongArchTestFinisher> {
        &self.device
    }
}

impl DtDriver for LoongArchTestFinisherDriver {
    fn binding(&self) -> &'static DtBinding {
        &TEST_FINISHER_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, TEST_FINISHER_REG_LEN)?;
        let bus_error = |err: &dyn std::fmt::Display| DtError::Bus {
            node: path.clone(),
            reason: err.to_string(),
        };

        let power = ctx.power()?;
        let device = LoongArchTestFinisher::new_named(&name);
        device.set_finish_handler(Box::new(move |pass| {
            power(if pass {
                PowerRequest::Shutdown
            } else {
                PowerRequest::Fail(1)
            });
        }));
        device
            .attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(&e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(LoongArchTestFinisherMmio(Arc::clone(&device))),
        );
        device
            .register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(&e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(LoongArchTestFinisherDt { device }),
        })
    }
}

impl DtDevice for LoongArchTestFinisherDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.device
            .realize_onto(sysbus, space)
            .map_err(|e| DtError::Bus {
                node: path,
                reason: e.to_string(),
            })
    }
}

static CPU_DRIVER: LoongArchCpuDriver = LoongArchCpuDriver;
static CPUIC_DRIVER: LoongArchCpuIcDriver = LoongArchCpuIcDriver;
static TEST_FINISHER_DRIVER: LoongArchTestFinisherDriver =
    LoongArchTestFinisherDriver;
static DRIVERS: [&dyn DtDriver; 7] = [
    &CPU_DRIVER,
    &CPUIC_DRIVER,
    &dt_intc::IPI_DRIVER,
    &dt_intc::EIOINTC_DRIVER,
    &dt_intc::PCH_PIC_DRIVER,
    &dt_intc::PCH_MSI_DRIVER,
    &TEST_FINISHER_DRIVER,
];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
