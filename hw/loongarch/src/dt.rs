//! Devicetree drivers for LoongArch CPUs and their interrupt wiring.

use std::sync::{Arc, Mutex};

use machina_guest_loongarch::loongarch::cpu::LoongArchCpu;
use machina_hw_core::dt::{
    DtBinding, DtDevice, DtDriver, DtError, DtInstance, DtProbeCtx, DtPropKind,
    DtPropSpec,
};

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

static CPU_DRIVER: LoongArchCpuDriver = LoongArchCpuDriver;
static DRIVERS: [&dyn DtDriver; 1] = [&CPU_DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
