//! Devicetree drivers for the LoongArch external interrupt controllers
//! and the inter-processor interrupt block.
//!
//! The EIOINTC hangs off the CPU interrupt controller, and the PCH-PIC
//! and the PCH-MSI hang off the EIOINTC. Each driver finds its parent
//! through `interrupt-parent`, which its binding lists as a dependency,
//! so the parent is probed first. The IPI block has no interrupt
//! parent: each core reaches its own mailbox, and the block drives the
//! IPI pin of the cores its `cpus` property names.

use std::sync::Arc;

use machina_core::address::GPA;
use machina_guest_loongarch::loongarch::cpu::LoongArchCpuInterruptState;
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec, IrqDomain,
};
use machina_hw_core::irq::{empty_sink, InterruptSource, IrqLine, IrqSink};
use machina_hw_intc::eiointc::{self, Eiointc, EiointcIrqSink, EiointcMmio};
use machina_hw_intc::ipi::{self, LoongArchIpi, LoongArchIpiMmio};
use machina_hw_intc::pch_msi::{self, PchMsi, PchMsiMmio};
use machina_hw_intc::pch_pic::{self, PchPic, PchPicIrqSink, PchPicMmio};
use machina_memory::region::{MemoryRegion, MmioOps};

use crate::dt::{
    core_count, enabled_of, listed_cpus, CpuSlots, LoongArchCpuIcDt,
};
use crate::virt_machine::{
    LoongArchCpuIpiSink, LOONGARCH_PCH_MSI_IRQ_BASE, LOONGARCH_PCH_MSI_IRQ_NUM,
};

/// Interrupt sources the PCH-PIC of the reference board wires.
const PCH_PIC_IRQS: u32 = 32;

/// First vector of the EIOINTC the PCH-PIC sources are steered to.
const PCH_PIC_BASE_VEC: u32 = 0;

/// Trigger type cell of a level, active high PCH-PIC source.
const IRQ_LEVEL_HIGH: u32 = 4;

/// Most vectors a PCH-MSI doorbell can signal.
const PCH_MSI_MAX_VECS: u32 = 224;

const INTERRUPT_CONTROLLER: DtPropSpec = DtPropSpec {
    name: "interrupt-controller",
    kind: DtPropKind::Bool,
    required: false,
    description: "Marks the node as an interrupt controller",
};

const INTERRUPT_PARENT: DtPropSpec = DtPropSpec {
    name: "interrupt-parent",
    kind: DtPropKind::Phandle,
    required: true,
    description: "Controller the outputs are wired to",
};

static EIOINTC_BINDING: DtBinding = DtBinding {
    compatible: &["loongson,ls2k2000-eiointc", "loongson,htvec-1.0"],
    description: "LoongArch extended I/O interrupt controller",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window of the register block",
        },
        INTERRUPT_CONTROLLER,
        DtPropSpec {
            name: "#interrupt-cells",
            kind: DtPropKind::U32,
            required: false,
            description: "Cells of an interrupt specifier, the vector",
        },
        INTERRUPT_PARENT,
        DtPropSpec {
            name: "interrupts",
            kind: DtPropKind::U32List,
            required: true,
            description: "CPU interrupt the cores receive the vectors on",
        },
    ],
    phandle_deps: &["interrupt-parent"],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static PCH_PIC_BINDING: DtBinding = DtBinding {
    compatible: &["loongson,pch-pic-1.0"],
    description: "LoongArch PCH programmable interrupt controller",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window of the register block",
        },
        INTERRUPT_CONTROLLER,
        DtPropSpec {
            name: "#interrupt-cells",
            kind: DtPropKind::U32,
            required: false,
            description: "Cells of an interrupt specifier, source and type",
        },
        INTERRUPT_PARENT,
        DtPropSpec {
            name: "loongson,pic-base-vec",
            kind: DtPropKind::U32,
            required: false,
            description: "EIOINTC vector of output 0, default 0",
        },
    ],
    phandle_deps: &["interrupt-parent"],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static PCH_MSI_BINDING: DtBinding = DtBinding {
    compatible: &["loongson,pch-msi-1.0"],
    description: "LoongArch PCH message signalled interrupt controller",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window of the doorbell",
        },
        DtPropSpec {
            name: "msi-controller",
            kind: DtPropKind::Bool,
            required: false,
            description: "Marks the node as an MSI controller",
        },
        INTERRUPT_PARENT,
        DtPropSpec {
            name: "loongson,msi-base-vec",
            kind: DtPropKind::U32,
            required: false,
            description: "First EIOINTC vector of the doorbell, default 32",
        },
        DtPropSpec {
            name: "loongson,msi-num-vecs",
            kind: DtPropKind::U32,
            required: false,
            description: "Number of vectors of the doorbell, default 224",
        },
    ],
    phandle_deps: &["interrupt-parent"],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static IPI_BINDING: DtBinding = DtBinding {
    compatible: &["loongson,ipi"],
    description: "LoongArch inter-processor interrupt block",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window of the register block of the boot core",
        },
        DtPropSpec {
            name: "cpus",
            kind: DtPropKind::U32List,
            required: true,
            description: "Phandles of the CPUs that have a mailbox",
        },
    ],
    phandle_deps: &["cpus"],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

