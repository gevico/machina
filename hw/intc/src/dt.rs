//! Devicetree drivers for interrupt controllers in `machina-hw-intc`.

use std::sync::Arc;

use machina_core::address::GPA;
use machina_dt::{DeviceTree, NodeId};
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec, IrqDomain,
};
use machina_hw_core::irq::{empty_sink, InterruptSource, IrqLine, IrqSink};
use machina_hw_core::pci::{
    register_dt_irq_domain, register_dt_msi_target, PciMsiTarget,
};
use machina_memory::region::MemoryRegion;

use crate::aclint::{Aclint, AclintMmio, MTIME_OFFSET};
use crate::aplic::{
    RiscvAplic, RiscvAplicIrqSink, RiscvAplicMmio, APLIC_IDC_BASE,
    APLIC_IDC_SIZE,
};
use crate::gicv3::{
    GicV3, GicV3DistMmio, GicV3IrqSink, GicV3Its, GicV3ItsMmio,
    GicV3RedistMmio, GICD_SIZE, GICR_STRIDE, GIC_PPI_BASE, GIC_SPI_BASE,
    GITS_SIZE, GITS_TRANSLATER_OFFSET,
};
use crate::imsic::{
    RiscvImsic, RiscvImsicMmio, IMSIC_MAX_ID, IMSIC_MIN_ID, IMSIC_MMIO_PAGE_SZ,
};
use crate::liointc::{
    self, Liointc, LiointcIrqSink, LiointcMmio, IRQ_COUNT as LIOINTC_IRQS,
    PARENT_COUNT as LIOINTC_PARENTS,
};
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

pub struct PlicDt {
    plic: Arc<Plic>,
}

impl PlicDt {
    /// Returns the underlying PLIC device instance.
    #[must_use]
    pub fn device(&self) -> &Arc<Plic> {
        &self.plic
    }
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

/// A CLINT/ACLINT instance probed from a devicetree node.
pub struct ClintDt {
    clint: Arc<Aclint>,
    base: u64,
}

impl ClintDt {
    /// Returns the underlying ACLINT device.
    #[must_use]
    pub fn device(&self) -> &Arc<Aclint> {
        &self.clint
    }

    /// Returns the guest physical base address of the CLINT window.
    #[must_use]
    pub const fn base(&self) -> u64 {
        self.base
    }

