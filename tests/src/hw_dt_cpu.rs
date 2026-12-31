//! Tests for the devicetree driver of RISC-V harts.

use std::any::Any;
use std::sync::atomic::Ordering;

use machina_dt::{compile, DeviceTree, DtsInput};
use machina_hw_core::bus::SysBus;
use machina_hw_core::dt::{DriverRegistry, DtBuild, DtError, NoBackends};
use machina_hw_riscv::dt::RiscvHartDt;

const CPUS_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/cpus.dts");
const CPUS_NO_INTC_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/cpus_no_intc.dts");

fn compile_fixture(source: &str) -> DeviceTree {
    let input = DtsInput {
        file: std::path::Path::new(source),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile cpus fixture");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn registry() -> DriverRegistry {
    let mut registry = DriverRegistry::new();
    registry
        .add(machina_hw_riscv::dt::dt_drivers())
        .expect("register hart driver");
    registry
}

fn hart<'a>(build: &'a DtBuild<'_>, index: usize) -> &'a RiscvHartDt {
    let device: &dyn Any = &*build.instances()[index].device;
    device.downcast_ref::<RiscvHartDt>().expect("hart device")
}

#[test]
fn hart_interrupts_reach_their_own_mip_word() {
    let tree = compile_fixture(CPUS_DTS);
    let mut sysbus = SysBus::new("sysbus0");
    let build =
        DtBuild::probe_all(&tree, &registry(), &mut sysbus, &NoBackends)
            .expect("probe");

    assert_eq!(build.instances().len(), 2);
    let (hart0, hart1) = (hart(&build, 0), hart(&build, 1));
    assert_eq!(hart0.hart_id(), 0);
    assert_eq!(hart1.hart_id(), 1);

    for path in [
        "/cpus/cpu@0/interrupt-controller",
        "/cpus/cpu@1/interrupt-controller",
    ] {
        let intc = tree.node_by_path(path).expect("cpu-intc node");
        assert!(build.irq_domains().contains_key(&intc), "{path}");
    }

    let intc1 = tree
        .node_by_path("/cpus/cpu@1/interrupt-controller")
        .expect("hart 1 cpu-intc");
    let line = build.irq_domains()[&intc1].map(&[11]).expect("map MEI");
    line.raise();
    assert_eq!(hart1.mip().load(Ordering::SeqCst), 1 << 11);
    assert_eq!(hart0.mip().load(Ordering::SeqCst), 0);
    line.lower();
    assert_eq!(hart1.mip().load(Ordering::SeqCst), 0);

    let intc0 = tree
        .node_by_path("/cpus/cpu@0/interrupt-controller")
        .expect("hart 0 cpu-intc");
    let line = build.irq_domains()[&intc0].map(&[3]).expect("map MSI");
    line.raise();
    assert_eq!(hart0.mip().load(Ordering::SeqCst), 1 << 3);
    assert_eq!(hart1.mip().load(Ordering::SeqCst), 0);
}

#[test]
fn hart_domain_rejects_malformed_specifiers() {
    let tree = compile_fixture(CPUS_DTS);
    let mut sysbus = SysBus::new("sysbus0");
    let build =
        DtBuild::probe_all(&tree, &registry(), &mut sysbus, &NoBackends)
            .expect("probe");
    let intc = tree
        .node_by_path("/cpus/cpu@0/interrupt-controller")
        .expect("cpu-intc node");
    let domain = &build.irq_domains()[&intc];

    for cells in [&[][..], &[1, 2][..], &[64][..]] {
        let err = domain.map(cells).err().expect("specifier rejected");
        assert!(err.to_string().contains("/cpus/cpu@0/interrupt-controller"));
    }
}

#[test]
fn hart_without_interrupt_controller_fails_probe() {
    let tree = compile_fixture(CPUS_NO_INTC_DTS);
    let mut sysbus = SysBus::new("sysbus0");

    let err = match DtBuild::probe_all(
        &tree,
        &registry(),
        &mut sysbus,
        &NoBackends,
    ) {
        Ok(_) => panic!("hart without cpu-intc must fail"),
        Err(err) => err,
    };
    assert!(matches!(err, DtError::Device { .. }));
    assert!(err.to_string().contains("/cpus/cpu@0"));
}

#[test]
fn hart_exit_request_fires_only_for_target_hart() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    let tree = compile_fixture(CPUS_DTS);
    let mut sysbus = SysBus::new("sysbus0");
    let build =
        DtBuild::probe_all(&tree, &registry(), &mut sysbus, &NoBackends)
            .expect("probe");
    let (hart0, hart1) = (hart(&build, 0), hart(&build, 1));

    let exits0 = Arc::new(AtomicUsize::new(0));
    let exits1 = Arc::new(AtomicUsize::new(0));
    let e0 = Arc::clone(&exits0);
    hart0.set_exit_request(Some(Arc::new(move || {
        e0.fetch_add(1, Ordering::AcqRel);
    })));
    let e1 = Arc::clone(&exits1);
    hart1.set_exit_request(Some(Arc::new(move || {
        e1.fetch_add(1, Ordering::AcqRel);
    })));

    let intc1 = tree
        .node_by_path("/cpus/cpu@1/interrupt-controller")
        .expect("hart 1 cpu-intc");
    let line = build.irq_domains()[&intc1].map(&[11]).expect("map MEI");
    line.raise();
    assert_eq!(exits1.load(Ordering::Acquire), 1);
    assert_eq!(exits0.load(Ordering::Acquire), 0);
    assert!(hart1.wfi_waker().wait());
    hart0.wfi_waker().stop();
    assert!(!hart0.wfi_waker().wait());

    line.lower();
    assert_eq!(exits1.load(Ordering::Acquire), 1);

    hart1.set_exit_request(None);
    line.raise();
    assert_eq!(exits1.load(Ordering::Acquire), 1);
}