fn bus_error(path: String, err: impl std::fmt::Display) -> DtError {
    DtError::Bus {
        node: path,
        reason: err.to_string(),
    }
}

fn invalid(path: &str, prop: &str, reason: String) -> DtError {
    DtError::InvalidProperty {
        node: path.to_string(),
        prop: prop.to_string(),
        reason,
    }
}

/// Checks the `#interrupt-cells` of the probed node against `want`.
fn check_cells(ctx: &DtProbeCtx<'_>, want: u32) -> Result<(), DtError> {
    let cells = ctx.u32_or("#interrupt-cells", want)?;
    if cells == want {
        Ok(())
    } else {
        Err(invalid(
            &ctx.path(),
            "#interrupt-cells",
            format!("expected {want} cells, found {cells}"),
        ))
    }
}

/// Returns the one interrupt parent of the probed node.
fn interrupt_parent(
    ctx: &DtProbeCtx<'_>,
) -> Result<machina_dt::NodeId, DtError> {
    match ctx.phandle_nodes("interrupt-parent")?.as_slice() {
        [parent] => Ok(*parent),
        other => Err(invalid(
            &ctx.path(),
            "interrupt-parent",
            format!("expected 1 phandle, found {}", other.len()),
        )),
    }
}

/// Maps a window of `size` bytes at `base` onto `ops` for `device`.
macro_rules! map_window {
    (
        $ctx:expr, $device:expr, $name:expr, $base:expr, $size:expr, $ops:expr
    ) => {{
        let path = $ctx.path();
        $device
            .attach_to_bus($ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        $device
            .register_mmio(
                MemoryRegion::io($name, $size, Arc::new($ops)),
                GPA::new($base),
            )
            .map_err(|e| bus_error(path, e))?;
    }};
}

pub(crate) struct EiointcDriver;

/// The EIOINTC of a devicetree machine.
pub struct EiointcDt {
    eiointc: Arc<Eiointc>,
    cpuic: Arc<LoongArchCpuIcDt>,
}

impl EiointcDt {
    /// Returns the controller, shared with the machine.
    #[must_use]
    pub fn eiointc(&self) -> Arc<Eiointc> {
        Arc::clone(&self.eiointc)
    }
}

/// Maps the vector cell of an `interrupts` specifier to an EIOINTC input.
struct EiointcDomain {
    sink: Arc<dyn IrqSink>,
    path: String,
}

impl IrqDomain for EiointcDomain {
    fn map(&self, cells: &[u32]) -> Result<IrqLine, DtError> {
        let [vector] = cells else {
            return Err(invalid(
                &self.path,
                "interrupts",
                format!("expected 1 interrupt cell, found {}", cells.len()),
            ));
        };
        if *vector >= eiointc::VECTOR_COUNT {
            return Err(invalid(
                &self.path,
                "interrupts",
                format!("vector {vector} is out of range"),
            ));
        }
        Ok(IrqLine::new(Arc::clone(&self.sink), *vector))
    }
}

impl DtDriver for EiointcDriver {
    fn binding(&self) -> &'static DtBinding {
        &EIOINTC_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        check_cells(ctx, 1)?;
        let outputs = ctx.irq_count()?;
        if outputs != 1 {
            return Err(invalid(
                &path,
                "interrupts",
                format!("expected 1 output interrupt, found {outputs}"),
            ));
        }
        let cpuic =
            ctx.device_as::<LoongArchCpuIcDt>(interrupt_parent(ctx)?)?;
        // The cores are numbered from zero up to the last one listed,
        // a disabled core included.
        let cores = cpuic.core_count();
        let (base, size) = ctx.mmio_min(0, eiointc::MMIO_SIZE)?;

        let device = Arc::new(Eiointc::new_named(&name, cores));
        map_window!(
            ctx,
            device,
            &name,
            base,
            size,
            EiointcMmio(Arc::clone(&device))
        );
        ctx.register_irq_domain(Arc::new(EiointcDomain {
            sink: Arc::new(EiointcIrqSink(Arc::clone(&device))),
            path,
        }))?;
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(EiointcDt {
                eiointc: device,
                cpuic,
            }),
        })
    }
}

