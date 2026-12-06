//! Devicetree driver for RISC-V harts.

use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use machina_core::wfi::WfiWaker;
use machina_hw_core::dt::{
    DtBinding, DtDevice, DtDriver, DtError, DtInstance, DtProbeCtx, DtPropKind,
    DtPropSpec, IrqDomain,
};
use machina_hw_core::irq::{IrqLine, IrqSink};

use crate::ref_machine::RiscvCpuIrqSink;

static BINDING: DtBinding = DtBinding {
    compatible: &["riscv"],
    description: "RISC-V hart",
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
            description: "Hart id",
        },
        DtPropSpec {
            name: "riscv,isa",
            kind: DtPropKind::Str,
            required: false,
            description: "ISA string of the hart",
        },
        DtPropSpec {
            name: "mmu-type",
            kind: DtPropKind::Str,
            required: false,
            description: "Address translation mode of the hart",
        },
        DtPropSpec {
            name: "status",
            kind: DtPropKind::Str,
            required: false,
            description: "Operational status of the hart",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
};

struct RiscvHartDriver;

/// A hart instantiated from a devicetree `cpu` node.
pub struct RiscvHartDt {
    hart_id: u32,
    mip: Arc<AtomicU64>,
    wfi_waker: Arc<WfiWaker>,
}

impl RiscvHartDt {
    /// Returns the hart id read from the `reg` property.
    #[must_use]
    pub fn hart_id(&self) -> u32 {
        self.hart_id
    }

    /// Returns the mip word shared with the executing CPU.
    #[must_use]
    pub fn mip(&self) -> &Arc<AtomicU64> {
        &self.mip
    }

    /// Returns the waker of a CPU halted in WFI.
    #[must_use]
    pub fn wfi_waker(&self) -> &Arc<WfiWaker> {
        &self.wfi_waker
    }
}

impl DtDevice for RiscvHartDt {}

/// Maps a one-cell `interrupts` specifier to a bit of the hart mip word.
struct HartIntcDomain {
    sink: Arc<dyn IrqSink>,
    path: String,
}

impl IrqDomain for HartIntcDomain {
    fn map(&self, cells: &[u32]) -> Result<IrqLine, DtError> {
        let [irq] = cells else {
            return Err(DtError::InvalidProperty {
                node: self.path.clone(),
                prop: String::from("interrupts"),
                reason: format!(
                    "expected 1 interrupt cell, found {}",
                    cells.len()
                ),
            });
        };
        if *irq >= u64::BITS {
            return Err(DtError::InvalidProperty {
                node: self.path.clone(),
                prop: String::from("interrupts"),
                reason: format!("interrupt {irq} is out of range"),
            });
        }
        Ok(IrqLine::new(Arc::clone(&self.sink), *irq))
    }
}

impl DtDriver for RiscvHartDriver {
    fn binding(&self) -> &'static DtBinding {
        &BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let device_type = ctx.str("device_type")?;
        if device_type != "cpu" {
            return Err(DtError::InvalidProperty {
                node: path,
                prop: String::from("device_type"),
                reason: format!("expected \"cpu\", found \"{device_type}\""),
            });
        }
        let hart_id = ctx.u32("reg")?;

        let intc = ctx
            .tree
            .children(ctx.node)?
            .iter()
            .copied()
            .find(|child| {
                ctx.tree.property(*child, "interrupt-controller").is_ok()
            })
            .ok_or_else(|| DtError::Device {
                node: path.clone(),
                reason: String::from("hart has no interrupt-controller child"),
            })?;

        let mip = Arc::new(AtomicU64::new(0));
        let wfi_waker = Arc::new(WfiWaker::new());
        let sink: Arc<dyn IrqSink> = Arc::new(RiscvCpuIrqSink::new(
            Arc::clone(&mip),
            Arc::clone(&wfi_waker),
        ));
        let intc_path = ctx.tree.path(intc)?.to_string();
        ctx.register_irq_domain_for(
            intc,
            Arc::new(HartIntcDomain {
                sink,
                path: intc_path,
            }),
        )?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(RiscvHartDt {
                hart_id,
                mip,
                wfi_waker,
            }),
        })
    }
}

static DRIVER: RiscvHartDriver = RiscvHartDriver;
static DRIVERS: [&dyn DtDriver; 1] = [&DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