    /// Returns the guest physical address of the `mtime` register.
    #[must_use]
    pub const fn mtime_addr(&self) -> u64 {
        self.base + MTIME_OFFSET
    }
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
        clint.attach_clock_source(ctx.clock_source());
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
            device: Arc::new(ClintDt { clint, base }),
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

/// Machine external interrupt cell of a RISC-V hart controller.
const IRQ_MEI: u32 = 11;

fn invalid(path: &str, prop: &str, reason: String) -> DtError {
    DtError::InvalidProperty {
        node: path.to_string(),
        prop: prop.to_string(),
        reason,
    }
}

static LIOINTC_BINDING: DtBinding = DtBinding {
    compatible: &["loongson,liointc-2.0"],
    description: "Loongson local I/O interrupt controller",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window of the register block",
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
            description: "Cells of an interrupt specifier (1 or 2, default 2)",
        },
        DtPropSpec {
            name: "interrupts",
            kind: DtPropKind::U32List,
            required: false,
            description: "Parent interrupt specifiers",
        },
        DtPropSpec {
            name: "interrupts-extended",
            kind: DtPropKind::U32List,
            required: false,
            description: "Per-output parent interrupt specifiers",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct LiointcDriver;

/// A Loongson LIOINTC instance built from a devicetree node.
pub struct LiointcDt {
    liointc: Arc<Liointc>,
}

impl LiointcDt {
    /// Returns the probed LIOINTC device.
    #[must_use]
    pub fn device(&self) -> &Arc<Liointc> {
        &self.liointc
    }
}

struct LiointcDomain {
    sink: Arc<dyn IrqSink>,
    cell_count: usize,
    path: String,
}

impl IrqDomain for LiointcDomain {
    fn map(&self, cells: &[u32]) -> Result<IrqLine, DtError> {
        if cells.len() != self.cell_count {
            return Err(invalid(
                &self.path,
                "interrupts",
                format!(
                    "expected {} interrupt cells, found {}",
                    self.cell_count,
                    cells.len()
                ),
            ));
        }
        let irq = cells[0];
        if irq >= LIOINTC_IRQS {
            return Err(invalid(
                &self.path,
                "interrupts",
                format!("source {irq} is out of range"),
            ));
        }
        Ok(IrqLine::new(Arc::clone(&self.sink), irq))
    }
}

impl DtDriver for LiointcDriver {
    fn binding(&self) -> &'static DtBinding {
        &LIOINTC_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let cells = ctx.u32_or("#interrupt-cells", 2)?;
        if cells != 1 && cells != 2 {
            return Err(invalid(
                &path,
                "#interrupt-cells",
                format!("expected 1 or 2 cells, found {cells}"),
            ));
        }
        let parent_count = ctx.irq_count()?;
        if parent_count > LIOINTC_PARENTS {
            return Err(invalid(
                &path,
                "interrupts",
                format!(
                    "{parent_count} parent outputs exceed the maximum \
                     {LIOINTC_PARENTS}"
                ),
            ));
        }
        let (base, size) = ctx.mmio_min(0, liointc::MMIO_SIZE)?;

        let liointc = Arc::new(Liointc::new_named(&name));
        liointc
            .attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(LiointcMmio(Arc::clone(&liointc))),
        );
        liointc
            .register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path.clone(), e))?;
        ctx.register_irq_domain(Arc::new(LiointcDomain {
            sink: Arc::new(LiointcIrqSink(Arc::clone(&liointc))),
            cell_count: cells as usize,
            path,
        }))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(LiointcDt { liointc }),
        })
    }
}

impl DtDevice for LiointcDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        let specs = ctx.tree.interrupts(ctx.node)?;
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
            let irq = line.irq_num();
            self.liointc.connect_output(
                index as u32,
                InterruptSource::new(Arc::new(LineSink(line)), irq),
            );
        }
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.liointc
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.liointc.reset_runtime();
    }
}

