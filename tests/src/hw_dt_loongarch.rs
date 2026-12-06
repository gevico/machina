//! Tests for the devicetree drivers of LoongArch CPUs and their
//! interrupt controller.

use std::any::Any;
use std::sync::{Arc, Mutex};

use machina_dt::{compile, DeviceTree, DtsInput};
use machina_guest_loongarch::loongarch::cpu::LoongArchCpu;
use machina_guest_loongarch::loongarch::csr::{
    CRMD_DA, CRMD_IE, CSR_CPUID, CSR_CRMD, CSR_ECFG,
};
use machina_hw_core::bus::SysBus;
use machina_hw_core::dt::{
    DriverRegistry, DtBuild, DtDevice, DtError, NoBackends,
};
use machina_hw_loongarch::dt::{LoongArchCpuDt, LoongArchCpuIcDt};
use machina_hw_loongarch::interrupt::{
    LoongArchInterruptCascade, LOONGARCH_DEVICE_HWI,
};

const HWI1: u64 = 1 << 3;

const CPU_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/loongarch_cpu.dts");
const CPUIC_MISSING_DTS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/dt/loongarch_cpuic_missing.dts"
);
const CPUIC_NOCPU_DTS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/dt/loongarch_cpuic_nocpu.dts"
);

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

fn probe<'t>(tree: &'t DeviceTree) -> Result<DtBuild<'t>, DtError> {
    let mut sysbus = SysBus::new("sysbus0");
    DtBuild::probe_all(tree, &registry(), &mut sysbus, &NoBackends)
}

/// Returns the device probed for `path` as its concrete type.
fn device_at<T: DtDevice>(
    build: &DtBuild<'_>,
    tree: &DeviceTree,
    path: &str,
) -> Arc<T> {
    let node = tree.node_by_path(path).expect("node");
    let instance = build
        .instances()
        .iter()
        .find(|instance| instance.node == node)
        .unwrap_or_else(|| panic!("no instance for {path}"));
    let any: Arc<dyn Any + Send + Sync> = instance.device.clone();
    any.downcast::<T>()
        .unwrap_or_else(|_| panic!("{path} has another device type"))
}

/// Lets the CPU take hardware interrupt 1.
fn enable_hwi1(cpu: &Arc<Mutex<LoongArchCpu>>) {
    let mut cpu = cpu.lock().unwrap();
    cpu.csr_write(CSR_CRMD, CRMD_DA | CRMD_IE);
    cpu.csr_write(CSR_ECFG, HWI1);
}

fn pending(cpu: &Arc<Mutex<LoongArchCpu>>) -> Option<u32> {
    cpu.lock().unwrap().pending_interrupt_line()
}

#[test]
fn both_cpu_compatibles_probe_with_their_core_id() {
    let tree = compile_fixture(CPU_DTS);
    let build = probe(&tree).expect("probe");

    // Two enabled CPUs and the controller; the disabled CPU has none.
    assert_eq!(build.instances().len(), 3);
    for (path, id) in [("/cpus/cpu@0", 0u32), ("/cpus/cpu@1", 1)] {
        let cpu: Arc<LoongArchCpuDt> = device_at(&build, &tree, path);
        assert_eq!(cpu.cpu_id(), id);
        let cpuid = cpu.cpu().lock().unwrap().csr_read(CSR_CPUID);
        assert_eq!(cpuid, u64::from(id));
    }
}

#[test]
fn cpu_interrupt_controller_registers_one_domain_for_its_node() {
    let tree = compile_fixture(CPU_DTS);
    let build = probe(&tree).expect("probe");

    let cpuic = tree.node_by_path("/cpuic").expect("cpuic node");
    assert_eq!(build.irq_domains().len(), 1);
    assert!(build.irq_domains().contains_key(&cpuic));

    let device: Arc<LoongArchCpuIcDt> = device_at(&build, &tree, "/cpuic");
    assert_eq!(device.cpu_ids(), [0, 1]);
}

