//! Tests for machina-dt reg parsing and ranges translation.

use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtError;
use machina_dt::DtsInput;
use machina_dt::RegEntry;

const ADDRESS_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/address.dts");

fn compile_address() -> DeviceTree {
    let file = std::path::Path::new(ADDRESS_DTS);
    let input = DtsInput {
        file,
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile fixtures/dt/address.dts");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

#[test]
fn reg_uses_parent_cell_widths() {
    let tree = compile_address();

    let memory = tree.node_by_path("/memory@80000000").expect("memory node");
    assert_eq!(
        tree.reg(memory).unwrap(),
        [RegEntry {
            addr: 0x0000_0000_8000_0000,
            size: 0x0000_0000_1000_0000,
        }],
    );
}

#[test]
fn nested_buses_translate_to_root() {
    let tree = compile_address();

    let device = tree
        .node_by_path("/soc/sub-bus/device@2000")
        .expect("sub-bus device");
    assert_eq!(
        tree.reg(device).unwrap(),
        [RegEntry {
            addr: 0x2000,
            size: 0x100,
        }],
    );

    // sub-bus maps 0x0 -> soc-space 0x0; soc maps that to 0x10000000.
    assert_eq!(tree.translate_to_root(device, 0x2000).unwrap(), 0x1000_2000);
    assert_eq!(
        tree.mmio_ranges(device).unwrap(),
        [RegEntry {
            addr: 0x1000_2000,
            size: 0x100,
        }],
    );
}

#[test]
fn empty_ranges_maps_identically() {
    let tree = compile_address();

    let device = tree
        .node_by_path("/root-bus/device@5000")
        .expect("identity bus device");
    assert_eq!(tree.translate_to_root(device, 0x5000).unwrap(), 0x5000);
    assert_eq!(
        tree.mmio_ranges(device).unwrap(),
        [RegEntry {
            addr: 0x5000,
            size: 0x100,
        }],
    );
}

#[test]
fn missing_ranges_reports_child_node_path() {
    let tree = compile_address();

    let device = tree
        .node_by_path("/soc/orphan-bus/device@4000")
        .expect("orphan bus device");
    let err = tree.mmio_ranges(device).unwrap_err();
    assert!(matches!(err, DtError::Untranslatable { .. }));
    assert!(
        err.to_string().contains("/soc/orphan-bus/device@4000"),
        "error must name the translated node: {err}"
    );
}

#[test]
fn address_outside_all_ranges_errors() {
    let tree = compile_address();

    let device = tree
        .node_by_path("/soc/sub-bus/device@2000")
        .expect("sub-bus device");
    // 0x200000 lies past the end of the sub-bus window (0x100000).
    let err = tree.translate_to_root(device, 0x20_0000).unwrap_err();
    assert!(matches!(err, DtError::Untranslatable { .. }));
}

#[test]
fn zero_size_cells_gives_size_zero_reg() {
    let tree = compile_address();

    let cpu = tree.node_by_path("/cpus/cpu@0").expect("cpu node");
    assert_eq!(tree.reg(cpu).unwrap(), [RegEntry { addr: 0, size: 0 }],);
}

#[test]
fn ranges_size_cells_come_from_child_bus() {
    let tree = compile_address();

    // wide-bus (#size-cells=2 under soc #size-cells=1) maps 0x3000 ->
    // soc 0x10003000; soc's second 4-cell entry (#size-cells=1 under
    // root #size-cells=2) maps 0x10003000 -> root 0x20003000.
    let device = tree
        .node_by_path("/soc/wide-bus/device@3000")
        .expect("wide-bus device");
    assert_eq!(
        tree.reg(device).unwrap(),
        [RegEntry {
            addr: 0x3000,
            size: 0x200,
        }],
    );
    assert_eq!(tree.translate_to_root(device, 0x3000).unwrap(), 0x2000_3000);
    assert_eq!(
        tree.mmio_ranges(device).unwrap(),
        [RegEntry {
            addr: 0x2000_3000,
            size: 0x200,
        }],
    );
}

#[test]
fn omitted_address_cells_defaults_to_two_and_size_cells_to_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dts = dir.path().join("defaults.dts");
    std::fs::write(
        &dts,
        "/dts-v1/;\n\
         / {\n\
             memory@80000000 {\n\
                 device_type = \"memory\";\n\
                 reg = <0x0 0x80000000 0x1000>;\n\
             };\n\
         };\n",
    )
    .expect("write defaults.dts");
    let input = DtsInput {
        file: &dts,
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile defaults.dts");
    let tree = DeviceTree::from_dtb(&dtb).expect("parse defaults.dtb");

    assert_eq!(tree.address_cells(tree.root()), 2);
    assert_eq!(tree.size_cells(tree.root()), 1);
    let mem = tree.node_by_path("/memory@80000000").expect("memory node");
    assert_eq!(
        tree.reg(mem).unwrap(),
        [RegEntry {
            addr: 0x8000_0000,
            size: 0x1000,
        }],
    );
}
