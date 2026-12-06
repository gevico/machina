//! Tests for the devicetree driver of the PLIC.

use machina_core::address::GPA;
use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_hw_core::bus::{SysBus, SysBusMapping};
use machina_hw_core::dt::{DriverRegistry, DtBuild};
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