impl DtDevice for EiointcDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        // The cell is checked by the CPU controller's domain, which
        // also tells the pin the cores take the vectors on.
        let pin = ctx.irq(0)?.irq_num();
        let hwi = u8::try_from(pin).map_err(|_| {
            invalid(&ctx.path(), "interrupts", format!("pin {pin} is invalid"))
        })?;
        self.cpuic.connect_eiointc(&self.eiointc, hwi);
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.eiointc
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }
}

pub(crate) struct PchPicDriver;

/// The PCH-PIC of a devicetree machine.
pub struct PchPicDt {
    pic: Arc<PchPic>,
    eiointc: Arc<Eiointc>,
    base_vec: u32,
}

impl PchPicDt {
    /// Returns the controller, shared with the machine.
    #[must_use]
    pub fn pic(&self) -> Arc<PchPic> {
        Arc::clone(&self.pic)
    }
}

/// Maps the source and trigger cells of an `interrupts` specifier to a
/// PCH-PIC input.
struct PchPicDomain {
    sink: Arc<dyn IrqSink>,
    path: String,
}

impl IrqDomain for PchPicDomain {
    fn map(&self, cells: &[u32]) -> Result<IrqLine, DtError> {
        let [source, trigger] = cells else {
            return Err(invalid(
                &self.path,
                "interrupts",
                format!("expected 2 interrupt cells, found {}", cells.len()),
            ));
        };
        if *source >= PCH_PIC_IRQS {
            return Err(invalid(
                &self.path,
                "interrupts",
                format!("source {source} is out of range"),
            ));
        }
        if *trigger != IRQ_LEVEL_HIGH {
            return Err(invalid(
                &self.path,
                "interrupts",
                format!("trigger type {trigger} is not level, active high"),
            ));
        }
        Ok(IrqLine::new(Arc::clone(&self.sink), *source))
    }
}

impl DtDriver for PchPicDriver {
    fn binding(&self) -> &'static DtBinding {
        &PCH_PIC_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        check_cells(ctx, 2)?;
        let base_vec = ctx.u32_or("loongson,pic-base-vec", PCH_PIC_BASE_VEC)?;
        if base_vec >= pch_pic::OUTPUT_COUNT.min(eiointc::VECTOR_COUNT) {
            return Err(invalid(
                &path,
                "loongson,pic-base-vec",
                format!("vector {base_vec} is out of range"),
            ));
        }
        let parent = ctx.device_as::<EiointcDt>(interrupt_parent(ctx)?)?;
        let (base, size) = ctx.mmio_min(0, pch_pic::MMIO_SIZE)?;

        let device = Arc::new(PchPic::new_named(&name, PCH_PIC_IRQS));
        map_window!(
            ctx,
            device,
            &name,
            base,
            size,
            PchPicMmio(Arc::clone(&device))
        );
        ctx.register_irq_domain(Arc::new(PchPicDomain {
            sink: Arc::new(PchPicIrqSink(Arc::clone(&device))),
            path,
        }))?;
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(PchPicDt {
                pic: device,
                eiointc: parent.eiointc(),
                base_vec,
            }),
        })
    }
}

