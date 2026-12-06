//! Tests for the devicetree driver of the PLIC.

use std::any::Any;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use machina_core::address::GPA;
use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_dt::PropValue;
use machina_hw_core::bus::{SysBus, SysBusMapping};
use machina_hw_core::dt::{DriverRegistry, DtBuild, DtError, NoBackends};
use machina_hw_riscv::dt::RiscvHartDt;
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MemoryRegion;

const PLIC_UART_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/plic_uart.dts");

const PLIC_BASE: u64 = 0x1000_c000;
const UART_BASE: u64 = 0x1000_1000;
const PLIC_PENDING: u64 = 0x1000;
const UART_IER: u64 = 1;
const IER_THR_EMPTY: u64 = 1 << 1;

fn compile_fixture(source: &str) -> DeviceTree {
    let input = DtsInput {
        file: std::path::Path::new(source),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile plic fixture");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn registry() -> DriverRegistry {
    let mut registry = DriverRegistry::new();
    registry
        .add(machina_hw_intc::dt::dt_drivers())
        .expect("register plic driver");
    registry
        .add(machina_hw_char::dt::dt_drivers())
        .expect("register uart driver");
    registry
}

#[test]
fn uart_interrupt_reaches_plic_source() {
    let tree = compile_fixture(PLIC_UART_DTS);
    let registry = registry();
    let mut sysbus = SysBus::new("sysbus0");

    let build = DtBuild::probe_all(&tree, &registry, &mut sysbus, &NoBackends)
        .expect("probe");
    // The PLIC is probed before the UART that names it as parent.
    let names: Vec<String> = build
        .instances()
        .iter()
        .map(|i| tree.name(i.node).expect("node name").to_string())
        .collect();
    assert_eq!(names, ["interrupt-controller@c000", "serial@1000"]);

    build.connect_all(&mut sysbus).expect("connect");
    let root = MemoryRegion::container("root", 0x1_0000_0000);
    let mut aspace = AddressSpace::new(root);
    build
        .post_build_all(&mut sysbus, &mut aspace)
        .expect("post-build");

    assert_eq!(
        sysbus.mappings(),
        vec![
            SysBusMapping {
                owner: String::from("interrupt-controller@c000"),
                name: String::from("interrupt-controller@c000"),
                base: GPA::new(PLIC_BASE),
                size: 0x4000,
            },
            SysBusMapping {
                owner: String::from("serial@1000"),
                name: String::from("serial@1000"),
                base: GPA::new(UART_BASE),
                size: 0x100,
            },
        ]
    );

    let pending = GPA::new(PLIC_BASE + PLIC_PENDING);
    assert_eq!(aspace.read(pending, 4), 0);
    // Enabling the THR-empty interrupt raises the UART line.
    aspace.write(GPA::new(UART_BASE + UART_IER), 1, IER_THR_EMPTY);
    assert_eq!(aspace.read(pending, 4), 1 << 10);
}

#[test]
fn plic_rejects_source_count_outside_the_specification() {
    for ndev in [0u32, 1024, u32::MAX] {
        let mut tree = compile_fixture(PLIC_UART_DTS);
        let plic = tree
            .node_by_path("/soc/interrupt-controller@c000")
            .expect("plic node");
        tree.set_prop(plic, "riscv,ndev", PropValue::U32(ndev))
            .expect("set riscv,ndev");
        let mut sysbus = SysBus::new("sysbus0");

        let err = match DtBuild::probe_all(
            &tree,
            &registry(),
            &mut sysbus,
            &NoBackends,
        ) {
            Ok(_) => panic!("ndev {ndev} must be rejected"),
            Err(err) => err,
        };
        assert!(matches!(
            err,
            DtError::InvalidProperty { ref prop, .. } if prop == "riscv,ndev"
        ));
        assert!(err.to_string().contains("/soc/interrupt-controller@c000"));
    }
}

#[test]
fn plic_rejects_interrupt_source_outside_its_range() {
    let mut tree = compile_fixture(PLIC_UART_DTS);
    let uart = tree.node_by_path("/soc/serial@1000").expect("uart node");
    // The PLIC of the fixture has 31 sources, numbered 1 to 31.
    tree.set_prop(uart, "interrupts", PropValue::U32List(vec![32]))
        .expect("set interrupts");
    let mut sysbus = SysBus::new("sysbus0");

    let build =
        DtBuild::probe_all(&tree, &registry(), &mut sysbus, &NoBackends)
            .expect("probe does not map interrupts");
    let err = build
        .connect_all(&mut sysbus)
        .expect_err("source 32 must be rejected");
    assert!(matches!(err, DtError::InvalidProperty { .. }));
    assert!(err.to_string().contains("/soc/interrupt-controller@c000"));
}

const PLIC_CPU_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/plic_cpu.dts");
const PLIC_CPU_BASE: u64 = 0x1040_0000;
const PLIC_PRIORITY: u64 = 0x0;
const PLIC_ENABLE: u64 = 0x2000;
const PLIC_CONTEXT: u64 = 0x20_0000;
const MIP_MEIP: u64 = 1 << 11;

fn cpu_registry() -> DriverRegistry {
    let mut registry = registry();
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
fn uart_interrupt_reaches_hart_through_plic_context() {
    let tree = compile_fixture(PLIC_CPU_DTS);
    let registry = cpu_registry();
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

    // Context 0 is hart 0 machine external; enable source 10 there.
    let priority = GPA::new(PLIC_CPU_BASE + PLIC_PRIORITY + 4 * 10);
    aspace.write(priority, 4, 1);
    aspace.write(GPA::new(PLIC_CPU_BASE + PLIC_ENABLE), 4, 1 << 10);
    aspace.write(GPA::new(PLIC_CPU_BASE + PLIC_CONTEXT), 4, 0);
    assert_eq!(mip0.load(Ordering::SeqCst), 0);

    aspace.write(GPA::new(UART_BASE + UART_IER), 1, IER_THR_EMPTY);
    assert_eq!(mip0.load(Ordering::SeqCst), MIP_MEIP);
    assert_eq!(mip1.load(Ordering::SeqCst), 0);

    let pending = GPA::new(PLIC_CPU_BASE + PLIC_PENDING);
    assert_eq!(aspace.read(pending, 4), 1 << 10);
    let claim = GPA::new(PLIC_CPU_BASE + PLIC_CONTEXT + 4);
    assert_eq!(aspace.read(claim, 4), 10);
    assert_eq!(aspace.read(pending, 4), 0);
    assert_eq!(mip0.load(Ordering::SeqCst), 0);
}

#[test]
fn plic_context_of_a_disabled_hart_gets_an_empty_sink() {
    let tree = compile_fixture(PLIC_CPU_DTS);
    let hart0 = tree.node_by_path("/cpus/cpu@0").expect("hart 0 node");
    let mut disabled = tree;
    disabled
        .set_prop(hart0, "status", PropValue::Str(String::from("disabled")))
        .expect("disable hart 0");
    let mut sysbus = SysBus::new("sysbus0");
    let build = DtBuild::probe_all(
        &disabled,
        &cpu_registry(),
        &mut sysbus,
        &NoBackends,
    )
    .expect("probe");

    // A disabled hart has no domain, so its contexts take an empty
    // sink and the remaining contexts keep their numbering.
    build
        .connect_all(&mut sysbus)
        .expect("a disabled hart must not fail the build");
    let mut aspace =
        AddressSpace::new(MemoryRegion::container("root", 0x1_0000_0000));
    build
        .post_build_all(&mut sysbus, &mut aspace)
        .expect("post-build");
    let mip1 = hart_mip(&build, 1);

    // Source 10 is enabled on context 0, which belongs to the disabled
    // hart, and on context 2, the machine context of hart 1.
    aspace.write(GPA::new(PLIC_CPU_BASE + PLIC_PRIORITY + 4 * 10), 4, 1);
    aspace.write(GPA::new(PLIC_CPU_BASE + PLIC_ENABLE), 4, 1 << 10);
    aspace.write(GPA::new(PLIC_CPU_BASE + PLIC_ENABLE + 2 * 0x80), 4, 1 << 10);

    // Raising the source drives the empty sink of context 0 and
    // reaches hart 1 through context 2.
    aspace.write(GPA::new(UART_BASE + UART_IER), 1, IER_THR_EMPTY);
    assert_eq!(mip1.load(Ordering::SeqCst), MIP_MEIP);

    // Context 2 keeps its number: it is the one that claims the source.
    let claim = GPA::new(PLIC_CPU_BASE + PLIC_CONTEXT + 2 * 0x1000 + 4);
    assert_eq!(aspace.read(claim, 4), 10);
    assert_eq!(mip1.load(Ordering::SeqCst), 0);
}
