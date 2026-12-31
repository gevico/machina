//! Tests for the devicetree driver of the CLINT.

use std::any::Any;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use machina_core::address::GPA;
use machina_dt::{compile, DeviceTree, DtsInput, PropValue};
use machina_hw_core::bus::SysBus;
use machina_hw_core::dt::{DriverRegistry, DtBuild, DtError, NoBackends};
use machina_hw_riscv::dt::RiscvHartDt;
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MemoryRegion;

const CLINT_CPU_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/clint_cpu.dts");
const CLINT_ODD_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/clint_odd.dts");

// Fixture address 0x2000000 translated through the soc ranges.
const CLINT_BASE: u64 = 0x1200_0000;
// Register offsets of the ACLINT device model.
const MSIP_BASE: u64 = 0x0000;
const MTIMECMP_BASE: u64 = 0x4000;
const MTIME_OFFSET: u64 = 0xBFF8;
const MIP_MSIP: u64 = 1 << 3;
const MIP_MTIP: u64 = 1 << 7;

fn compile_fixture(source: &str) -> DeviceTree {
    let input = DtsInput {
        file: std::path::Path::new(source),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile clint fixture");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn registry() -> DriverRegistry {
    let mut registry = DriverRegistry::new();
    registry
        .add(machina_hw_intc::dt::dt_drivers())
        .expect("register intc drivers");
    registry
        .add(machina_hw_riscv::dt::dt_drivers())
        .expect("register hart driver");
    registry
}

fn hart_mip(build: &DtBuild<'_>, hart_id: u32) -> Arc<AtomicU64> {
    build
        .instances()
        .iter()
        .find_map(|instance| {
            let device: &dyn Any = &*instance.device;
            device
                .downcast_ref::<RiscvHartDt>()
                .filter(|hart| hart.hart_id() == hart_id)
                .map(|hart| Arc::clone(hart.mip()))
        })
        .expect("hart device")
}

#[test]
fn clint_drives_software_and_timer_bits_of_each_hart() {
    let tree = compile_fixture(CLINT_CPU_DTS);
    let registry = registry();
    let mut sysbus = SysBus::new("sysbus0");
    let build = DtBuild::probe_all(&tree, &registry, &mut sysbus, &NoBackends)
        .expect("probe");
    build.connect_all(&mut sysbus).expect("connect");
    let root = MemoryRegion::container("root", 0x1_0000_0000);
    let mut aspace = AddressSpace::new(root);
    build
        .post_build_all(&mut sysbus, &mut aspace)
        .expect("post-build");
    let (mip0, mip1) = (hart_mip(&build, 0), hart_mip(&build, 1));
    assert_eq!(mip0.load(Ordering::SeqCst), 0);
    assert_eq!(mip1.load(Ordering::SeqCst), 0);

    // MSIP of hart 0 raises the software interrupt of hart 0 only.
    let msip0 = GPA::new(CLINT_BASE + MSIP_BASE);
    aspace.write(msip0, 4, 1);
    assert_eq!(mip0.load(Ordering::SeqCst), MIP_MSIP);
    assert_eq!(mip1.load(Ordering::SeqCst), 0);
    aspace.write(msip0, 4, 0);
    assert_eq!(mip0.load(Ordering::SeqCst), 0);

    // A compare value in the past raises the timer of hart 1 only.
    let mtime = aspace.read(GPA::new(CLINT_BASE + MTIME_OFFSET), 8);
    let cmp1 = GPA::new(CLINT_BASE + MTIMECMP_BASE + 8);
    aspace.write(cmp1, 8, mtime.saturating_sub(1));
    assert_eq!(mip1.load(Ordering::SeqCst), MIP_MTIP);
    assert_eq!(mip0.load(Ordering::SeqCst), 0);
}

#[test]
fn clint_pair_of_a_disabled_hart_gets_an_empty_sink() {
    let mut tree = compile_fixture(CLINT_CPU_DTS);
    let hart0 = tree.node_by_path("/cpus/cpu@0").expect("hart 0 node");
    tree.set_prop(hart0, "status", PropValue::Str(String::from("disabled")))
        .expect("disable hart 0");
    let mut sysbus = SysBus::new("sysbus0");
    let build =
        DtBuild::probe_all(&tree, &registry(), &mut sysbus, &NoBackends)
            .expect("probe");
    build
        .connect_all(&mut sysbus)
        .expect("a disabled hart must not fail the build");
    let mut aspace =
        AddressSpace::new(MemoryRegion::container("root", 0x1_0000_0000));
    build
        .post_build_all(&mut sysbus, &mut aspace)
        .expect("post-build");
    let mip1 = hart_mip(&build, 1);

    // The software and timer outputs of hart 0 reach nothing, and must
    // not disturb hart 1.
    aspace.write(GPA::new(CLINT_BASE + MSIP_BASE), 4, 1);
    let mtime = aspace.read(GPA::new(CLINT_BASE + MTIME_OFFSET), 8);
    aspace.write(
        GPA::new(CLINT_BASE + MTIMECMP_BASE),
        8,
        mtime.saturating_sub(1),
    );
    assert_eq!(mip1.load(Ordering::SeqCst), 0);

    // Hart 1 keeps its position, the second pair of the node.
    aspace.write(GPA::new(CLINT_BASE + MSIP_BASE + 4), 4, 1);
    assert_eq!(mip1.load(Ordering::SeqCst), MIP_MSIP);
    aspace.write(GPA::new(CLINT_BASE + MSIP_BASE + 4), 4, 0);
    aspace.write(
        GPA::new(CLINT_BASE + MTIMECMP_BASE + 8),
        8,
        mtime.saturating_sub(1),
    );
    assert_eq!(mip1.load(Ordering::SeqCst), MIP_MTIP);
}

#[test]
fn clint_with_odd_entry_count_names_the_node() {
    let tree = compile_fixture(CLINT_ODD_DTS);
    let mut sysbus = SysBus::new("sysbus0");

    let err = match DtBuild::probe_all(
        &tree,
        &registry(),
        &mut sysbus,
        &NoBackends,
    ) {
        Ok(_) => panic!("odd interrupts-extended must be rejected"),
        Err(err) => err,
    };
    assert!(matches!(
        err,
        DtError::InvalidProperty { ref prop, .. }
            if prop == "interrupts-extended"
    ));
    assert!(err.to_string().contains("/soc/clint@2000000"), "{err}");
}
