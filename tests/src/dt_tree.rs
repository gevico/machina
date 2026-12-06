//! Tests for machina-dt tree lookup and property access.

use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtError;
use machina_dt::DtsInput;

const TREE_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/tree.dts");

fn try_compile() -> Result<Vec<u8>, DtError> {
    let file = std::path::Path::new(TREE_DTS);
    let input = DtsInput {
        file,
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    compile(&input)
}

fn compile_tree() -> DeviceTree {
    let dtb = match try_compile() {
        Ok(dtb) => dtb,
        // macOS: the system cpp is a clang driver that cannot preprocess
        // stdin with `-x assembler-with-cpp`; fall back to a GNU cpp.
        Err(DtError::ToolFailed { tool, .. }) if tool == "cpp" => {
            for candidate in [
                "/opt/homebrew/bin/cpp-16",
                "/usr/local/bin/cpp-16",
                "/usr/bin/cpp-16",
            ] {
                if std::path::Path::new(candidate).exists() {
                    std::env::set_var("MACHINA_CPP", candidate);
                    break;
                }
            }
            try_compile().expect("compile fixtures/dt/tree.dts")
        }
        Err(err) => panic!("compile fixtures/dt/tree.dts: {err}"),
    };
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

#[test]
fn node_path_name_parent_children() {
    let tree = compile_tree();

    let root = tree.node_by_path("/").expect("root node");
    let cpu = tree.node_by_path("/cpus/cpu@0").expect("cpu node");
    let cpus = tree.node_by_path("/cpus").expect("cpus node");

    assert_eq!(tree.name(cpu).unwrap(), "cpu@0");
    assert_eq!(tree.path(cpu).unwrap(), "/cpus/cpu@0");
    assert_eq!(tree.parent(cpu).unwrap(), Some(cpus));
    assert_eq!(tree.parent(cpus).unwrap(), Some(root));
    assert_eq!(tree.parent(root).unwrap(), None);

    let child_paths: Vec<&str> = tree
        .children(root)
        .unwrap()
        .iter()
        .map(|id| tree.path(*id).unwrap())
        .collect();
    assert!(child_paths.contains(&"/cpus"));
    assert!(child_paths.contains(&"/uart@9000"));
    assert!(child_paths.contains(&"/clock"));
    assert!(child_paths.contains(&"/gpio@ffe00000"));
    assert!(child_paths.contains(&"/misc"));
}

#[test]
fn node_by_label_and_phandle() {
    let tree = compile_tree();

    let uart = tree.node_by_label("uart0").expect("uart0 label");
    assert_eq!(tree.path(uart).unwrap(), "/uart@9000");

    let clocks = tree.get_u32_list(uart, "clocks").unwrap();
    assert_eq!(clocks.len(), 1);
    let clk = tree.node_by_phandle(clocks[0]).expect("clk24 phandle");
    assert_eq!(tree.path(clk).unwrap(), "/clock");
}

#[test]
fn property_accessors() {
    let tree = compile_tree();
    let misc = tree.node_by_path("/misc").expect("misc node");
    let cpu = tree.node_by_path("/cpus/cpu@0").expect("cpu node");
    let uart = tree.node_by_path("/uart@9000").expect("uart node");
    let clk = tree.node_by_label("clk24").expect("clk24 label");

    assert_eq!(tree.get_u32(cpu, "reg").unwrap(), 0);
    assert_eq!(tree.get_u32(clk, "clock-frequency").unwrap(), 24_000_000);
    assert_eq!(tree.get_u64(misc, "big").unwrap(), 0x0102_0304_0506_0708);
    assert_eq!(tree.get_str(cpu, "device_type").unwrap(), "cpu");
    assert_eq!(tree.get_strs(misc, "names").unwrap(), ["alpha", "beta"]);
    assert!(tree.get_bool(misc, "flag"));
    assert!(!tree.get_bool(misc, "absent"));
    assert_eq!(tree.get_u32_list(uart, "reg").unwrap(), [0x9000, 0x100]);
    assert_eq!(
        tree.get_bytes(misc, "big").unwrap(),
        [1, 2, 3, 4, 5, 6, 7, 8]
    );
}

#[test]
fn compatible_order_and_find() {
    let tree = compile_tree();
    let uart = tree.node_by_path("/uart@9000").expect("uart node");
    let clk = tree.node_by_label("clk24").expect("clk24 label");

    assert_eq!(
        tree.compatible(uart),
        ["ns16550a".to_string(), "ns16550".to_string()]
    );
    assert_eq!(tree.find_compatible("ns16550"), [uart]);
    assert_eq!(tree.find_compatible("fixed-clock"), [clk]);
    assert!(tree.find_compatible("nosuch,driver").is_empty());
}

#[test]
fn is_enabled_status_cases() {
    let tree = compile_tree();
    let cpu = tree.node_by_path("/cpus/cpu@0").expect("cpu node");
    let clk = tree.node_by_label("clk24").expect("clk24 label");
    let gpio = tree.node_by_label("gpio_disabled").expect("gpio label");

    assert!(tree.is_enabled(cpu));
    assert!(tree.is_enabled(clk));
    assert!(!tree.is_enabled(gpio));
}

#[test]
fn property_error_cases() {
    let tree = compile_tree();
    let uart = tree.node_by_path("/uart@9000").expect("uart node");
    let misc = tree.node_by_path("/misc").expect("misc node");

    let missing = tree.get_u32(uart, "absent").unwrap_err();
    assert!(matches!(missing, DtError::PropertyNotFound { .. }));

    let wrong_width = tree.get_u32(misc, "big").unwrap_err();
    assert!(matches!(wrong_width, DtError::InvalidValue { .. }));
}
