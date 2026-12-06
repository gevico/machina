//! Tests for the devicetree drivers of LoongArch CPUs.

use std::any::Any;

use machina_dt::{compile, DeviceTree, DtsInput};
use machina_guest_loongarch::loongarch::csr::CSR_CPUID;
use machina_hw_core::bus::SysBus;
use machina_hw_core::dt::{DriverRegistry, DtBuild, NoBackends};
use machina_hw_loongarch::dt::LoongArchCpuDt;

const CPU_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/loongarch_cpu.dts");

fn compile_fixture(source: &str) -> DeviceTree {
    let input = DtsInput {
        file: std::path::Path::new(source),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile loongarch fixture");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn registry() -> DriverRegistry {
    let mut registry = DriverRegistry::new();
    registry
        .add(machina_hw_loongarch::dt::dt_drivers())
        .expect("register loongarch drivers");
    registry
}

fn cpu_dt<'a>(build: &'a DtBuild<'_>, index: usize) -> &'a LoongArchCpuDt {
    let device: &dyn Any = &*build.instances()[index].device;
    device.downcast_ref::<LoongArchCpuDt>().expect("cpu device")
}

#[test]
fn both_cpu_compatibles_probe_with_their_core_id() {
    let tree = compile_fixture(CPU_DTS);
    let mut sysbus = SysBus::new("sysbus0");
    let build =
        DtBuild::probe_all(&tree, &registry(), &mut sysbus, &NoBackends)
            .expect("probe");

    assert_eq!(build.instances().len(), 2);
    for (index, id) in [0u32, 1].into_iter().enumerate() {
        let cpu = cpu_dt(&build, index);
        assert_eq!(cpu.cpu_id(), id);
        let cpuid = cpu.cpu().lock().unwrap().csr_read(CSR_CPUID);
        assert_eq!(cpuid, u64::from(id));
    }
}
