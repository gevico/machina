//! Devicetree drivers for ARMv8/AArch64 CPUs and PSCI nodes.

use std::sync::{Arc, Mutex};

use machina_guest_aarch64::aarch64::cpu::{
    Aarch64Cpu, Aarch64CpuInterruptState,
};
use machina_hw_core::dt::{
    CpuResetSlot, DtBinding, DtDevice, DtDriver, DtError, DtInstance,
    DtProbeCtx, DtPropKind, DtPropSpec,
};

static CPU_BINDING: DtBinding = DtBinding {
    compatible: &[
        "arm,armv8",
        "arm,cortex-a53",
        "arm,cortex-a57",
        "arm,cortex-a72",
        "arm,neoverse-n1",
    ],
    description: "ARMv8-A AArch64 processor core",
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
            description: "Core affinity ID reported through MPIDR_EL1",
        },
        DtPropSpec {
            name: "enable-method",
            kind: DtPropKind::Str,
            required: false,
            description: "Secondary CPU bring-up method (for example \"psci\")",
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
            description: "Keep this core powered off until released via PSCI",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static PSCI_BINDING: DtBinding = DtBinding {
    compatible: &["arm,psci-0.2", "arm,psci-1.0"],
    description: "ARM Power State Coordination Interface firmware node",
    properties: &[DtPropSpec {
        name: "method",
        kind: DtPropKind::Str,
        required: false,
        description: "Conduit instruction (\"hvc\" or \"smc\")",
    }],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

/// AArch64 CPU instantiated from a devicetree `cpu` node.
pub struct ArmCpuDt {
    cpu_id: u32,
    cpu: Arc<Mutex<Aarch64Cpu>>,
    interrupts: Arc<Aarch64CpuInterruptState>,
    reset_slot: Arc<CpuResetSlot>,
}

impl ArmCpuDt {
    /// Core affinity ID from the `reg` property.
    #[must_use]
    pub fn cpu_id(&self) -> u32 {
        self.cpu_id
    }

    /// Underlying AArch64 architectural state.
    #[must_use]
    pub fn cpu(&self) -> Arc<Mutex<Aarch64Cpu>> {
        Arc::clone(&self.cpu)
    }

    /// Async interrupt state shared with the live vCPU loop.
    #[must_use]
    pub fn interrupt_state(&self) -> &Arc<Aarch64CpuInterruptState> {
        &self.interrupts
    }

    /// Cross-cluster reset/power control slot.
    #[must_use]
    pub fn reset_slot(&self) -> &Arc<CpuResetSlot> {
        &self.reset_slot
    }
}

impl DtDevice for ArmCpuDt {
    fn cpu_reset_slot(&self) -> Option<Arc<CpuResetSlot>> {
        Some(Arc::clone(&self.reset_slot))
    }
}

struct ArmCpuDriver;

impl DtDriver for ArmCpuDriver {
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
        let mut cpu = Aarch64Cpu::new();
        cpu.set_cpu_id(cpu_id);
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(ArmCpuDt {
                cpu_id,
                cpu: Arc::new(Mutex::new(cpu)),
                interrupts: Arc::new(Aarch64CpuInterruptState::new()),
                reset_slot: Arc::new(CpuResetSlot::new()),
            }),
        })
    }
}

/// Marker instance for a devicetree `arm,psci-0.2` / `arm,psci-1.0` node.
pub struct ArmPsciDt {
    method: String,
}

impl ArmPsciDt {
    /// PSCI conduit method (`"hvc"` or `"smc"`).
    #[must_use]
    pub fn method(&self) -> &str {
        &self.method
    }
}

impl DtDevice for ArmPsciDt {}

struct ArmPsciDriver;

impl DtDriver for ArmPsciDriver {
    fn binding(&self) -> &'static DtBinding {
        &PSCI_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let method = ctx
            .tree
            .get_str(ctx.node, "method")
            .unwrap_or("hvc")
            .to_owned();
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(ArmPsciDt { method }),
        })
    }
}

static ARM_CPU_DRIVER: ArmCpuDriver = ArmCpuDriver;
static ARM_PSCI_DRIVER: ArmPsciDriver = ArmPsciDriver;
static DRIVERS: [&dyn DtDriver; 2] = [&ARM_CPU_DRIVER, &ARM_PSCI_DRIVER];

/// Returns all devicetree drivers provided by `machina-hw-arm`.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
