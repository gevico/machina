//! Compares the riscv64-ref devicetree sources with the generator snapshot.

use std::path::Path;
use std::path::PathBuf;

use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_dt::NodeId;
use machina_dt::RegEntry;
use machina_platform::apply;
use machina_platform::BoardFile;
use machina_platform::CliFixups;
use machina_platform::HwRoot;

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

/// Returns the property names of a node minus the dtc-assigned ones and the
/// `extra` exclusions a caller documents.
fn compared_names_without(
    tree: &DeviceTree,
    node: NodeId,
    extra: &[&str],
) -> Vec<String> {
    let mut names: Vec<String> = tree
        .property_names(node)
        .expect("property names")
        .into_iter()
        .filter(|name| {
            !DTC_ASSIGNED.contains(name)
                && !BOARD_ONLY.contains(name)
                && !extra.contains(name)
        })
        .map(str::to_string)
        .collect();
    names.sort();
    names
}

fn compared_names(tree: &DeviceTree, node: NodeId) -> Vec<String> {
    compared_names_without(tree, node, &[])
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

/// The `-smp` values the snapshots cover.
const LA_SMP_CASES: [u32; 2] = [1, 4];

/// CPUs the board source describes; `-smp N` keeps the first N.
const LA_CPUS: u32 = 4;

/// The snapshot tooling zeroes this /chosen property because the machine
/// draws it at random on every boot; the board source cannot carry it.
const LA_RNG_SEED: &str = "rng-seed";

/// The nodes whose drivers serve the CPUs, and the property the board
/// source gives each so the driver can find them.
const LA_CPU_LIST_NODES: [&str; 2] = ["/cpuic", "/ipi@1000000"];
const LA_CPUIC_CPUS: &str = "cpus";

/// Subtree the board source adds for `-smp` to prune. The snapshots, taken
/// from the old machine, have no `cpu-map`.
const LA_CPU_MAP: &str = "/cpus/cpu-map";

fn la_board_file() -> BoardFile {
    HwRoot::open(PLATFORM)
        .expect("open catalog")
        .board("loongarch64-ref")
        .expect("loongarch64-ref board")
        .file
}

/// Returns the board source as compiled, before any fixup.
fn la_source_tree() -> DeviceTree {
    let board =
        platform_path("boards/machina/loongarch64-ref/loongarch64-ref.dts");
    let dts_dir = platform_path("dts");
    let include = platform_path("dts/include");
    compile_tree(&board, &[dts_dir.as_path(), include.as_path()])
}

/// Returns the board tree with `-smp smp` applied.
fn la_board_tree(smp: u32) -> DeviceTree {
    let mut tree = la_source_tree();
    let fixups = CliFixups {
        smp: Some(smp),
        ..CliFixups::default()
    };
    apply(&mut tree, &la_board_file(), &fixups).expect("apply -smp");
    tree
}

fn la_snapshot_tree(smp: u32) -> DeviceTree {
    let name = format!("fixtures/boards/loongarch64-ref_smp{smp}.dts");
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
    compile_tree(&file, &[])
}

/// CPU nodes `-smp smp` leaves in the tree but disabled. The snapshot of
/// the old machine has no node for them.
fn la_disabled_cpus(smp: u32) -> Vec<String> {
    (smp..LA_CPUS).map(|i| format!("/cpus/cpu@{i}")).collect()
}

/// Node paths of the board tree that the snapshot must also hold: the
/// board-only subtree and the disabled CPU nodes are listed separately and
/// asserted in `la_fixup_differences_are_asserted_explicitly`.
fn la_comparable_paths(tree: &DeviceTree, smp: u32) -> Vec<String> {
    let disabled = la_disabled_cpus(smp);
    node_paths(tree)
        .into_iter()
        .filter(|p| !p.starts_with(LA_CPU_MAP) && !disabled.contains(p))
        .collect()
}

/// Asserts the one `reg` difference between board and snapshot, or that
/// there is none. With more than one CPU the old machine reserves the page
/// at 0x1000 for the secondary boot code and splits the first RAM range;
/// the board source describes the RAM before that reservation.
fn la_assert_reg_matches(
    board: &DeviceTree,
    b: NodeId,
    snapshot: &DeviceTree,
    s: NodeId,
    path: &str,
    smp: u32,
) {
    let board_ranges = board.mmio_ranges(b).unwrap();
    let snapshot_ranges = snapshot.mmio_ranges(s).unwrap();
    if path != "/memory@0" || smp == 1 {
        assert_eq!(board_ranges, snapshot_ranges, "{path} reg");
        return;
    }
    let mut expected = board_ranges.clone();
    assert_eq!((expected[0].addr, expected[0].size), (0, 0x8000));
    expected[0].size = 0x1000;
    expected.insert(
        1,
        RegEntry {
            addr: 0x2000,
            size: 0x6000,
        },
    );
    assert_eq!(snapshot_ranges, expected, "{path} reg (smp {smp})");
}

#[test]
fn la_node_set_matches_the_snapshot() {
    for smp in LA_SMP_CASES {
        assert_eq!(
            la_comparable_paths(&la_board_tree(smp), smp),
            node_paths(&la_snapshot_tree(smp)),
            "smp {smp}"
        );
    }
}

#[test]
fn la_fixup_differences_are_asserted_explicitly() {
    // Deliberate differences, asserted here instead of being excluded
    // silently: the fixups keep every CPU node of the board source and mark
    // the ones past -smp as disabled, while the old machine's snapshot only
    // has the CPUs it runs; /cpus/cpu-map exists only on the board and
    // keeps one core per enabled CPU.
    for smp in LA_SMP_CASES {
        let board = la_board_tree(smp);
        let snapshot = la_snapshot_tree(smp);
        for i in 0..LA_CPUS {
            let path = format!("/cpus/cpu@{i}");
            let node = board.node_by_path(&path).expect("board cpu");
            let core = format!("{LA_CPU_MAP}/cluster0/core{i}");
            if i < smp {
                assert!(board.property(node, "status").is_err(), "{path}");
                assert!(snapshot.node_by_path(&path).is_some(), "{path}");
                assert!(board.node_by_path(&core).is_some(), "{core}");
            } else {
                let status = board.get_str(node, "status").unwrap();
                assert_eq!(status, "disabled", "{path}");
                assert!(snapshot.node_by_path(&path).is_none(), "{path}");
                assert!(board.node_by_path(&core).is_none(), "{core}");
            }
        }
        assert!(board.node_by_path(LA_CPU_MAP).is_some());
        assert!(snapshot.node_by_path(LA_CPU_MAP).is_none());
    }
    assert_eq!(
        la_disabled_cpus(1),
        ["/cpus/cpu@1", "/cpus/cpu@2", "/cpus/cpu@3"]
    );
    assert!(la_disabled_cpus(4).is_empty());
}

#[test]
fn la_every_cpu_hangs_off_the_cpu_interrupt_controller() {
    // The old machine has one /cpuic shared by all CPUs, so the board source
    // keeps it at the root instead of repeating it under each CPU.
    let board = la_source_tree();
    let cpuic = board.node_by_path("/cpuic").expect("cpuic");
    assert_eq!(
        board.compatible(cpuic),
        ["loongson,cpu-interrupt-controller"]
    );
    for i in 0..LA_CPUS {
        let path = format!("/cpus/cpu@{i}");
        let node = board.node_by_path(&path).expect("cpu");
        assert_eq!(board.compatible(node), ["loongarch,la464"], "{path}");
        assert_eq!(board.get_u32(node, "reg").unwrap(), i, "{path}");
    }
}

#[test]
fn la_board_only_nodes_and_properties_are_asserted() {
    // Deliberate differences, each asserted here and then excluded from the
    // comparisons below: /__symbols__ comes from labels (dtc -@), /aliases
    // lets `-serial` address the UART, machina,resizable marks the memory
    // node for `-m`. The snapshot has none of them.
    let board = la_board_tree(1);
    let snapshot = la_snapshot_tree(1);
    assert!(board.node_by_path("/__symbols__").is_some());
    assert!(snapshot.node_by_path("/__symbols__").is_none());
    assert!(board.node_by_path("/aliases").is_some());
    assert!(snapshot.node_by_path("/aliases").is_none());
    let aliases = board.node_by_path("/aliases").unwrap();
    let target = board.get_str(aliases, "serial0").expect("serial0 alias");
    assert_eq!(target, "/serial@1fe001e0");

    let b = board.node_by_path("/memory@0").expect("board memory");
    let s = snapshot.node_by_path("/memory@0").expect("snapshot memory");
    for name in BOARD_ONLY {
        assert!(board.property(b, name).is_ok(), "{name} on board");
        assert!(snapshot.property(s, name).is_err(), "{name} in snapshot");
    }
}

#[test]
fn la_cpu_lists_exist_only_in_the_board_tree() {
    // Deliberate difference: the board source lists every CPU node, enabled
    // or not, in `cpus` of /cpuic and of the IPI block so their drivers are
    // probed after the CPUs. The old machine's snapshot has no such
    // property.
    for smp in LA_SMP_CASES {
        let board = la_board_tree(smp);
        let snapshot = la_snapshot_tree(smp);
        for path in LA_CPU_LIST_NODES {
            let b = board.node_by_path(path).expect("board node");
            let s = snapshot.node_by_path(path).expect("snapshot node");
            assert!(
                snapshot.property(s, LA_CPUIC_CPUS).is_err(),
                "{path} smp {smp}"
            );
            let listed: Vec<String> = board
                .get_u32_list(b, LA_CPUIC_CPUS)
                .expect("board cpus")
                .into_iter()
                .map(|phandle| {
                    let id =
                        board.node_by_phandle(phandle).expect("cpu phandle");
                    board.path(id).expect("cpu path").to_string()
                })
                .collect();
            let expected: Vec<String> =
                (0..LA_CPUS).map(|i| format!("/cpus/cpu@{i}")).collect();
            assert_eq!(listed, expected, "{path} smp {smp}");
        }
    }
}

#[test]
fn la_rng_seed_is_excluded_explicitly() {
    // The snapshot holds the zeroed placeholder; the board source holds no
    // seed because the machine generates one per boot.
    let board = la_board_tree(1);
    let snapshot = la_snapshot_tree(1);
    let b = board.node_by_path("/chosen").expect("board chosen");
    let s = snapshot.node_by_path("/chosen").expect("snapshot chosen");
    assert!(board.property(b, LA_RNG_SEED).is_err());
    assert_eq!(snapshot.property(s, LA_RNG_SEED).unwrap(), [0u8; 32]);
}

#[test]
fn la_every_node_matches_the_snapshot() {
    for smp in LA_SMP_CASES {
        let board = la_board_tree(smp);
        let snapshot = la_snapshot_tree(smp);

        for path in node_paths(&snapshot) {
            let b = board.node_by_path(&path).expect("board node");
            let s = snapshot.node_by_path(&path).expect("snapshot node");

            assert_eq!(board.compatible(b), snapshot.compatible(s), "{path}");
            assert_eq!(
                irqs(&board, b),
                irqs(&snapshot, s),
                "{path} interrupts"
            );

            let has_reg = snapshot.property(s, "reg").is_ok();
            assert_eq!(board.property(b, "reg").is_ok(), has_reg, "{path}");
            if has_reg && path.starts_with("/cpus/") {
                assert_eq!(
                    board.get_u32_list(b, "reg").unwrap(),
                    snapshot.get_u32_list(s, "reg").unwrap(),
                    "{path} reg"
                );
            } else if has_reg {
                la_assert_reg_matches(&board, b, &snapshot, s, &path, smp);
            }
        }
    }
}

#[test]
fn la_every_property_matches_the_snapshot() {
    for smp in LA_SMP_CASES {
        let board = la_board_tree(smp);
        let snapshot = la_snapshot_tree(smp);

        for path in node_paths(&snapshot) {
            let b = board.node_by_path(&path).expect("board node");
            let s = snapshot.node_by_path(&path).expect("snapshot node");

            let mut skipped = vec![LA_RNG_SEED];
            if LA_CPU_LIST_NODES.contains(&path.as_str()) {
                skipped.push(LA_CPUIC_CPUS);
            }
            let names = compared_names_without(&snapshot, s, &skipped);
            assert_eq!(
                compared_names_without(&board, b, &skipped),
                names,
                "{path} property set (smp {smp})"
            );

            for name in &names {
                if PHANDLE_VALUED.contains(&name.as_str()) {
                    assert_eq!(
                        resolved(&board, b, name),
                        resolved(&snapshot, s, name),
                        "{path} {name} (phandles resolved to node paths)"
                    );
                    continue;
                }
                if path == "/memory@0" && name == "reg" && smp > 1 {
                    // Compared range by range, with the secondary boot
                    // page split explained, in la_assert_reg_matches.
                    la_assert_reg_matches(&board, b, &snapshot, s, &path, smp);
                    continue;
                }
                assert_eq!(
                    board.property(b, name).unwrap(),
                    snapshot.property(s, name).unwrap(),
                    "{path} {name} (smp {smp})"
                );
            }
        }
    }
}

#[test]
fn la_interrupt_routing_resolves_to_the_same_controllers() {
    // Spot-check by value: the UART and the RTC hang off the PCH-PIC, the
    // PCH-PIC and the PCH-MSI off the EIOINTC, the EIOINTC off the CPU.
    let board = la_board_tree(LA_CPUS);
    let parent = |path: &str| {
        let node = board.node_by_path(path).unwrap();
        let cells = board.get_u32_list(node, "interrupt-parent").unwrap();
        let target = board.node_by_phandle(cells[0]).unwrap();
        board.path(target).unwrap().to_string()
    };
    assert_eq!(parent("/serial@1fe001e0"), "/platic@10000000");
    assert_eq!(parent("/rtc@100d0100"), "/platic@10000000");
    assert_eq!(parent("/platic@10000000"), "/eiointc@2000000");
    assert_eq!(parent("/msi@2ff00000"), "/eiointc@2000000");
    assert_eq!(parent("/eiointc@2000000"), "/cpuic");

    let uart = board.node_by_path("/serial@1fe001e0").unwrap();
    let rtc = board.node_by_path("/rtc@100d0100").unwrap();
    let pic = "/platic@10000000".to_string();
    assert_eq!(irqs(&board, uart), [(pic.clone(), vec![2, 4])]);
    assert_eq!(irqs(&board, rtc), [(pic, vec![6, 4])]);
}