static APLIC_BINDING: DtBinding = DtBinding {
    compatible: &["riscv,aplic"],
    description: "RISC-V Advanced Platform-Level Interrupt Controller",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window of the APLIC domain",
        },
        DtPropSpec {
            name: "riscv,num-sources",
            kind: DtPropKind::U32,
            required: true,
            description: "Number of interrupt sources (1..=1023)",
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
            description: "Cells of an interrupt specifier (1 or 2, default 2)",
        },
        DtPropSpec {
            name: "interrupts-extended",
            kind: DtPropKind::U32List,
            required: false,
            description: "Per-IDC outputs in direct delivery mode",
        },
        DtPropSpec {
            name: "msi-parent",
            kind: DtPropKind::Phandle,
            required: false,
            description: "IMSIC node for MSI delivery mode",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

/// Default priority width of a RISC-V APLIC domain (8-bit priorities).
const APLIC_DEFAULT_IPRIO_BITS: u32 = 8;

struct RiscvAplicDriver;

/// A RISC-V APLIC instance built from a devicetree node.
pub struct RiscvAplicDt {
    aplic: Arc<RiscvAplic>,
    msimode: bool,
}

impl RiscvAplicDt {
    /// Returns the probed APLIC device.
    #[must_use]
    pub fn device(&self) -> &Arc<RiscvAplic> {
        &self.aplic
    }
}

struct AplicDomain {
    sink: Arc<dyn IrqSink>,
    num_sources: u32,
    cell_count: usize,
    path: String,
}

impl IrqDomain for AplicDomain {
    fn map(&self, cells: &[u32]) -> Result<IrqLine, DtError> {
        if cells.len() != self.cell_count {
            return Err(invalid(
                &self.path,
                "interrupts",
                format!(
                    "expected {} interrupt cells, found {}",
                    self.cell_count,
                    cells.len()
                ),
            ));
        }
        let source = cells[0];
        if source == 0 || source >= self.num_sources {
            return Err(invalid(
                &self.path,
                "interrupts",
                format!("source {source} is out of range"),
            ));
        }
        Ok(IrqLine::new(Arc::clone(&self.sink), source))
    }
}

impl DtDriver for RiscvAplicDriver {
    fn binding(&self) -> &'static DtBinding {
        &APLIC_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let cells = ctx.u32_or("#interrupt-cells", 2)?;
        if cells != 1 && cells != 2 {
            return Err(invalid(
                &path,
                "#interrupt-cells",
                format!("expected 1 or 2 cells, found {cells}"),
            ));
        }
        let ndev = ctx.u32("riscv,num-sources")?;
        if !(1..=MAX_SOURCES).contains(&ndev) {
            return Err(invalid(
                &path,
                "riscv,num-sources",
                format!(
                    "{ndev} is outside the supported range 1..={MAX_SOURCES}"
                ),
            ));
        }
        let num_irqs = ndev + 1;
        let msimode = ctx.tree.property(ctx.node, "msi-parent").is_ok();
        let specs =
            if ctx.tree.property(ctx.node, "interrupts-extended").is_ok() {
                ctx.tree.interrupts(ctx.node).map_err(|err| {
                    invalid(&path, "interrupts-extended", err.to_string())
                })?
            } else {
                Vec::new()
            };
        let num_harts = if msimode {
            1
        } else {
            u32::try_from(specs.len().max(1)).map_err(|_| {
                invalid(
                    &path,
                    "interrupts-extended",
                    String::from("too many harts"),
                )
            })?
        };
        let mmode = !specs.is_empty()
            && specs.iter().all(|spec| spec.cells == [IRQ_MEI]);

        let min_size = if msimode {
            APLIC_IDC_BASE
        } else {
            APLIC_IDC_BASE + u64::from(num_harts) * APLIC_IDC_SIZE
        };
        let (base, size) = ctx.mmio_min(0, min_size)?;

        let aplic = Arc::new(RiscvAplic::new_named(
            &name,
            num_irqs,
            num_harts,
            APLIC_DEFAULT_IPRIO_BITS,
            msimode,
            mmode,
        ));
        aplic
            .attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(RiscvAplicMmio(Arc::clone(&aplic))),
        );
        aplic
            .register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path.clone(), e))?;
        ctx.register_irq_domain(Arc::new(AplicDomain {
            sink: Arc::new(RiscvAplicIrqSink(Arc::clone(&aplic))),
            num_sources: num_irqs,
            cell_count: cells as usize,
            path,
        }))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(RiscvAplicDt { aplic, msimode }),
        })
    }
}

impl DtDevice for RiscvAplicDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        if self.msimode {
            return Ok(());
        }
        let specs = ctx.tree.interrupts(ctx.node)?;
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
            let hart_idx = u32::try_from(index).map_err(|_| {
                invalid(
                    &ctx.path(),
                    "interrupts-extended",
                    String::from("too many harts"),
                )
            })?;
            let irq = line.irq_num();
            self.aplic.connect_output(
                hart_idx,
                InterruptSource::new(Arc::new(LineSink(line)), irq),
            );
        }
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.aplic
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.aplic.reset_runtime();
    }
}