#[test]
fn domain_line_reaches_a_hardware_pin_of_the_boot_cpu() {
    let tree = compile_fixture(CPU_DTS);
    let build = probe(&tree).expect("probe");
    let cpu0: Arc<LoongArchCpuDt> = device_at(&build, &tree, "/cpus/cpu@0");
    let cpu1: Arc<LoongArchCpuDt> = device_at(&build, &tree, "/cpus/cpu@1");
    enable_hwi1(&cpu0.cpu());
    enable_hwi1(&cpu1.cpu());

    let cpuic = tree.node_by_path("/cpuic").expect("cpuic node");
    let domain = &build.irq_domains()[&cpuic];
    let line = domain.map(&[1]).expect("map hwi 1");
    assert_eq!(line.irq_num(), 1);

    line.raise();
    assert_eq!(pending(&cpu0.cpu()), Some(3));
    assert_eq!(pending(&cpu1.cpu()), None);
    line.lower();
    assert_eq!(pending(&cpu0.cpu()), None);

    for cells in [&[][..], &[1, 2][..], &[8][..]] {
        match domain.map(cells) {
            Err(DtError::InvalidProperty { node, prop, .. }) => {
                assert_eq!(node, "/cpuic");
                assert_eq!(prop, "interrupts");
            }
            other => {
                panic!("unexpected result for {cells:?}: {:?}", other.err())
            }
        }
    }
}

#[test]
fn eiointc_hardware_line_reaches_the_cpu_the_cascade_selects() {
    let tree = compile_fixture(CPU_DTS);
    let build = probe(&tree).expect("probe");
    let cpu0: Arc<LoongArchCpuDt> = device_at(&build, &tree, "/cpus/cpu@0");
    let cpu1: Arc<LoongArchCpuDt> = device_at(&build, &tree, "/cpus/cpu@1");
    enable_hwi1(&cpu0.cpu());
    enable_hwi1(&cpu1.cpu());

    let cpuic: Arc<LoongArchCpuIcDt> = device_at(&build, &tree, "/cpuic");
    let cascade = LoongArchInterruptCascade::new("dt-cascade", 2);
    cpuic.connect_cascade(&cascade, LOONGARCH_DEVICE_HWI);

    // The EIOINTC, not the tree, picks the core: route one source to each.
    cascade.route_eio_irq_to_cpu_hwi(5, 1, LOONGARCH_DEVICE_HWI);
    cascade.route_eio_irq_to_cpu_hwi(6, 0, LOONGARCH_DEVICE_HWI);
    let eiointc = cascade.eiointc();

    eiointc.set_irq(5, true);
    assert_eq!(pending(&cpu0.cpu()), None);
    assert_eq!(pending(&cpu1.cpu()), Some(3));
    cascade.ack_eiointc(1, 5);
    eiointc.set_irq(5, false);
    assert_eq!(pending(&cpu1.cpu()), None);

    eiointc.set_irq(6, true);
    assert_eq!(pending(&cpu0.cpu()), Some(3));
    assert_eq!(pending(&cpu1.cpu()), None);
}

#[test]
fn cpu_list_naming_an_unresolved_phandle_is_rejected() {
    let tree = compile_fixture(CPUIC_MISSING_DTS);
    match probe(&tree) {
        Err(DtError::InvalidProperty { node, prop, reason }) => {
            assert_eq!(node, "/cpuic");
            assert_eq!(prop, "cpus");
            assert!(reason.contains("0x99"), "{reason}");
        }
        other => panic!("unexpected result: {:?}", other.err()),
    }
}

#[test]
fn cpu_list_naming_a_node_without_a_cpu_is_rejected() {
    let tree = compile_fixture(CPUIC_NOCPU_DTS);
    match probe(&tree) {
        Err(DtError::Device { node, reason }) => {
            assert_eq!(node, "/cpuic");
            assert!(reason.contains("/scratch"), "{reason}");
        }
        other => panic!("unexpected result: {:?}", other.err()),
    }
}
