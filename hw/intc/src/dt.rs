//! Devicetree drivers for the SiFive PLIC and the CLINT.

use std::sync::Arc;

use machina_core::address::GPA;
use machina_dt::{DeviceTree, NodeId};
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec, IrqDomain,
};
use machina_hw_core::irq::{InterruptSource, IrqLine, IrqSink, SplitIrq};
use machina_memory::region::MemoryRegion;

use crate::aclint::{Aclint, AclintMmio, MTIME_OFFSET};
use crate::plic::{
    Plic, PlicIrqSink, PlicMmio, CONTEXT_BASE, CONTEXT_STRIDE, PENDING_BASE,
};

static BINDING: DtBinding = DtBinding {
    compatible: &["sifive,plic-1.0.0", "riscv,plic0", "thead,c900-plic"],
    description: "RISC-V platform-level interrupt controller",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window of the register block",
        },
        DtPropSpec {
            name: "riscv,ndev",
            kind: DtPropKind::U32,
            required: true,
            description: "Number of interrupt sources",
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
        DtPropSpec {
            name: "interrupts-extended",
            kind: DtPropKind::U32List,
            required: false,
            description: "Per-context outputs to the hart controllers",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

/// Highest source id of the PLIC specification, which has 10-bit ids.
const MAX_SOURCES: u32 = 1023;
/// Highest context count of the PLIC specification.
const MAX_CONTEXTS: u32 = 15872;

struct PlicDriver;

struct PlicDt {
    plic: Arc<Plic>,
}

/// Maps a one-cell `interrupts` specifier to a PLIC source.
struct PlicDomain {
    sink: Arc<dyn IrqSink>,
    num_sources: u32,
    path: String,
}

impl IrqDomain for PlicDomain {
    fn map(&self, cells: &[u32]) -> Result<IrqLine, DtError> {
        let [source] = cells else {
            return Err(DtError::InvalidProperty {
                node: self.path.clone(),
                prop: String::from("interrupts"),
                reason: format!(
                    "expected 1 interrupt cell, found {}",
                    cells.len()
                ),
            });
        };
        if *source == 0 || *source >= self.num_sources {
            return Err(DtError::InvalidProperty {
                node: self.path.clone(),
                prop: String::from("interrupts"),
                reason: format!("source {source} is out of range"),
            });
        }
        Ok(IrqLine::new(Arc::clone(&self.sink), *source))
    }
}

/// Adapts a domain-mapped line to the sink shape of a PLIC context output.
///
/// The line already carries its downstream input number, so the number
/// passed by the caller is ignored.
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

impl DtDriver for PlicDriver {
    fn binding(&self) -> &'static DtBinding {
        &BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let ndev = ctx.u32("riscv,ndev")?;
        if !(1..=MAX_SOURCES).contains(&ndev) {
            return Err(DtError::InvalidProperty {
                node: path,
                prop: String::from("riscv,ndev"),
                reason: format!(
                    "{ndev} is outside the supported range 1..={MAX_SOURCES}"
                ),
            });
        }
        // Source 0 is reserved, so a PLIC with N devices has N + 1 inputs.
        let num_sources = ndev + 1;
        // Each interrupts-extended entry is one hart context.
        let num_contexts =
            if ctx.tree.property(ctx.node, "interrupts-extended").is_ok() {
                ctx.irq_count()?
            } else {
                0
            };
        let num_contexts = u32::try_from(num_contexts)
            .ok()
            .filter(|count| *count <= MAX_CONTEXTS)
            .ok_or_else(|| DtError::InvalidProperty {
                node: path.clone(),
                prop: String::from("interrupts-extended"),
                reason: format!(
                    "{num_contexts} contexts exceed the maximum \
                     {MAX_CONTEXTS}"
                ),
            })?;

        // The window must reach the last context, or the pending bits
        // when the PLIC has no context at all.
        let min_size = if num_contexts > 0 {
            CONTEXT_BASE + u64::from(num_contexts) * CONTEXT_STRIDE
        } else {
            PENDING_BASE + u64::from(num_sources.div_ceil(32)) * 4
        };
        let (base, size) = ctx.mmio_min(0, min_size)?;

        let plic = Arc::new(Plic::new_named(&name, num_sources, num_contexts));
        plic.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(PlicMmio(Arc::clone(&plic))),
        );
        plic.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path.clone(), e))?;

        ctx.register_irq_domain(Arc::new(PlicDomain {
            sink: Arc::new(PlicIrqSink(Arc::clone(&plic))),
            num_sources,
            path,
        }))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(PlicDt { plic }),
        })
    }
}

/// A sink that discards every level change, for an output whose
/// target hart is disabled.
fn empty_sink() -> Arc<dyn IrqSink> {
    Arc::new(SplitIrq::new(Vec::new()))
}