static IMSIC_BINDING: DtBinding = DtBinding {
    compatible: &["riscv,imsics", "riscv,imsic"],
    description: "RISC-V Incoming MSI Controller",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO interrupt-file pages",
        },
        DtPropSpec {
            name: "interrupt-controller",
            kind: DtPropKind::Bool,
            required: false,
            description: "Marks the node as an interrupt controller",
        },
        DtPropSpec {
            name: "msi-controller",
            kind: DtPropKind::Bool,
            required: false,
            description: "Marks the node as an MSI controller",
        },
        DtPropSpec {
            name: "#interrupt-cells",
            kind: DtPropKind::U32,
            required: false,
            description: "Cells of an interrupt specifier (0)",
        },
        DtPropSpec {
            name: "riscv,num-ids",
            kind: DtPropKind::U32,
            required: false,
            description: "Highest MSI identity (63..=2047, default 63)",
        },
        DtPropSpec {
            name: "interrupts-extended",
            kind: DtPropKind::U32List,
            required: false,
            description:
                "Per-page external interrupt outputs to hart controllers",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct RiscvImsicDriver;

/// A RISC-V IMSIC instance built from a devicetree node.
pub struct RiscvImsicDt {
    imsic: Arc<RiscvImsic>,
}

impl RiscvImsicDt {
    /// Returns the probed IMSIC device.
    #[must_use]
    pub fn device(&self) -> &Arc<RiscvImsic> {
        &self.imsic
    }
}

impl DtDriver for RiscvImsicDriver {
    fn binding(&self) -> &'static DtBinding {
        &IMSIC_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let num_ids = ctx.u32_or("riscv,num-ids", IMSIC_MIN_ID)?;
        if !(IMSIC_MIN_ID..=IMSIC_MAX_ID).contains(&num_ids) {
            return Err(invalid(
                &path,
                "riscv,num-ids",
                format!(
                    "{num_ids} is outside the supported range \
                     {IMSIC_MIN_ID}..={IMSIC_MAX_ID}"
                ),
            ));
        }
        let specs =
            if ctx.tree.property(ctx.node, "interrupts-extended").is_ok() {
                ctx.tree.interrupts(ctx.node).map_err(|err| {
                    invalid(&path, "interrupts-extended", err.to_string())
                })?
            } else {
                Vec::new()
            };
        let num_pages = u32::try_from(specs.len().max(1)).map_err(|_| {
            invalid(
                &path,
                "interrupts-extended",
                String::from("too many pages"),
            )
        })?;
        let mmode = !specs.is_empty()
            && specs.iter().all(|spec| spec.cells == [IRQ_MEI]);
        let (base, size) =
            ctx.mmio_min(0, IMSIC_MMIO_PAGE_SZ * u64::from(num_pages))?;

        let imsic = Arc::new(RiscvImsic::new_named(
            &name,
            mmode,
            0,
            num_pages,
            num_ids + 1,
        ));
        imsic
            .attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(RiscvImsicMmio(Arc::clone(&imsic))),
        );
        imsic
            .register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(RiscvImsicDt { imsic }),
        })
    }
}

impl DtDevice for RiscvImsicDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        let specs = ctx.tree.interrupts(ctx.node)?;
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
            let page = u32::try_from(index).map_err(|_| {
                invalid(
                    &ctx.path(),
                    "interrupts-extended",
                    String::from("too many pages"),
                )
            })?;
            let irq = line.irq_num();
            self.imsic.connect_output(
                page,
                InterruptSource::new(Arc::new(LineSink(line)), irq),
            );
        }
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.imsic
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.imsic.reset_runtime();
    }
}