impl DtDevice for PchPicDt {
    fn connect(&self, _ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        // Output `n` is the vector the guest writes to HTMSI_VEC, and
        // it reaches the EIOINTC vector `base_vec + n`.
        let sink: Arc<dyn IrqSink> =
            Arc::new(EiointcIrqSink(Arc::clone(&self.eiointc)));
        let last = pch_pic::OUTPUT_COUNT.min(eiointc::VECTOR_COUNT);
        for output in 0..last - self.base_vec {
            self.pic.connect_output(
                output,
                InterruptSource::new(Arc::clone(&sink), self.base_vec + output),
            );
        }
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.pic
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }
}

pub(crate) struct PchMsiDriver;

/// The PCH-MSI of a devicetree machine.
pub struct PchMsiDt {
    msi: Arc<PchMsi>,
    eiointc: Arc<Eiointc>,
    base_vec: u32,
    num_vecs: u32,
}

impl PchMsiDt {
    /// Returns the controller, shared with the machine.
    #[must_use]
    pub fn msi(&self) -> Arc<PchMsi> {
        Arc::clone(&self.msi)
    }
}

/// Signals one vector of the doorbell, as a device writing the message.
struct PchMsiSink {
    doorbell: PchMsiMmio,
    base_vec: u32,
}

impl IrqSink for PchMsiSink {
    fn set_irq(&self, irq: u32, level: bool) {
        // A message has no level to take back.
        if level {
            self.doorbell.write(0, 4, u64::from(self.base_vec + irq));
        }
    }
}

/// Maps the vector index cell of an MSI specifier to a doorbell vector.
struct PchMsiDomain {
    sink: Arc<dyn IrqSink>,
    num_vecs: u32,
    path: String,
}

impl IrqDomain for PchMsiDomain {
    fn map(&self, cells: &[u32]) -> Result<IrqLine, DtError> {
        let [index] = cells else {
            return Err(invalid(
                &self.path,
                "interrupts",
                format!("expected 1 interrupt cell, found {}", cells.len()),
            ));
        };
        if *index >= self.num_vecs {
            return Err(invalid(
                &self.path,
                "interrupts",
                format!("vector {index} is out of range"),
            ));
        }
        Ok(IrqLine::new(Arc::clone(&self.sink), *index))
    }
}

impl DtDriver for PchMsiDriver {
    fn binding(&self) -> &'static DtBinding {
        &PCH_MSI_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let base_vec =
            ctx.u32_or("loongson,msi-base-vec", LOONGARCH_PCH_MSI_IRQ_BASE)?;
        let num_vecs =
            ctx.u32_or("loongson,msi-num-vecs", LOONGARCH_PCH_MSI_IRQ_NUM)?;
        if num_vecs == 0 || num_vecs > PCH_MSI_MAX_VECS {
            return Err(invalid(
                &path,
                "loongson,msi-num-vecs",
                format!(
                    "{num_vecs} is outside the range 1..={PCH_MSI_MAX_VECS}"
                ),
            ));
        }
        if u64::from(base_vec) + u64::from(num_vecs)
            > u64::from(eiointc::VECTOR_COUNT)
        {
            return Err(invalid(
                &path,
                "loongson,msi-base-vec",
                format!(
                    "vectors {base_vec}..{} do not fit the EIOINTC",
                    u64::from(base_vec) + u64::from(num_vecs)
                ),
            ));
        }
        let parent = ctx.device_as::<EiointcDt>(interrupt_parent(ctx)?)?;
        let (base, size) = ctx.mmio_min(0, pch_msi::MMIO_SIZE)?;

        let device = Arc::new(PchMsi::new_named(&name, base_vec, num_vecs));
        map_window!(
            ctx,
            device,
            &name,
            base,
            size,
            PchMsiMmio(Arc::clone(&device))
        );
        ctx.register_irq_domain(Arc::new(PchMsiDomain {
            sink: Arc::new(PchMsiSink {
                doorbell: PchMsiMmio(Arc::clone(&device)),
                base_vec,
            }),
            num_vecs,
            path,
        }))?;
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(PchMsiDt {
                msi: device,
                eiointc: parent.eiointc(),
                base_vec,
                num_vecs,
            }),
        })
    }
}

