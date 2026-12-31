//! Devicetree drivers for RISC-V harts and platform devices.

use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use machina_core::address::GPA;
use machina_core::mobject::MObjectInfo;
use machina_core::wfi::WfiWaker;
use machina_guest_riscv::riscv::cpu_model::RiscvCpuModel;
use machina_hw_core::dt::{
    CpuResetSlot, DtBinding, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec, IrqDomain,
    PowerRequest,
};
use machina_hw_core::irq::{IrqLine, IrqSink};
use machina_memory::region::MemoryRegion;

use crate::dt_k230;
pub use crate::dt_k230::{K230GzipDmaDt, K230KpuDt, K230PufsDt};
use crate::irq::{CpuExitRequest, RiscvCpuIrqSink};
use crate::sifive_test::{ShutdownReason, SifiveTest};

static BINDING: DtBinding = DtBinding {
    compatible: &["riscv", "thead,c908"],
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
        DtPropSpec {
            name: "machina,start-powered-off",
            kind: DtPropKind::Bool,
            required: false,
            description: "Keep this hart powered off until released",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct RiscvHartDriver;

/// A hart instantiated from a devicetree `cpu` node.
pub struct RiscvHartDt {
    /// Name of the node the hart was instantiated from.
    name: String,
    hart_id: u32,
    model: RiscvCpuModel,
    mip: Arc<AtomicU64>,
    wfi_waker: Arc<WfiWaker>,
    irq_sink: Arc<RiscvCpuIrqSink>,
    reset_slot: Arc<CpuResetSlot>,
}

impl RiscvHartDt {
    /// Returns the hart id read from the `reg` property.
    #[must_use]
    pub fn hart_id(&self) -> u32 {
        self.hart_id
    }

    /// Returns the CPU model selected from the node's `compatible` list.
    #[must_use]
    pub fn model(&self) -> RiscvCpuModel {
        self.model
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

    /// Returns the CPU IRQ sink wired to this hart's cpu-intc.
    #[must_use]
    pub fn irq_sink(&self) -> &Arc<RiscvCpuIrqSink> {
        &self.irq_sink
    }

    /// Attaches or clears the exec-loop exit-request callback
    /// invoked when an interrupt is raised on this hart.
    pub fn set_exit_request(&self, exit_request: Option<CpuExitRequest>) {
        self.irq_sink.set_exit_request(exit_request);
    }

    /// Returns the cross-cluster CPU reset/power control slot for this hart.
    #[must_use]
    pub fn reset_slot(&self) -> &Arc<CpuResetSlot> {
        &self.reset_slot
    }
}

impl DtDevice for RiscvHartDt {
    fn object_info(&self) -> Option<MObjectInfo> {
        Some(MObjectInfo {
            local_id: self.name.clone(),
            object_path: None,
            parent_path: None,
            child_paths: Vec::new(),
        })
    }

    fn cpu_reset_slot(&self) -> Option<Arc<CpuResetSlot>> {
        Some(Arc::clone(&self.reset_slot))
    }

    fn reset(&self) {
        self.mip.store(0, std::sync::atomic::Ordering::SeqCst);
        self.wfi_waker.reset();
    }
}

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
        let name = ctx.tree.name(ctx.node)?.to_string();
        let model = if let Ok(model_name) =
            ctx.tree.get_str(ctx.node, "machina,cpu-model")
        {
            RiscvCpuModel::from_name(model_name).ok_or_else(|| {
                DtError::InvalidProperty {
                    node: path.clone(),
                    prop: String::from("machina,cpu-model"),
                    reason: format!(
                        "unknown RISC-V CPU model \"{model_name}\""
                    ),
                }
            })?
        } else if ctx
            .tree
            .compatible(ctx.node)
            .iter()
            .any(|c| c == "thead,c908")
        {
            RiscvCpuModel::TheadC908
        } else if ctx
            .tree
            .compatible(ctx.node)
            .iter()
            .any(|c| c == "riscv,rva23")
        {
            RiscvCpuModel::Rva23
        } else if ctx
            .tree
            .compatible(ctx.node)
            .iter()
            .any(|c| c == "machina,max-rv64")
        {
            RiscvCpuModel::MaxRv64
        } else {
            RiscvCpuModel::GenericRv64
        };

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
        let irq_sink = Arc::new(RiscvCpuIrqSink::new(
            Arc::clone(&mip),
            Arc::clone(&wfi_waker),
        ));
        let sink: Arc<dyn IrqSink> = Arc::clone(&irq_sink) as Arc<dyn IrqSink>;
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
                name,
                hart_id,
                model,
                mip,
                wfi_waker,
                irq_sink,
                reset_slot: Arc::new(CpuResetSlot::new()),
            }),
        })
    }
}

static SIFIVE_TEST_BINDING: DtBinding = DtBinding {
    compatible: &["sifive,test0", "sifive,test1"],
    description: "SiFive test finisher",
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
const REG_BLOCK_LEN: u64 = 4;

struct SifiveTestDriver;

/// A SiFive test finisher instantiated from a devicetree node.
struct SifiveTestDt {
    device: Arc<SifiveTest>,
}

impl DtDriver for SifiveTestDriver {
    fn binding(&self) -> &'static DtBinding {
        &SIFIVE_TEST_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, REG_BLOCK_LEN)?;
        let bus_error = |err: &dyn std::fmt::Display| DtError::Bus {
            node: path.clone(),
            reason: err.to_string(),
        };

        let power = ctx.power()?;
        let device = Arc::new(SifiveTest::new_named(&name));
        device.set_shutdown_handler(Box::new(move |reason| {
            power(match reason {
                ShutdownReason::Pass => PowerRequest::Shutdown,
                ShutdownReason::Reset => PowerRequest::Reset,
                ShutdownReason::Fail(code) => PowerRequest::Fail(code),
            });
        }));
        device
            .attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(&e))?;
        let region = MemoryRegion::io(&name, size, Arc::clone(&device) as _);
        device
            .register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(&e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(SifiveTestDt { device }),
        })
    }
}

impl DtDevice for SifiveTestDt {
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

    fn reset(&self) {
        self.device.reset_runtime();
    }
}

static DRIVER: RiscvHartDriver = RiscvHartDriver;
static SIFIVE_TEST_DRIVER: SifiveTestDriver = SifiveTestDriver;
static DRIVERS: [&dyn DtDriver; 5] = [
    &DRIVER,
    &SIFIVE_TEST_DRIVER,
    &dt_k230::KPU_DRIVER,
    &dt_k230::GZIP_DMA_DRIVER,
    &dt_k230::PUFS_DRIVER,
];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
