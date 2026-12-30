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

/// The `-smp` values the riscv64-ref snapshots cover.
const RV_SMP_CASES: [u32; 2] = [1, 2];

/// Harts the riscv64-ref board source describes; `-smp N` keeps the first
/// N enabled.
const RV_HARTS: u32 = 8;

/// Subtree the board source adds for `-smp` to prune. The snapshots, taken
/// from the old machine, have no `cpu-map`.
const RV_CPU_MAP: &str = "/cpus/cpu-map";

/// Nodes whose `interrupts-extended` lists the outputs of every hart: the
/// board keeps all of them wired, the snapshot lists the enabled harts.
const RV_HART_WIRED: [&str; 2] = ["/soc/clint@2000000", "/soc/plic@c000000"];

/// Nodes added by `dtc -@`; they carry no hardware.
const SYMBOL_NODES: [&str; 1] = ["/__symbols__"];

/// Nodes the board source adds that are host-only and absent from the
/// guest DTB snapshot (`/aliases` for `-serial`, `/soc/rom@1000` for MROM).
const BOARD_ONLY_NODES: [&str; 2] = ["/aliases", "/soc/rom@1000"];

/// Properties whose value dtc assigns, so the two trees may differ.
const DTC_ASSIGNED: [&str; 2] = ["phandle", "linux,phandle"];

/// Properties the board source adds on top of the generator snapshot. They
/// steer command-line fixups or host-side boot selection and carry no
/// guest hardware.
const BOARD_ONLY: [&str; 2] = ["machina,resizable", "machina,boot-protocol"];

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

fn rv_board_file() -> BoardFile {
    HwRoot::open(PLATFORM)
        .expect("open catalog")
        .board("riscv64-ref")
        .expect("riscv64-ref board")
        .file
}

/// Returns the board source as compiled, before any fixup.
fn board_source_tree() -> DeviceTree {
    let board = platform_path("boards/machina/riscv64-ref/riscv64-ref.dts");
    let dts_dir = platform_path("dts");
    let include = platform_path("dts/include");
    compile_tree(&board, &[dts_dir.as_path(), include.as_path()])
}

/// Returns the board tree with `-smp smp` applied.
fn board_tree(smp: u32) -> DeviceTree {
    let mut tree = board_source_tree();
    let fixups = CliFixups {
        smp: Some(smp),
        ..CliFixups::default()
    };
    apply(&mut tree, &rv_board_file(), &fixups).expect("apply -smp");
    tree
}

/// Returns the snapshot of the old machine started with `-smp smp`.
fn snapshot_tree(smp: u32) -> DeviceTree {
    let name = match smp {
        1 => "riscv64-ref_default.dts".to_string(),
        n => format!("riscv64-ref_smp{n}.dts"),
    };
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/boards")
        .join(name);
    compile_tree(&file, &[])
}

/// Harts `-smp smp` leaves in the tree but disabled. The snapshot of the
/// old machine has no node for them or for their interrupt controllers.
fn rv_disabled_cpus(smp: u32) -> Vec<String> {
    (smp..RV_HARTS).map(|i| format!("/cpus/cpu@{i}")).collect()
}

/// Node paths of the board tree that the snapshot must also hold: the
/// board-only subtree and the disabled harts are listed separately and
/// asserted in `fixup_differences_are_asserted_explicitly`.
fn rv_comparable_paths(tree: &DeviceTree, smp: u32) -> Vec<String> {
    let disabled = rv_disabled_cpus(smp);
    node_paths(tree)
        .into_iter()
        .filter(|p| {
            !p.starts_with(RV_CPU_MAP)
                && !disabled
                    .iter()
                    .any(|d| p == d || p.starts_with(&format!("{d}/")))
                && !p.starts_with("/soc/virtio_mmio@")
        })
        .collect()
}

/// The resolved `interrupts-extended` entries a board lists for the harts
/// past `-smp smp`, which the old machine does not wire. `cells` are the
/// two interrupt numbers of one hart in board order.
fn rv_disabled_hart_entries(smp: u32, cells: [u32; 2]) -> Vec<String> {
    (smp..RV_HARTS)
        .flat_map(|i| {
            cells.map(|cell| {
                format!("/cpus/cpu@{i}/interrupt-controller [{cell}]")
            })
        })
        .collect()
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
    let tree = board_source_tree();
    assert!(tree.node_by_path("/soc").is_some());
}

