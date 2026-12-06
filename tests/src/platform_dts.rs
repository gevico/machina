//! Compares the riscv64-ref devicetree sources with the generator snapshot.

use std::path::Path;
use std::path::PathBuf;

use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_dt::NodeId;

const PLATFORM: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../platform");
const SNAPSHOT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/boards/riscv64-ref_default.dts"
);

/// Nodes added by `dtc -@`; they carry no hardware.
const SYMBOL_NODES: [&str; 1] = ["/__symbols__"];

/// Nodes the board source adds so `-serial` can address its UART. The
/// generator snapshot has no such node.
const BOARD_ONLY_NODES: [&str; 1] = ["/aliases"];

/// Properties whose value dtc assigns, so the two trees may differ.
const DTC_ASSIGNED: [&str; 2] = ["phandle", "linux,phandle"];

/// Properties the board source adds on top of the generator snapshot. They
/// steer command-line fixups and carry no hardware.
const BOARD_ONLY: [&str; 1] = ["machina,resizable"];

/// Properties that hold phandle numbers. dtc numbers the two trees
/// differently (the PLIC and the hart interrupt controller swap), so these
/// are equivalent rather than byte-identical and are compared with every
/// phandle replaced by the path of the node it names.
const PHANDLE_VALUED: [&str; 2] = ["interrupts-extended", "interrupt-parent"];

fn platform_path(rel: &str) -> PathBuf {
    Path::new(PLATFORM).join(rel)
}

