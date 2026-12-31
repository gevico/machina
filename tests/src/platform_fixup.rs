//! Tests for command-line fixups applied to the devicetree.

use std::collections::BTreeSet;
use std::path::Path;

use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_platform::apply;
use machina_platform::BoardFile;
use machina_platform::CliFixups;
use machina_platform::HwRoot;
use machina_platform::PlatformError;
use machina_platform::SmpRule;

const PLATFORM: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../catalog");
const FIXUP_DTS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/platform/fixup/fixup.dts"
);
const FIXED_MEMORY_DTS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/platform/fixup/fixed-memory.dts"
);

fn board() -> BoardFile {
    HwRoot::open(PLATFORM)
        .expect("open catalog")
        .board("riscv64-ref")
        .expect("riscv64-ref board")
        .file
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

fn fixture() -> DeviceTree {
    compile_tree(Path::new(FIXUP_DTS), &[])
}

fn fixed_memory() -> DeviceTree {
    compile_tree(Path::new(FIXED_MEMORY_DTS), &[])
}

fn riscv64_ref() -> DeviceTree {
    let root = Path::new(PLATFORM);
    let file = root.join("boards/machina/riscv64-ref/riscv64-ref.dts");
    let dts = root.join("socs");
    let include = root.join("include");
    compile_tree(&file, &[dts.as_path(), include.as_path()])
}

fn loongarch64_ref() -> DeviceTree {
    let root = Path::new(PLATFORM);
    let file = root.join("boards/machina/loongarch64-ref/loongarch64-ref.dts");
    let dts = root.join("socs");
    let include = root.join("include");
    compile_tree(&file, &[dts.as_path(), include.as_path()])
}

/// Returns the `(addr, size)` ranges of `/memory@<unit>` after a dtb round
/// trip, so the check reads what the machine will read.
fn memory_ranges(tree: &DeviceTree, path: &str) -> Vec<(u64, u64)> {
    let tree = DeviceTree::from_dtb(&tree.to_dtb()).expect("reparse");
    let node = tree.node_by_path(path).expect("memory node");
    let reg = tree.reg(node).expect("reg");
    reg.iter().map(|r| (r.addr, r.size)).collect()
}

fn smp(n: u32) -> CliFixups {
    CliFixups {
        smp: Some(n),
        ..CliFixups::default()
    }
}

fn memory(size: u64) -> CliFixups {
    CliFixups {
        memory_size: Some(size),
        ..CliFixups::default()
    }
}

fn status(tree: &DeviceTree, path: &str) -> String {
    let node = tree.node_by_path(path).expect("node");
    tree.get_str(node, "status").unwrap_or("okay").to_string()
}

fn exists(tree: &DeviceTree, path: &str) -> bool {
    tree.node_by_path(path).is_some()
}

#[test]
fn smp_below_cpu_count_disables_rest_and_prunes_cpu_map() {
    let mut tree = fixture();
    apply(&mut tree, &default_rule_board(), &smp(3)).expect("apply smp");

    for cpu in ["/cpus/cpu@0", "/cpus/cpu@1", "/cpus/cpu@2"] {
        assert_eq!(status(&tree, cpu), "okay", "{cpu}");
    }
    assert_eq!(status(&tree, "/cpus/cpu@3"), "disabled");
    assert!(exists(&tree, "/cpus/cpu-map/cluster0/core1"));
    assert!(exists(&tree, "/cpus/cpu-map/cluster1/core0"));
    assert!(!exists(&tree, "/cpus/cpu-map/cluster1/core1"));
}

#[test]
fn smp_removes_clusters_left_empty() {
    let mut tree = fixture();
    apply(&mut tree, &default_rule_board(), &smp(1)).expect("apply smp");

    assert_eq!(status(&tree, "/cpus/cpu@0"), "okay");
    for cpu in ["/cpus/cpu@1", "/cpus/cpu@2", "/cpus/cpu@3"] {
        assert_eq!(status(&tree, cpu), "disabled", "{cpu}");
    }
    assert!(exists(&tree, "/cpus/cpu-map/cluster0/core0"));
    assert!(!exists(&tree, "/cpus/cpu-map/cluster0/core1"));
    assert!(!exists(&tree, "/cpus/cpu-map/cluster1"));
}

#[test]
fn smp_equal_to_cpu_count_changes_nothing() {
    // Every backend is present so that only -smp could change the tree.
    let fixups = CliFixups {
        smp: Some(4),
        drives: BTreeSet::from([0, 1]),
        netdevs: BTreeSet::from([0]),
        ..CliFixups::default()
    };
    let mut tree = fixture();
    let before = tree.to_dtb();
    apply(&mut tree, &default_rule_board(), &fixups).expect("apply smp");
    assert!(tree.to_dtb() == before, "smp == cpu count edited the tree");

    // riscv64-ref scales its eight harts: -smp 8 keeps them all when its
    // optional virtio backends are also supplied.
    let mut tree = riscv64_ref();
    let before = tree.to_dtb();
    let mut rv_all = smp(8);
    rv_all.drives.insert(0);
    rv_all.netdevs.insert(0);
    apply(&mut tree, &board(), &rv_all).expect("apply smp");
    assert!(tree.to_dtb() == before, "smp == cpu count edited the tree");
}

#[test]
fn smp_above_cpu_count_is_an_error_naming_both_numbers() {
    let mut tree = riscv64_ref();
    let err = apply(&mut tree, &board(), &smp(9)).unwrap_err();
    assert!(matches!(
        err,
        PlatformError::SmpTooLarge {
            requested: 9,
            available: 8
        }
    ));
    let text = err.to_string();
    assert!(text.contains('9') && text.contains('8'), "{text}");
}

/// The riscv64-ref board with the default `machina.smp` rule: every CPU of
/// the tree is scaled and none is capped.
fn default_rule_board() -> BoardFile {
    board_with_smp(None, None)
}

/// The riscv64-ref board with its `machina.smp` table replaced.
fn board_with_smp(cluster: Option<&str>, max: Option<u32>) -> BoardFile {
    let mut file = board();
    let mut machina = file.machina.take().unwrap_or_default();
    machina.smp = Some(SmpRule {
        cluster: cluster.map(String::from),
        max,
    });
    file.machina = Some(machina);
    file
}

#[test]
fn smp_on_a_named_cluster_leaves_the_other_clusters_alone() {
    let rule = board_with_smp(Some("cluster1"), None);
    let mut tree = fixture();
    apply(&mut tree, &rule, &smp(1)).expect("apply smp");

    for cpu in ["/cpus/cpu@0", "/cpus/cpu@1", "/cpus/cpu@2"] {
        assert_eq!(status(&tree, cpu), "okay", "{cpu}");
    }
    assert_eq!(status(&tree, "/cpus/cpu@3"), "disabled");
    assert!(exists(&tree, "/cpus/cpu-map/cluster0/core0"));
    assert!(exists(&tree, "/cpus/cpu-map/cluster0/core1"));
    assert!(exists(&tree, "/cpus/cpu-map/cluster1/core0"));
    assert!(!exists(&tree, "/cpus/cpu-map/cluster1/core1"));
}

#[test]
fn smp_on_a_named_cluster_is_bounded_by_that_cluster() {
    let rule = board_with_smp(Some("cluster1"), None);
    let mut tree = fixture();
    let before = tree.to_dtb();
    let err = apply(&mut tree, &rule, &smp(3)).unwrap_err();
    assert!(matches!(
        err,
        PlatformError::SmpTooLarge {
            requested: 3,
            available: 2
        }
    ));
    assert!(tree.to_dtb() == before, "failed -smp edited the tree");

    // Every backend is present so that only -smp could change the tree.
    let whole = CliFixups {
        smp: Some(2),
        drives: BTreeSet::from([0, 1]),
        netdevs: BTreeSet::from([0]),
        ..CliFixups::default()
    };
    apply(&mut tree, &rule, &whole).expect("whole cluster");
    assert!(tree.to_dtb() == before, "-smp 2 edited a two-cpu cluster");
}

#[test]
fn smp_max_caps_the_value_below_the_cpus_of_the_tree() {
    let rule = board_with_smp(None, Some(2));
    let mut tree = fixture();
    apply(&mut tree, &rule, &smp(2)).expect("apply smp");
    assert_eq!(status(&tree, "/cpus/cpu@1"), "okay");
    assert_eq!(status(&tree, "/cpus/cpu@2"), "disabled");

    let mut tree = fixture();
    let err = apply(&mut tree, &rule, &smp(3)).unwrap_err();
    assert!(matches!(
        err,
        PlatformError::SmpTooLarge {
            requested: 3,
            available: 2
        }
    ));
}

#[test]
fn smp_rule_naming_a_missing_cluster_or_a_zero_max_is_an_error() {
    let mut tree = fixture();
    let rule = board_with_smp(Some("cluster9"), None);
    let err = apply(&mut tree, &rule, &smp(1)).unwrap_err();
    assert!(matches!(err, PlatformError::InvalidSmpRule { .. }));
    let text = err.to_string();
    assert!(text.contains("riscv64-ref"), "{text}");
    assert!(text.contains("cluster9"), "{text}");

    let rule = board_with_smp(None, Some(0));
    let err = apply(&mut tree, &rule, &smp(1)).unwrap_err();
    assert!(matches!(err, PlatformError::InvalidSmpRule { .. }));
}

#[test]
fn catalog_boards_state_their_smp_rule() {
    assert_eq!(
        board().machina.and_then(|m| m.smp),
        Some(SmpRule {
            cluster: Some(String::from("cluster0")),
            max: Some(8),
        })
    );
    assert_eq!(
        la_board().machina.and_then(|m| m.smp),
        Some(SmpRule {
            cluster: Some(String::from("cluster0")),
            max: Some(4),
        })
    );
}

#[test]
fn resizing_a_resizable_node_survives_a_dtb_round_trip() {
    let mut tree = fixture();
    apply(&mut tree, &board(), &memory(0x2000_0000)).expect("resize");

    let tree = DeviceTree::from_dtb(&tree.to_dtb()).expect("reparse");
    let node = tree.node_by_path("/memory@80000000").expect("memory");
    let reg = tree.reg(node).expect("reg");
    assert_eq!(reg.len(), 1);
    assert_eq!(reg[0].addr, 0x8000_0000);
    assert_eq!(reg[0].size, 0x2000_0000);
}

#[test]
fn resizing_the_reference_board_memory_survives_a_dtb_round_trip() {
    let mut tree = riscv64_ref();
    apply(&mut tree, &board(), &memory(0x4000_0000)).expect("resize");

    let tree = DeviceTree::from_dtb(&tree.to_dtb()).expect("reparse");
    let node = tree.node_by_path("/memory@80000000").expect("memory");
    let reg = tree.reg(node).expect("reg");
    assert_eq!(reg.len(), 1);
    assert_eq!(reg[0].addr, 0x8000_0000);
    assert_eq!(reg[0].size, 0x4000_0000);
}

/// Ranges of `/memory@0` on the loongarch64-ref board: RAM minus the
/// windows the device models claim. `-m` keeps the first three.
const LA_FIXED: [(u64, u64); 3] = [
    (0x0, 0x8000),
    (0x1_8000, 0xfe_8000),
    (0x100_1000, 0xff_f000),
];
const LA_LAST_ADDR: u64 = 0x201_0000;
const LA_DEFAULT_TOTAL: u64 = 0x3fd_f000;
const LA_FIXED_TOTAL: u64 = 0x1fe_f000;

fn la_board() -> BoardFile {
    HwRoot::open(PLATFORM)
        .expect("open catalog")
        .board("loongarch64-ref")
        .expect("loongarch64-ref board")
        .file
}

#[test]
fn memory_size_resizes_the_last_range_of_a_multi_range_node() {
    let mut tree = loongarch64_ref();
    assert_eq!(
        memory_ranges(&tree, "/memory@0")
            .iter()
            .map(|r| r.1)
            .sum::<u64>(),
        LA_DEFAULT_TOTAL
    );
    let asked = 0x800_0000;
    apply(&mut tree, &la_board(), &memory(asked)).expect("resize");

    let ranges = memory_ranges(&tree, "/memory@0");
    assert_eq!(ranges.len(), 4);
    assert_eq!(ranges[..3], LA_FIXED);
    assert_eq!(ranges[3], (LA_LAST_ADDR, asked - LA_FIXED_TOTAL));
    assert_eq!(ranges.iter().map(|r| r.1).sum::<u64>(), asked);
}

#[test]
fn memory_size_equal_to_the_total_of_a_multi_range_node_is_a_no_op() {
    let mut tree = loongarch64_ref();
    apply(&mut tree, &la_board(), &smp(1)).expect("one cpu");
    let before = tree.to_dtb();
    apply(&mut tree, &la_board(), &memory(LA_DEFAULT_TOTAL)).expect("same");
    assert_eq!(tree.to_dtb(), before);
}

#[test]
fn memory_size_just_above_the_fixed_ranges_leaves_one_byte_in_the_last() {
    let mut tree = loongarch64_ref();
    apply(&mut tree, &la_board(), &memory(LA_FIXED_TOTAL + 1)).expect("min");
    let ranges = memory_ranges(&tree, "/memory@0");
    assert_eq!(ranges[3], (LA_LAST_ADDR, 1));
}

#[test]
fn memory_size_not_above_the_fixed_ranges_is_an_error() {
    for asked in [LA_FIXED_TOTAL, 0x1000, 0] {
        let mut tree = loongarch64_ref();
        apply(&mut tree, &la_board(), &smp(1)).expect("one cpu");
        let before = tree.to_dtb();
        let err = apply(&mut tree, &la_board(), &memory(asked)).unwrap_err();
        assert!(
            matches!(
                err,
                PlatformError::MemoryTooSmall { requested, fixed, .. }
                    if requested == asked && fixed == LA_FIXED_TOTAL
            ),
            "{err:?}"
        );
        let text = err.to_string();
        assert!(text.contains("/memory@0"), "{text}");
        assert!(text.contains(&format!("{asked:#x}")), "{text}");
        assert!(text.contains("0x1fef000"), "{text}");
        assert_eq!(tree.to_dtb(), before, "-m {asked:#x} edited the tree");
    }
}

#[test]
fn memory_size_on_a_single_range_node_sets_that_range() {
    for asked in [0x100_0000, 0x4000_0000] {
        let mut tree = riscv64_ref();
        apply(&mut tree, &board(), &memory(asked)).expect("resize");
        assert_eq!(
            memory_ranges(&tree, "/memory@80000000"),
            [(0x8000_0000, asked)]
        );
    }
    let mut tree = riscv64_ref();
    let err = apply(&mut tree, &board(), &memory(0)).unwrap_err();
    assert!(matches!(
        err,
        PlatformError::MemoryTooSmall { fixed: 0, .. }
    ));
}

#[test]
fn resizing_a_fixed_node_is_an_error() {
    let mut tree = fixed_memory();
    let before = tree.to_dtb();
    let err = apply(&mut tree, &board(), &memory(0x1000_0000)).unwrap_err();
    assert!(matches!(
        err,
        PlatformError::MemoryNotResizable {
            tree_size: 0x800_0000,
            requested: 0x1000_0000,
            ..
        }
    ));
    let text = err.to_string();
    assert!(text.contains("/memory@80000000"), "{text}");
    assert!(text.contains("0x8000000") && text.contains("0x10000000"));
    assert_eq!(tree.to_dtb(), before);
}

#[test]
fn repeating_the_size_of_a_fixed_node_is_a_no_op() {
    let mut tree = fixed_memory();
    let before = tree.to_dtb();
    apply(&mut tree, &board(), &memory(0x800_0000)).expect("same size");
    assert_eq!(tree.to_dtb(), before);
}

#[test]
fn backendless_drive_and_netdev_nodes_are_disabled() {
    let mut tree = fixture();
    let fixups = CliFixups {
        drives: BTreeSet::from([1]),
        ..CliFixups::default()
    };
    apply(&mut tree, &board(), &fixups).expect("apply backends");

    assert_eq!(status(&tree, "/soc/disk@1000"), "disabled");
    assert_eq!(status(&tree, "/soc/disk@2000"), "okay");
    assert_eq!(status(&tree, "/soc/net@3000"), "disabled");

    let mut tree = fixture();
    let fixups = CliFixups {
        drives: BTreeSet::from([0, 1]),
        netdevs: BTreeSet::from([0]),
        ..CliFixups::default()
    };
    apply(&mut tree, &board(), &fixups).expect("apply backends");
    assert_eq!(status(&tree, "/soc/disk@1000"), "okay");
    assert_eq!(status(&tree, "/soc/net@3000"), "okay");
}

#[test]
fn applying_the_fixups_twice_is_idempotent() {
    let fixups = CliFixups {
        smp: Some(2),
        memory_size: Some(0x4000_0000),
        cpu_model: None,
        drives: BTreeSet::from([0]),
        netdevs: BTreeSet::new(),
    };
    let mut tree = fixture();
    apply(&mut tree, &default_rule_board(), &fixups).expect("first apply");
    let once = tree.to_dtb();
    apply(&mut tree, &default_rule_board(), &fixups).expect("second apply");
    assert_eq!(tree.to_dtb(), once);
    assert_eq!(status(&tree, "/cpus/cpu@2"), "disabled");
    assert!(!exists(&tree, "/cpus/cpu-map/cluster1"));
}