#[test]
fn node_set_matches_the_snapshot() {
    for smp in RV_SMP_CASES {
        assert_eq!(
            rv_comparable_paths(&board_tree(smp), smp),
            node_paths(&snapshot_tree(smp)),
            "smp {smp}"
        );
    }
}

#[test]
fn fixup_differences_are_asserted_explicitly() {
    // Deliberate differences, asserted here instead of being excluded
    // silently: the fixups keep every hart node of the board source and
    // mark the ones past -smp as disabled, while the old machine's snapshot
    // only has the harts it runs; /cpus/cpu-map exists only on the board
    // and keeps one core per enabled hart; the CLINT and the PLIC keep the
    // outputs of every hart wired, the snapshot lists the enabled harts.
    assert_eq!(
        rv_disabled_cpus(1),
        [
            "/cpus/cpu@1",
            "/cpus/cpu@2",
            "/cpus/cpu@3",
            "/cpus/cpu@4",
            "/cpus/cpu@5",
            "/cpus/cpu@6",
            "/cpus/cpu@7"
        ]
    );
    assert_eq!(
        rv_disabled_cpus(2),
        [
            "/cpus/cpu@2",
            "/cpus/cpu@3",
            "/cpus/cpu@4",
            "/cpus/cpu@5",
            "/cpus/cpu@6",
            "/cpus/cpu@7"
        ]
    );
    assert!(rv_disabled_cpus(RV_HARTS).is_empty());

    for smp in RV_SMP_CASES {
        let board = board_tree(smp);
        let snapshot = snapshot_tree(smp);
        for path in rv_disabled_cpus(smp) {
            let node = board.node_by_path(&path).expect("board hart");
            let status = board.get_str(node, "status").unwrap();
            assert_eq!(status, "disabled", "{path}");
            assert!(snapshot.node_by_path(&path).is_none(), "{path}");
            let intc = format!("{path}/interrupt-controller");
            assert!(board.node_by_path(&intc).is_some(), "{intc}");
            assert!(snapshot.node_by_path(&intc).is_none(), "{intc}");
        }
        for i in 0..RV_HARTS {
            let path = format!("/cpus/cpu@{i}");
            let core = format!("{RV_CPU_MAP}/cluster0/core{i}");
            if i < smp {
                let node = board.node_by_path(&path).expect("board hart");
                assert_eq!(board.get_str(node, "status").unwrap(), "okay");
                assert!(snapshot.node_by_path(&path).is_some(), "{path}");
                assert!(board.node_by_path(&core).is_some(), "{core}");
            } else {
                assert!(board.node_by_path(&core).is_none(), "{core}");
            }
        }
        assert!(board.node_by_path(RV_CPU_MAP).is_some());
        assert!(snapshot.node_by_path(RV_CPU_MAP).is_none());

        // The board lists the timer and software output of every hart in
        // the CLINT and the machine-mode and supervisor-mode context of
        // every hart in the PLIC; the snapshot lists the enabled harts.
        let tails = [
            ("/soc/clint@2000000", [7, 3]),
            ("/soc/plic@c000000", [11, 9]),
        ];
        for (path, cells) in tails {
            let b = board.node_by_path(path).expect("board node");
            let s = snapshot.node_by_path(path).expect("snapshot node");
            let board_entries = resolved(&board, b, "interrupts-extended");
            let snapshot_entries =
                resolved(&snapshot, s, "interrupts-extended");
            assert_eq!(snapshot_entries.len(), 2 * smp as usize, "{path}");
            assert_eq!(board_entries.len(), 2 * RV_HARTS as usize, "{path}");
            let (head, tail) = board_entries.split_at(snapshot_entries.len());
            assert_eq!(head, snapshot_entries, "{path} (smp {smp})");
            assert_eq!(
                tail,
                rv_disabled_hart_entries(smp, cells),
                "{path} (smp {smp})"
            );
        }
    }
}

