//! Tests for the devicetree driver of the PLIC.

use machina_core::address::GPA;
use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_dt::PropValue;
use machina_hw_core::bus::{SysBus, SysBusMapping};
use machina_hw_core::dt::{DriverRegistry, DtBuild, DtError};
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

    let mut build =
        DtBuild::probe_all(&tree, &registry, &mut sysbus).expect("probe");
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

        let err = match DtBuild::probe_all(&tree, &registry(), &mut sysbus) {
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

    let build = DtBuild::probe_all(&tree, &registry(), &mut sysbus)
        .expect("probe does not map interrupts");
    let err = build
        .connect_all(&mut sysbus)
        .expect_err("source 32 must be rejected");
    assert!(matches!(err, DtError::InvalidProperty { .. }));
    assert!(err.to_string().contains("/soc/interrupt-controller@c000"));
}