fn compile_tree(file: &Path, include_dirs: &[&Path]) -> DeviceTree {
    let input = DtsInput {
        file,
        fragments: &[],
        include_dirs,
        defines: &[],
    };
    let dtb = compile(&input).expect("compile dts");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn board_tree() -> DeviceTree {
    let board = platform_path("boards/machina/riscv64-ref/riscv64-ref.dts");
    let dts_dir = platform_path("dts");
    let include = platform_path("dts/include");
    compile_tree(&board, &[dts_dir.as_path(), include.as_path()])
}

fn snapshot_tree() -> DeviceTree {
    compile_tree(Path::new(SNAPSHOT), &[])
}

fn collect_paths(tree: &DeviceTree, node: NodeId, out: &mut Vec<String>) {
    let path = tree.path(node).expect("node path").to_string();
    if SYMBOL_NODES.contains(&path.as_str())
        || BOARD_ONLY_NODES.contains(&path.as_str())
    {
        return;
    }
    out.push(path);
    for child in tree.children(node).expect("children") {
        collect_paths(tree, *child, out);
    }
}

fn node_paths(tree: &DeviceTree) -> Vec<String> {
    let mut paths = Vec::new();
    collect_paths(tree, tree.root(), &mut paths);
    paths.sort();
    paths
}

/// Returns the `(controller path, cells)` pairs of a node's interrupts.
fn irqs(tree: &DeviceTree, node: NodeId) -> Vec<(String, Vec<u32>)> {
    tree.interrupts(node)
        .expect("interrupt specifiers")
        .into_iter()
        .map(|spec| {
            let ctrl = tree.path(spec.controller).expect("controller path");
            (ctrl.to_string(), spec.cells)
        })
        .collect()
}

#[test]
fn board_source_compiles_through_dtc() {
    // compile() pipes the source through cc -E and dtc -I dts -O dtb, so a
    // successful parse proves dtc accepts the board source and its includes.
    let tree = board_tree();
    assert!(tree.node_by_path("/soc").is_some());
}

#[test]
fn node_set_matches_the_snapshot() {
    assert_eq!(node_paths(&board_tree()), node_paths(&snapshot_tree()));
}

#[test]
fn symbols_are_the_only_extra_node() {
    // Deliberate difference: labels in the sources make dtc -@ emit
    // /__symbols__ for the board tree. The snapshot has no labels.
    let board = board_tree();
    let snapshot = snapshot_tree();
    assert!(board.node_by_path("/__symbols__").is_some());
    assert!(snapshot.node_by_path("/__symbols__").is_none());
}

#[test]
fn aliases_exist_only_in_the_board_tree() {
    // Deliberate difference: the board source maps serial0 to its UART so
    // `-serial` can address it. The generator snapshot has no /aliases.
    let board = board_tree();
    let snapshot = snapshot_tree();
    for path in BOARD_ONLY_NODES {
        assert!(board.node_by_path(path).is_some(), "{path} on board");
        assert!(snapshot.node_by_path(path).is_none(), "{path} in snapshot");
    }
    let aliases = board.node_by_path("/aliases").expect("board aliases");
    let target = board.get_str(aliases, "serial0").expect("serial0 alias");
    assert_eq!(target, "/soc/serial@10000000");
}

#[test]
fn board_only_properties_sit_on_the_memory_node() {
    // Deliberate difference: the board source marks the memory node
    // resizable for `-m`. The generator snapshot has no such property, so
    // the property comparison excludes it after this explicit check.
    let board = board_tree();
    let snapshot = snapshot_tree();
    let path = "/memory@80000000";
    let b = board.node_by_path(path).expect("board memory");
    let s = snapshot.node_by_path(path).expect("snapshot memory");
    for name in BOARD_ONLY {
        assert!(board.property(b, name).is_ok(), "{name} on board");
        assert!(snapshot.property(s, name).is_err(), "{name} in snapshot");
    }
}

#[test]
fn every_node_matches_the_snapshot() {
    let board = board_tree();
    let snapshot = snapshot_tree();

    for path in node_paths(&snapshot) {
        let b = board.node_by_path(&path).expect("board node");
        let s = snapshot.node_by_path(&path).expect("snapshot node");

        assert_eq!(board.compatible(b), snapshot.compatible(s), "{path}");
        assert_eq!(irqs(&board, b), irqs(&snapshot, s), "{path} interrupts");

        let has_reg = snapshot.property(s, "reg").is_ok();
        assert_eq!(board.property(b, "reg").is_ok(), has_reg, "{path}");
        if has_reg && path.starts_with("/cpus/") {
            // CPU reg is a hart id, not a bus window.
            assert_eq!(
                board.get_u32_list(b, "reg").unwrap(),
                snapshot.get_u32_list(s, "reg").unwrap(),
                "{path} reg"
            );
        } else if has_reg {
            assert_eq!(
                board.mmio_ranges(b).unwrap(),
                snapshot.mmio_ranges(s).unwrap(),
                "{path} reg"
            );
        }
    }
}

/// Returns a phandle-valued property with each phandle replaced by the path
/// of its target. `interrupts-extended` entries are a phandle followed by the
/// specifier cells defined by the target's `#interrupt-cells`.
fn resolved(tree: &DeviceTree, node: NodeId, name: &str) -> Vec<String> {
    let target = |phandle: u32| {
        let id = tree.node_by_phandle(phandle).expect("phandle target");
        (id, tree.path(id).expect("target path").to_string())
    };
    let cells = tree.get_u32_list(node, name).expect("phandle cells");
    match name {
        "interrupt-parent" => vec![target(cells[0]).1],
        "interrupts-extended" => {
            let mut out = Vec::new();
            let mut i = 0;
            while i < cells.len() {
                let (id, path) = target(cells[i]);
                let n = tree.interrupt_cells(id) as usize;
                out.push(format!("{path} {:?}", &cells[i + 1..=i + n]));
                i += 1 + n;
            }
            out
        }
        _ => unreachable!("not a phandle-valued property: {name}"),
    }
}

/// Returns the property names of a node minus the dtc-assigned ones.
fn compared_names(tree: &DeviceTree, node: NodeId) -> Vec<String> {
    let mut names: Vec<String> = tree
        .property_names(node)
        .expect("property names")
        .into_iter()
        .filter(|name| {
            !DTC_ASSIGNED.contains(name) && !BOARD_ONLY.contains(name)
        })
        .map(str::to_string)
        .collect();
    names.sort();
    names
}

#[test]
fn every_property_matches_the_snapshot() {
    let board = board_tree();
    let snapshot = snapshot_tree();

    for path in node_paths(&snapshot) {
        let b = board.node_by_path(&path).expect("board node");
        let s = snapshot.node_by_path(&path).expect("snapshot node");

        // The full property sets agree, so a property present on one side
        // only cannot go unnoticed.
        let names = compared_names(&snapshot, s);
        assert_eq!(compared_names(&board, b), names, "{path} property set");

        // Every shared property carries the same bytes. Phandle cells are
        // dtc-assigned numbers, so the properties holding them are compared
        // through the interrupt checks instead of by bytes.
        for name in &names {
            if PHANDLE_VALUED.contains(&name.as_str()) {
                assert_eq!(
                    resolved(&board, b, name),
                    resolved(&snapshot, s, name),
                    "{path} {name} (phandles resolved to node paths)"
                );
                continue;
            }
            assert_eq!(
                board.property(b, name).unwrap(),
                snapshot.property(s, name).unwrap(),
                "{path} {name}"
            );
        }
    }
}

#[test]
fn interrupt_routing_resolves_to_the_same_controllers() {
    // Spot-check the routing by value so a wrong comparison helper cannot
    // hide a broken tree: the PLIC feeds the UART on source 10 and the RTC
    // on source 11, and both controllers hang off the hart.
    let board = board_tree();
    let uart = board.node_by_path("/soc/serial@10000000").unwrap();
    let rtc = board.node_by_path("/soc/rtc@101000").unwrap();
    let plic = "/soc/plic@c000000".to_string();
    assert_eq!(irqs(&board, uart), [(plic.clone(), vec![10])]);
    assert_eq!(irqs(&board, rtc), [(plic, vec![11])]);

    let clint = board.node_by_path("/soc/clint@2000000").unwrap();
    let intc = "/cpus/cpu@0/interrupt-controller".to_string();
    assert_eq!(
        irqs(&board, clint),
        [(intc.clone(), vec![7]), (intc, vec![3])]
    );
}
