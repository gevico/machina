//! Devicetree driver for the SiFive PLIC.

use std::sync::Arc;

use machina_core::address::GPA;
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec, IrqDomain,
};
use machina_hw_core::irq::{InterruptSource, IrqLine, IrqSink};
use machina_memory::region::MemoryRegion;

use crate::plic::{Plic, PlicIrqSink, PlicMmio};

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
        let (base, size) = ctx.mmio(0)?;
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

impl DtDevice for PlicDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        // Entry i of interrupts-extended is the output of context i.
        for index in 0..ctx.irq_count()? {
            let line = ctx.irq(index)?;
            let context =
                u32::try_from(index).expect("context count is bounded");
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

static DRIVER: PlicDriver = PlicDriver;
static DRIVERS: [&dyn DtDriver; 1] = [&DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