/// Returns true when the hart controller `intc` sits under no disabled
/// node. A disabled hart has no controller domain, so its outputs get
/// an empty sink instead of a line into a CPU.
fn hart_enabled(tree: &DeviceTree, intc: NodeId) -> Result<bool, DtError> {
    let mut node = Some(intc);
    while let Some(id) = node {
        if !tree.is_enabled(id) {
            return Ok(false);
        }
        node = tree.parent(id)?;
    }
    Ok(true)
}

impl DtDevice for PlicDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        let specs = ctx.tree.interrupts(ctx.node)?;
        // Entry i of interrupts-extended is the output of context i.
        for (index, spec) in specs.iter().enumerate() {
            let enabled = hart_enabled(ctx.tree, spec.controller)?;
            let line = if enabled {
                ctx.irq(index)?
            } else {
                IrqLine::new(
                    empty_sink(),
                    spec.cells.first().copied().unwrap_or(0),
                )
            };
            let context =
                u32::try_from(index).map_err(|_| DtError::InvalidProperty {
                    node: ctx.path(),
                    prop: String::from("interrupts-extended"),
                    reason: String::from("too many contexts"),
                })?;
            let irq = line.irq_num();
            self.plic.connect_context_output(
                context,
                InterruptSource::new(Arc::new(LineSink(line)), irq),
            );
        }
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.plic
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.plic.reset_runtime();
    }
}

static CLINT_BINDING: DtBinding = DtBinding {
    compatible: &["riscv,clint0", "sifive,clint0", "thead,c900-clint"],
    description: "RISC-V core-local interruptor",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window of the register block",
        },
        DtPropSpec {
            name: "interrupts-extended",
            kind: DtPropKind::U32List,
            required: true,
            description: "Software and timer outputs of each hart",
        },
        DtPropSpec {
            name: "clock-frequency",
            kind: DtPropKind::U32,
            required: false,
            description: "Frequency of the mtime counter",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

/// Machine software interrupt cell of a hart controller.
const IRQ_MSI: u32 = 3;
/// Machine timer interrupt cell of a hart controller.
const IRQ_MTI: u32 = 7;

struct ClintDriver;

struct ClintDt {
    clint: Arc<Aclint>,
}

fn clint_error(path: &str, reason: String) -> DtError {
    DtError::InvalidProperty {
        node: path.to_string(),
        prop: String::from("interrupts-extended"),
        reason,
    }
}

impl DtDriver for ClintDriver {
    fn binding(&self) -> &'static DtBinding {
        &CLINT_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let specs = ctx
            .tree
            .interrupts(ctx.node)
            .map_err(|err| clint_error(&path, err.to_string()))?;
        if specs.is_empty() || specs.len() % 2 != 0 {
            return Err(clint_error(
                &path,
                format!(
                    "expected a software and a timer entry per hart, \
                     found {} entries",
                    specs.len()
                ),
            ));
        }
        for (hart, pair) in specs.chunks(2).enumerate() {
            let cells = [pair[0].cells.as_slice(), pair[1].cells.as_slice()];
            let swapped = [cells[1], cells[0]];
            let wanted: [&[u32]; 2] = [&[IRQ_MSI], &[IRQ_MTI]];
            if cells != wanted && swapped != wanted {
                return Err(clint_error(
                    &path,
                    format!(
                        "hart {hart} must list interrupts {IRQ_MSI} and \
                         {IRQ_MTI}, found {:?} and {:?}",
                        cells[0], cells[1]
                    ),
                ));
            }
        }
        let num_harts = u32::try_from(specs.len() / 2)
            .map_err(|_| clint_error(&path, String::from("too many harts")))?;
        // The window must reach the mtime register at the end of the
        // block.
        let (base, size) = ctx.mmio_min(0, MTIME_OFFSET + 8)?;

        let clint = Arc::new(Aclint::new_named(&name, num_harts));
        clint
            .attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(AclintMmio(Arc::clone(&clint))),
        );
        clint
            .register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(ClintDt { clint }),
        })
    }
}

impl DtDevice for ClintDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        // Entries 2h and 2h + 1 are the software and timer outputs of
        // hart h, in either order; the interrupt number tells them apart.
        let specs = ctx
            .tree
            .interrupts(ctx.node)
            .map_err(|err| clint_error(&ctx.path(), err.to_string()))?;
        for (index, spec) in specs.iter().enumerate() {
            let enabled = hart_enabled(ctx.tree, spec.controller)?;
            let line = if enabled {
                ctx.irq(index)?
            } else {
                IrqLine::new(
                    empty_sink(),
                    spec.cells.first().copied().unwrap_or(0),
                )
            };
            let hart = u32::try_from(index / 2).map_err(|_| {
                clint_error(&ctx.path(), String::from("too many harts"))
            })?;
            if spec.cells == [IRQ_MSI] {
                self.clint.connect_msi(hart, line);
            } else {
                self.clint.connect_mti(hart, line);
            }
        }
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.clint
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.clint.reset_runtime();
    }
}

static DRIVER: PlicDriver = PlicDriver;
static CLINT_DRIVER: ClintDriver = ClintDriver;
static DRIVERS: [&dyn DtDriver; 2] = [&DRIVER, &CLINT_DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