#[test]
fn symbols_are_the_only_extra_node() {
    // Deliberate difference: labels in the sources make dtc -@ emit
    // /__symbols__ for the board tree. The snapshot has no labels.
    let board = board_tree(1);
    let snapshot = snapshot_tree(1);
    assert!(board.node_by_path("/__symbols__").is_some());
    assert!(snapshot.node_by_path("/__symbols__").is_none());
}

#[test]
fn aliases_exist_only_in_the_board_tree() {
    // Deliberate difference: the board source maps serial0 to its UART so
    // `-serial` can address it. The generator snapshot has no /aliases.
    let board = board_tree(1);
    let snapshot = snapshot_tree(1);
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
    // Deliberate differences: the board source marks the memory node
    // resizable for `-m` and declares `machina,boot-protocol` on `/chosen`.
    // The generator snapshot has neither host-only property.
    let board = board_tree(1);
    let snapshot = snapshot_tree(1);
    let expected_sites = [
        ("/memory@80000000", "machina,resizable"),
        ("/chosen", "machina,boot-protocol"),
    ];
    assert_eq!(expected_sites.len(), BOARD_ONLY.len());
    for (path, name) in expected_sites {
        let b = board.node_by_path(path).expect("board node");
        let s = snapshot.node_by_path(path).expect("snapshot node");
        assert!(board.property(b, name).is_ok(), "{name} on board {path}");
        assert!(
            snapshot.property(s, name).is_err(),
            "{name} in snapshot {path}"
        );
    }
}

