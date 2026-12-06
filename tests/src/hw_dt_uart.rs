//! Tests for the devicetree driver of the 16550 UART.

use machina_core::address::GPA;
use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_hw_core::bus::{SysBus, SysBusMapping};
use machina_hw_core::dt::{DriverRegistry, DtBuild, DtError, NoBackends};
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MemoryRegion;

const UART_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/uart.dts");
const NOREG_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/uart_noreg.dts");

fn compile_fixture(source: &str) -> DeviceTree {
    let input = DtsInput {
        file: std::path::Path::new(source),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile uart fixture");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn registry() -> DriverRegistry {
    let mut registry = DriverRegistry::new();
    registry
        .add(machina_hw_char::dt::dt_drivers())
        .expect("register uart driver");
    registry
}

#[test]
fn uart_is_mapped_at_the_translated_address() {
    let tree = compile_fixture(UART_DTS);
    let registry = registry();
    let mut sysbus = SysBus::new("sysbus0");

    let build = DtBuild::probe_all(&tree, &registry, &mut sysbus, &NoBackends)
        .expect("probe uart");
    assert_eq!(build.instances().len(), 1);
    build.connect_all(&mut sysbus).expect("connect uart");
    let root = MemoryRegion::container("root", 0x1_0000_0000);
    let mut aspace = AddressSpace::new(root);
    build
        .post_build_all(&mut sysbus, &mut aspace)
        .expect("post-build uart");

    assert_eq!(
        sysbus.mappings(),
        vec![SysBusMapping {
            owner: String::from("serial@1000"),
            name: String::from("serial@1000"),
            base: GPA::new(0x1000_1000),
            size: 0x100,
        }]
    );
}

#[test]
fn uart_without_reg_fails_validation() {
    let tree = compile_fixture(NOREG_DTS);
    let registry = registry();
    let mut sysbus = SysBus::new("sysbus0");

    let err =
        match DtBuild::probe_all(&tree, &registry, &mut sysbus, &NoBackends) {
            Ok(_) => panic!("probe must fail without reg"),
            Err(err) => err,
        };
    assert!(matches!(err, DtError::MissingProperty { prop: "reg", .. }));
    assert!(err.to_string().contains("/soc/serial@2000"));
}