static GICV3_BINDING: DtBinding = DtBinding {
    compatible: &["arm,gic-v3"],
    description: "ARM Generic Interrupt Controller v3",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO windows for GICD and GICR",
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
            description: "Cells of an interrupt specifier (typically 3)",
        },
        DtPropSpec {
            name: "#redistributor-regions",
            kind: DtPropKind::U32,
            required: false,
            description: "Number of redistributor MMIO regions",
        },
        DtPropSpec {
            name: "ranges",
            kind: DtPropKind::U32List,
            required: false,
            description:
                "Child address translation ranges (for ITS child node)",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct GicV3Driver;

/// Devicetree-probed ARM GICv3 controller.
pub struct GicV3Dt {
    gic: Arc<GicV3>,
}

impl GicV3Dt {
    /// Returns the underlying [`GicV3`] device instance.
    #[must_use]
    pub fn device(&self) -> &Arc<GicV3> {
        &self.gic
    }
}

/// Maps ARM 3-cell interrupt specifiers `<type intid flags>` to GICv3 INTIDs.
struct GicV3Domain {
    sink: Arc<dyn IrqSink>,
    num_irqs: u32,
    path: String,
}

impl IrqDomain for GicV3Domain {
    fn map(&self, cells: &[u32]) -> Result<IrqLine, DtError> {
        if cells.len() != 3 {
            return Err(DtError::InvalidProperty {
                node: self.path.clone(),
                prop: String::from("interrupts"),
                reason: format!(
                    "expected 3 ARM GIC interrupt cells, found {}",
                    cells.len()
                ),
            });
        }
        let intid = match cells[0] {
            0 => GIC_SPI_BASE.saturating_add(cells[1]),
            1 => GIC_PPI_BASE.saturating_add(cells[1]),
            other => {
                return Err(DtError::InvalidProperty {
                    node: self.path.clone(),
                    prop: String::from("interrupts"),
                    reason: format!("unsupported GIC interrupt type {other}"),
                });
            }
        };
        if intid >= self.num_irqs {
            return Err(DtError::InvalidProperty {
                node: self.path.clone(),
                prop: String::from("interrupts"),
                reason: format!("GIC INTID {intid} out of range"),
            });
        }
        Ok(IrqLine::new(Arc::clone(&self.sink), intid))
    }
}

impl DtDriver for GicV3Driver {
    fn binding(&self) -> &'static DtBinding {
        &GICV3_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (gicd_base, gicd_size) = ctx.mmio_min(0, GICD_SIZE)?;
        let (gicr_base, gicr_size) = ctx.mmio_min(1, GICR_STRIDE)?;
        let num_cpus = ((gicr_size / GICR_STRIDE).clamp(1, 64)) as u32;
        let num_irqs = 256u32;

        let gic = Arc::new(GicV3::new_named(&name, num_cpus, num_irqs));
        gic.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let dist_region = MemoryRegion::io(
            &format!("{name}-gicd"),
            gicd_size,
            Arc::new(GicV3DistMmio(Arc::clone(&gic))),
        );
        gic.register_mmio(dist_region, GPA::new(gicd_base))
            .map_err(|e| bus_error(path.clone(), e))?;
        let redist_region = MemoryRegion::io(
            &format!("{name}-gicr"),
            gicr_size,
            Arc::new(GicV3RedistMmio(Arc::clone(&gic))),
        );
        gic.register_mmio(redist_region, GPA::new(gicr_base))
            .map_err(|e| bus_error(path.clone(), e))?;

        let domain: Arc<dyn IrqDomain> = Arc::new(GicV3Domain {
            sink: Arc::new(GicV3IrqSink::new(Arc::clone(&gic))),
            num_irqs,
            path,
        });
        register_dt_irq_domain(ctx.tree, ctx.node, Arc::downgrade(&domain));
        ctx.register_irq_domain(domain)?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(GicV3Dt { gic }),
        })
    }
}

impl DtDevice for GicV3Dt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        self.gic.attach_dma_space(ctx.dma_address_space());
        let (sysbus, space) = ctx.bus_and_space();
        self.gic
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.gic.reset_runtime();
    }
}

static GICV3_ITS_BINDING: DtBinding = DtBinding {
    compatible: &["arm,gic-v3-its"],
    description: "ARM GICv3 Interrupt Translation Service",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window for ITS control and translation frames",
        },
        DtPropSpec {
            name: "msi-controller",
            kind: DtPropKind::Bool,
            required: false,
            description: "Marks the node as an MSI controller",
        },
        DtPropSpec {
            name: "#msi-cells",
            kind: DtPropKind::U32,
            required: false,
            description: "Cells of an MSI specifier",
        },
        DtPropSpec {
            name: "interrupt-parent",
            kind: DtPropKind::Phandle,
            required: false,
            description: "Parent GICv3 controller phandle",
        },
    ],
    phandle_deps: &["interrupt-parent"],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct GicV3ItsDriver;

struct GicV3ItsMsiTarget {
    its: Arc<GicV3Its>,
    translater_addr: u64,
}

impl PciMsiTarget for GicV3ItsMsiTarget {
    fn deliver_msi(&self, device_id: u32, msi_addr: u64, msi_data: u32) {
        if (msi_addr & !0x3) == self.translater_addr {
            self.its.translate_msi(device_id, msi_data);
        }
    }
}