#[test]
fn every_node_matches_the_snapshot() {
    for smp in RV_SMP_CASES {
        let board = board_tree(smp);
        let snapshot = snapshot_tree(smp);

        for path in node_paths(&snapshot) {
            let b = board.node_by_path(&path).expect("board node");
            let s = snapshot.node_by_path(&path).expect("snapshot node");

            assert_eq!(board.compatible(b), snapshot.compatible(s), "{path}");
            let (board_irqs, snapshot_irqs) =
                (irqs(&board, b), irqs(&snapshot, s));
            if RV_HART_WIRED.contains(&path.as_str()) {
                // The board also wires the harts past -smp; the tail is
                // asserted in fixup_differences_are_asserted_explicitly.
                assert_eq!(
                    board_irqs[..snapshot_irqs.len()],
                    snapshot_irqs[..],
                    "{path} interrupts (smp {smp})"
                );
            } else {
                assert_eq!(board_irqs, snapshot_irqs, "{path} interrupts");
            }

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
    for smp in RV_SMP_CASES {
        let board = board_tree(smp);
        let snapshot = snapshot_tree(smp);

        for path in node_paths(&snapshot) {
            let b = board.node_by_path(&path).expect("board node");
            let s = snapshot.node_by_path(&path).expect("snapshot node");

            // The full property sets agree, so a property present on one
            // side only cannot go unnoticed.
            let names = compared_names(&snapshot, s);
            assert_eq!(
                compared_names(&board, b),
                names,
                "{path} property set (smp {smp})"
            );

            // Every shared property carries the same bytes. Phandle cells
            // are dtc-assigned numbers, so the properties holding them are
            // compared with each phandle resolved to a node path.
            for name in &names {
                if PHANDLE_VALUED.contains(&name.as_str()) {
                    let board_entries = resolved(&board, b, name);
                    let snapshot_entries = resolved(&snapshot, s, name);
                    if RV_HART_WIRED.contains(&path.as_str())
                        && name == "interrupts-extended"
                    {
                        // The board also wires the harts past -smp; the
                        // tail is asserted in
                        // fixup_differences_are_asserted_explicitly.
                        assert_eq!(
                            board_entries[..snapshot_entries.len()],
                            snapshot_entries[..],
                            "{path} {name} (smp {smp})"
                        );
                    } else {
                        assert_eq!(
                            board_entries, snapshot_entries,
                            "{path} {name} (phandles resolved to node paths)"
                        );
                    }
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
fn interrupt_routing_resolves_to_the_same_controllers() {
    // Spot-check the routing by value so a wrong comparison helper cannot
    // hide a broken tree: the PLIC feeds the UART on source 10 and the RTC
    // on source 11, and both controllers hang off the hart.
    let board = board_tree(RV_HARTS);
    let uart = board.node_by_path("/soc/serial@10000000").unwrap();
    let rtc = board.node_by_path("/soc/rtc@101000").unwrap();
    let plic = "/soc/plic@c000000".to_string();
    assert_eq!(irqs(&board, uart), [(plic.clone(), vec![10])]);
    assert_eq!(irqs(&board, rtc), [(plic.clone(), vec![11])]);

    // Every hart feeds the CLINT its timer and software interrupt and the
    // PLIC its machine-mode and supervisor-mode context, in hart order.
    let intc = |hart: u32| format!("/cpus/cpu@{hart}/interrupt-controller");
    let clint = board.node_by_path("/soc/clint@2000000").unwrap();
    let expected: Vec<(String, Vec<u32>)> = (0..RV_HARTS)
        .flat_map(|h| [(intc(h), vec![7]), (intc(h), vec![3])])
        .collect();
    assert_eq!(irqs(&board, clint), expected);
    let plic_node = board.node_by_path(&plic).unwrap();
    let expected: Vec<(String, Vec<u32>)> = (0..RV_HARTS)
        .flat_map(|h| [(intc(h), vec![11]), (intc(h), vec![9])])
        .collect();
    assert_eq!(irqs(&board, plic_node), expected);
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
        .filter(|p| {
            !p.starts_with(LA_CPU_MAP)
                && !disabled.contains(p)
                && p != "/test@1fe08000"
                && !p.starts_with("/virtio_mmio@")
        })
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

    let expected_sites = [
        ("/memory@0", "machina,resizable"),
        ("/chosen", "machina,boot-protocol"),
    ];
    for (path, name) in expected_sites {
        let b = board.node_by_path(path).expect("board node");
        let s = snapshot.node_by_path(path).expect("snapshot node");
        assert!(board.property(b, name).is_ok(), "{name} on board {path}");
        assert!(
            snapshot.property(s, name).is_err(),
            "{name} in snapshot {path}"
        );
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
            if path == "/chosen" {
                skipped.push("machina,boot-protocol");
            }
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

const K230_MEMMAP: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/boards/k230_memmap.txt"
);
const K230_IRQ: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/boards/k230_irq.txt");

/// Compatible strings of nodes that hold guest memory, not device windows.
/// The machine snapshot lists only the device mappings of the sysbus.
const K230_MEMORY_COMPATIBLES: [&str; 2] = ["mmio-sram", "machina,rom"];

fn k230_board_tree() -> DeviceTree {
    let board = platform_path("boards/canaan/k230/k230.dts");
    let dts_dir = platform_path("dts");
    let include = platform_path("dts/include");
    compile_tree(&board, &[dts_dir.as_path(), include.as_path()])
}

/// One `base size owner region` line of the machine's memory map.
struct K230Mapping {
    base: u64,
    size: u64,
    owner: String,
}

fn parse_hex(text: &str) -> u64 {
    u64::from_str_radix(text.trim_start_matches("0x"), 16).expect("hex")
}

fn k230_snapshot_mappings() -> Vec<K230Mapping> {
    let text = std::fs::read_to_string(K230_MEMMAP).expect("memmap snapshot");
    text.lines()
        .map(|line| {
            let mut fields = line.split_whitespace();
            let base = parse_hex(fields.next().expect("base"));
            let size = parse_hex(fields.next().expect("size"));
            let owner = fields.next().expect("owner").to_string();
            K230Mapping { base, size, owner }
        })
        .collect()
}

/// Every enabled device window of the tree as `(addr, size, node path)`,
/// in root addresses. Guest memory nodes are left out.
fn k230_windows(tree: &DeviceTree) -> Vec<(u64, u64, String)> {
    fn walk(
        tree: &DeviceTree,
        node: NodeId,
        out: &mut Vec<(u64, u64, String)>,
    ) {
        // The `reg` of a CPU is a hart id, not an address.
        let is_memory = tree
            .get_str(node, "device_type")
            .is_ok_and(|t| t == "memory" || t == "cpu")
            || tree
                .compatible(node)
                .iter()
                .any(|c| K230_MEMORY_COMPATIBLES.contains(&c.as_str()));
        if node != tree.root()
            && !is_memory
            && tree.is_enabled(node)
            && tree.property(node, "reg").is_ok()
        {
            let path = tree.path(node).expect("node path").to_string();
            for r in tree.mmio_ranges(node).expect("mmio ranges") {
                out.push((r.addr, r.size, path.clone()));
            }
        }
        for child in tree.children(node).expect("children") {
            walk(tree, *child, out);
        }
    }
    let mut out = Vec::new();
    walk(tree, tree.root(), &mut out);
    out
}

#[test]
fn k230_board_compiles_and_validates() {
    let tree = k230_board_tree();
    machina_platform::validate_memory(&tree).expect("memory layout");
}

#[test]
fn k230_every_mapped_device_sits_at_the_machine_base_and_size() {
    let windows = k230_windows(&k230_board_tree());
    for map in k230_snapshot_mappings() {
        assert!(
            windows
                .iter()
                .any(|(addr, size, _)| *addr == map.base && *size == map.size),
            "{} ({:#x} + {:#x}) is not in the devicetree",
            map.owner,
            map.base,
            map.size
        );
    }
}

#[test]
fn k230_devicetree_maps_no_device_the_machine_lacks() {
    let mappings = k230_snapshot_mappings();
    for (addr, size, path) in k230_windows(&k230_board_tree()) {
        assert!(
            mappings.iter().any(|m| m.base == addr && m.size == size),
            "{path} ({addr:#x} + {size:#x}) is not in the machine memory map"
        );
    }
}

#[test]
fn k230_device_interrupts_use_the_machine_plic_sources() {
    let tree = k230_board_tree();
    let mappings = k230_snapshot_mappings();
    let windows = k230_windows(&tree);
    let plic = windows
        .iter()
        .find(|w| {
            let node = tree.node_by_path(&w.2).expect("node");
            tree.compatible(node)
                .iter()
                .any(|c| c == "sifive,plic-1.0.0")
        })
        .expect("plic node")
        .2
        .clone();

    let text = std::fs::read_to_string(K230_IRQ).expect("irq snapshot");
    assert!(!text.trim().is_empty(), "empty irq snapshot");
    for line in text.lines() {
        let (name, source) = line.split_once(" plic_source=").expect("line");
        let source: u32 = source.parse().expect("source number");
        // The machine names the watchdogs `k230-wdt<N>` and the others
        // after the lower-case IRQ name.
        let lower = name.to_lowercase();
        let owner = if lower.starts_with("wdt") {
            format!("k230-{lower}")
        } else {
            lower
        };
        let map = mappings
            .iter()
            .find(|m| m.owner == owner)
            .unwrap_or_else(|| panic!("{owner} is not in the memory map"));
        let (_, _, path) = windows
            .iter()
            .find(|(addr, size, _)| *addr == map.base && *size == map.size)
            .unwrap_or_else(|| panic!("{owner} is not in the devicetree"));
        let node = tree.node_by_path(path).expect("device node");
        assert_eq!(
            irqs(&tree, node),
            [(plic.clone(), vec![source])],
            "{name} at {path}"
        );
    }
}

#[test]
fn k230_has_fixed_memory_and_two_single_cpu_clusters() {
    let tree = k230_board_tree();
    let memory = tree.node_by_path("/memory@0").expect("memory node");
    assert!(!tree.get_bool(memory, "machina,resizable"));
    let reg = tree.reg(memory).expect("memory reg");
    assert_eq!(reg.len(), 1);
    assert_eq!((reg[0].addr, reg[0].size), (0, 0x8000_0000));

    for (cluster, cpu) in
        [("cluster0", "/cpus/cpu@0"), ("cluster1", "/cpus/cpu@1")]
    {
        let core = tree
            .node_by_path(&format!("/cpus/cpu-map/{cluster}/core0"))
            .expect("core");
        let phandle = tree.get_u32(core, "cpu").expect("cpu phandle");
        let target = tree.node_by_phandle(phandle).expect("cpu node");
        assert_eq!(tree.path(target).expect("path"), cpu, "{cluster}");
    }
}