impl DtDevice for PchMsiDt {
    fn connect(&self, _ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        let sink: Arc<dyn IrqSink> =
            Arc::new(EiointcIrqSink(Arc::clone(&self.eiointc)));
        for index in 0..self.num_vecs {
            self.msi.connect_output(
                index,
                InterruptSource::new(Arc::clone(&sink), self.base_vec + index),
            );
        }
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.msi
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.msi.reset_runtime();
    }
}

pub(crate) struct IpiDriver;

/// The IPI block of a devicetree machine.
pub struct LoongArchIpiDt {
    ipi: Arc<LoongArchIpi>,
    slots: CpuSlots,
}

impl LoongArchIpiDt {
    /// Returns the block, shared with the machine.
    #[must_use]
    pub fn ipi(&self) -> Arc<LoongArchIpi> {
        Arc::clone(&self.ipi)
    }

    /// Returns the core ids of the enabled cores, whose mailbox raises
    /// the IPI pin of a CPU.
    #[must_use]
    pub fn cpu_ids(&self) -> Vec<u32> {
        self.slots
            .iter()
            .filter(|(_, cpu)| cpu.is_some())
            .map(|(id, _)| *id)
            .collect()
    }

    /// Returns the number of mailboxes, one per core slot up to the
    /// last listed core.
    #[must_use]
    pub fn mailbox_count(&self) -> u32 {
        core_count(&self.slots)
    }
}

impl DtDriver for IpiDriver {
    fn binding(&self) -> &'static DtBinding {
        &IPI_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let name = ctx.tree.name(ctx.node)?.to_string();
        let slots = listed_cpus(ctx, "cpus")?;
        let cpus = enabled_of(&slots);
        if cpus.is_empty() {
            return Err(invalid(
                &ctx.path(),
                "cpus",
                String::from("no enabled CPU"),
            ));
        }
        // One mailbox per core id up to the last one listed, which
        // keeps the mailbox index equal to the core id.
        let mailboxes = core_count(&slots);
        let (base, size) = ctx.mmio_min(0, ipi::MMIO_SIZE)?;

        // The window is the register block as the boot core sees it, as
        // in the machine without a devicetree.
        let device = Arc::new(LoongArchIpi::new_named(&name, mailboxes));
        map_window!(
            ctx,
            device,
            &name,
            base,
            size,
            LoongArchIpiMmio(Arc::clone(&device), 0)
        );
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(LoongArchIpiDt { ipi: device, slots }),
        })
    }
}

struct DualIpiSink {
    cpu_sink: LoongArchCpuIpiSink,
    interrupts: Arc<LoongArchCpuInterruptState>,
}

impl IrqSink for DualIpiSink {
    fn set_irq(&self, irq: u32, level: bool) {
        self.cpu_sink.set_irq(irq, level);
        self.interrupts.set_ipi_interrupt_pending(level);
    }
}

impl DtDevice for LoongArchIpiDt {
    fn connect(&self, _ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        // The mailbox of a disabled core keeps its place and drives an
        // empty sink.
        for (cpu_id, ep) in &self.slots {
            let sink = match ep {
                Some(ep) => Arc::new(DualIpiSink {
                    cpu_sink: LoongArchCpuIpiSink {
                        cpu: Arc::clone(&ep.cpu),
                    },
                    interrupts: Arc::clone(&ep.interrupts),
                }) as Arc<dyn IrqSink>,
                None => empty_sink(),
            };
            self.ipi
                .connect_output(*cpu_id, InterruptSource::new(sink, 0));
        }
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.ipi
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }
}

pub(crate) static IPI_DRIVER: IpiDriver = IpiDriver;
pub(crate) static EIOINTC_DRIVER: EiointcDriver = EiointcDriver;
pub(crate) static PCH_PIC_DRIVER: PchPicDriver = PchPicDriver;
pub(crate) static PCH_MSI_DRIVER: PchMsiDriver = PchMsiDriver;
