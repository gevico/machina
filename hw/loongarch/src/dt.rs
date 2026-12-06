//! Devicetree drivers for LoongArch CPUs and their interrupt wiring.

use std::sync::{Arc, Mutex};

use machina_guest_loongarch::loongarch::cpu::LoongArchCpu;
use machina_hw_core::dt::{
    DtBinding, DtDevice, DtDriver, DtError, DtInstance, DtProbeCtx, DtPropKind,
    DtPropSpec, IrqDomain,
};
use machina_hw_core::irq::{empty_sink, InterruptSource, IrqLine, IrqSink};
use machina_hw_intc::eiointc::Eiointc;

use crate::dt_intc;
pub use crate::dt_intc::{EiointcDt, LoongArchIpiDt, PchMsiDt, PchPicDt};
use crate::interrupt::{LoongArchCpuHwiSink, LoongArchInterruptCascade};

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
}

impl DtDevice for LoongArchCpuDt {}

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

/// CPUs by core id.
pub(crate) type CpuList = Vec<(u32, Arc<Mutex<LoongArchCpu>>)>;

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
        for (cpu_id, cpu) in &self.slots {
            let sink = match cpu {
                Some(cpu) => {
                    Arc::new(LoongArchCpuHwiSink::new(Arc::clone(cpu)))
                        as Arc<dyn IrqSink>
                }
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
pub(crate) type CpuSlots = Vec<(u32, Option<Arc<Mutex<LoongArchCpu>>>)>;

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
        let (id, cpu) = if ctx.tree.is_enabled(node) {
            let cpu = ctx.device_as::<LoongArchCpuDt>(node)?;
            (cpu.cpu_id(), Some(cpu.cpu()))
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
        slots.push((id, cpu));
    }
    slots.sort_by_key(|(id, _)| *id);
    Ok(slots)
}

/// Returns the enabled CPUs of `slots`, by ascending core id.
pub(crate) fn enabled_of(slots: &CpuSlots) -> CpuList {
    slots
        .iter()
        .filter_map(|(id, cpu)| cpu.as_ref().map(|cpu| (*id, Arc::clone(cpu))))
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
    boot_cpu: Arc<Mutex<LoongArchCpu>>,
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
        let sink: Arc<dyn IrqSink> =
            Arc::new(LoongArchCpuHwiSink::new(Arc::clone(&self.boot_cpu)));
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

static CPU_DRIVER: LoongArchCpuDriver = LoongArchCpuDriver;
static CPUIC_DRIVER: LoongArchCpuIcDriver = LoongArchCpuIcDriver;
static DRIVERS: [&dyn DtDriver; 6] = [
    &CPU_DRIVER,
    &CPUIC_DRIVER,
    &dt_intc::IPI_DRIVER,
    &dt_intc::EIOINTC_DRIVER,
    &dt_intc::PCH_PIC_DRIVER,
    &dt_intc::PCH_MSI_DRIVER,
];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