/// Devicetree-probed ARM GICv3 Interrupt Translation Service.
pub struct GicV3ItsDt {
    its: Arc<GicV3Its>,
    base: u64,
    _msi_target: Arc<dyn PciMsiTarget>,
}

impl GicV3ItsDt {
    /// Returns the underlying [`GicV3Its`] device instance.
    #[must_use]
    pub fn device(&self) -> &Arc<GicV3Its> {
        &self.its
    }

    /// Returns the guest physical base address of the ITS control frame.
    #[must_use]
    pub const fn base(&self) -> u64 {
        self.base
    }

    /// Returns the guest physical address of `GITS_TRANSLATER`.
    #[must_use]
    pub const fn translater_addr(&self) -> u64 {
        self.base + GITS_TRANSLATER_OFFSET
    }
}

fn find_gicv3_for_its(ctx: &DtProbeCtx<'_>) -> Option<Arc<GicV3>> {
    // 1. Check parent / ancestor nodes (standard child-of-GICv3 placement).
    let mut anc = ctx.tree.parent(ctx.node).ok().flatten();
    while let Some(node) = anc {
        if let Ok(gic_dt) = ctx.device_as::<GicV3Dt>(node) {
            return Some(Arc::clone(gic_dt.device()));
        }
        anc = ctx.tree.parent(node).ok().flatten();
    }
    // 2. Check explicit `interrupt-parent` phandle.
    if let Ok(phandle) = ctx.tree.get_u32(ctx.node, "interrupt-parent") {
        if let Some(target) = ctx.tree.node_by_phandle(phandle) {
            if let Ok(gic_dt) = ctx.device_as::<GicV3Dt>(target) {
                return Some(Arc::clone(gic_dt.device()));
            }
        }
    }
    // 3. Fallback to any already-probed sibling `arm,gic-v3` controller.
    for gic_node in ctx.tree.find_compatible("arm,gic-v3") {
        if let Ok(gic_dt) = ctx.device_as::<GicV3Dt>(gic_node) {
            return Some(Arc::clone(gic_dt.device()));
        }
    }
    None
}

impl DtDriver for GicV3ItsDriver {
    fn binding(&self) -> &'static DtBinding {
        &GICV3_ITS_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, GITS_SIZE)?;

        let its = Arc::new(GicV3Its::new_named(&name));
        if let Some(gic) = find_gicv3_for_its(ctx) {
            its.attach_gic(gic);
        }
        its.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(GicV3ItsMmio(Arc::clone(&its))),
        );
        its.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        let msi_target: Arc<dyn PciMsiTarget> = Arc::new(GicV3ItsMsiTarget {
            its: Arc::clone(&its),
            translater_addr: base + GITS_TRANSLATER_OFFSET,
        });
        register_dt_msi_target(ctx.tree, ctx.node, Arc::downgrade(&msi_target));

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(GicV3ItsDt {
                its,
                base,
                _msi_target: msi_target,
            }),
        })
    }
}

impl DtDevice for GicV3ItsDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        self.its.attach_dma_space(ctx.dma_address_space());
        let (sysbus, space) = ctx.bus_and_space();
        self.its
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.its.reset_runtime();
    }
}

static DRIVER: PlicDriver = PlicDriver;
static CLINT_DRIVER: ClintDriver = ClintDriver;
static LIOINTC_DRIVER: LiointcDriver = LiointcDriver;
static APLIC_DRIVER: RiscvAplicDriver = RiscvAplicDriver;
static IMSIC_DRIVER: RiscvImsicDriver = RiscvImsicDriver;
static GICV3_DRIVER: GicV3Driver = GicV3Driver;
static GICV3_ITS_DRIVER: GicV3ItsDriver = GicV3ItsDriver;
static DRIVERS: [&dyn DtDriver; 7] = [
    &DRIVER,
    &CLINT_DRIVER,
    &LIOINTC_DRIVER,
    &APLIC_DRIVER,
    &IMSIC_DRIVER,
    &GICV3_DRIVER,
    &GICV3_ITS_DRIVER,
];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
