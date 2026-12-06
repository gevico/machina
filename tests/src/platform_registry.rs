//! Tests for the aggregated devicetree driver registry.

use std::path::Path;

use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_platform::driver_registry;
use machina_platform::list_compatibles;

const REGISTRY_DTS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/platform/registry/registry.dts"
);

fn fixture() -> DeviceTree {
    let input = DtsInput {
        file: Path::new(REGISTRY_DTS),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile dts");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

#[test]
fn registry_builds_without_duplicate_compatibles() {
    driver_registry().expect("every compatible is claimed once");
}

#[test]
fn registry_finds_the_uart_and_plic_drivers() {
    let registry = driver_registry().expect("registry");
    let tree = fixture();

    let uart = tree.node_by_path("/soc/serial@10000000").expect("uart");
    let driver = registry.find(&tree, uart).expect("uart driver");
    assert!(driver.binding().compatible.contains(&"ns16550a"));

    let plic = tree.node_by_path("/soc/plic@c000000").expect("plic");
    let driver = registry.find(&tree, plic).expect("plic driver");
    assert!(driver.binding().compatible.contains(&"sifive,plic-1.0.0"));
}

#[test]
fn registry_has_no_driver_for_an_unknown_compatible() {
    let registry = driver_registry().expect("registry");
    let tree = fixture();
    let node = tree.node_by_path("/soc/unknown@20000000").expect("node");
    assert!(registry.find(&tree, node).is_none());
}

#[test]
fn compatible_listing_is_sorted_and_names_reg_as_required() {
    let entries = list_compatibles();
    let names: Vec<&str> = entries.iter().map(|e| e.compatible).collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted);

    for compatible in ["ns16550a", "sifive,plic-1.0.0"] {
        let entry = entries
            .iter()
            .find(|e| e.compatible == compatible)
            .unwrap_or_else(|| panic!("{compatible} is not listed"));
        assert!(!entry.description.is_empty(), "{compatible}");
        assert!(entry.required.contains(&"reg"), "{compatible}");
        assert!(!entry.optional.contains(&"reg"), "{compatible}");
    }
}
