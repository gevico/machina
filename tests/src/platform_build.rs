//! Tests for building a board devicetree from the catalog.

use std::fs;
use std::path::{Path, PathBuf};

use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_dt::NodeId;
use machina_platform::build_devicetree;
use machina_platform::CliFixups;
use machina_platform::HwRoot;
use machina_platform::PlatformError;
use machina_platform::ResolvedTarget;

const PLATFORM: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../catalog");
const SNAPSHOT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/boards/riscv64-ref_default.dts"
);
const SERIAL_OFF: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/platform/build/serial-off.dts"
);

/// Nodes the board source adds on top of the generator snapshot.
const BOARD_ONLY_NODES: [&str; 4] =
    ["/__symbols__", "/aliases", "/cpus/cpu-map", "/soc/rom@1000"];

const UART: &str = "/soc/serial@10000000";

fn real() -> HwRoot {
    HwRoot::open(PLATFORM).expect("open catalog")
}

fn target(root: &HwRoot) -> ResolvedTarget {
    root.resolve_target("riscv64-ref").expect("resolve target")
}

fn build(
    snippets: &[&str],
    overlays: &[PathBuf],
    fixups: &CliFixups,
) -> Result<DeviceTree, PlatformError> {
    let root = real();
    build_devicetree(&root, &target(&root), snippets, overlays, fixups)
}

fn collect_paths(tree: &DeviceTree, node: NodeId, out: &mut Vec<String>) {
    let path = tree.path(node).expect("node path").to_string();
    // A hart disabled by -smp stays in the tree; the snapshot has no node
    // for it.
    if BOARD_ONLY_NODES.contains(&path.as_str()) || !tree.is_enabled(node) {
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

fn snapshot_tree() -> DeviceTree {
    let input = DtsInput {
        file: Path::new(SNAPSHOT),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile snapshot");
    DeviceTree::from_dtb(&dtb).expect("parse snapshot")
}

fn bootargs(tree: &DeviceTree) -> Option<String> {
    let chosen = tree.node_by_path("/chosen")?;
    tree.get_str(chosen, "bootargs").ok().map(str::to_owned)
}

fn uart_status(tree: &DeviceTree) -> Option<String> {
    let uart = tree.node_by_path(UART).expect("uart node");
    tree.get_str(uart, "status").ok().map(str::to_owned)
}

fn copy_dir_all(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("create catalog subdir");
    for entry in fs::read_dir(src).expect("read catalog subdir") {
        let entry = entry.expect("catalog entry");
        let ty = entry.file_type().expect("entry file type");
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &dst_path);
        } else {
            fs::copy(entry.path(), &dst_path).expect("copy catalog file");
        }
    }
}

/// A catalog whose `snippets/` is private to the test and whose boards,
/// SoCs and dts directories are copied from the real ones.
fn temp_catalog(dir: &Path) -> HwRoot {
    for sub in ["boards", "socs", "include"] {
        copy_dir_all(&Path::new(PLATFORM).join(sub), &dir.join(sub));
    }
    fs::create_dir(dir.join("snippets")).expect("create snippets");
    HwRoot::open(dir).expect("open temp catalog")
}

/// Compiles `serial-off.dts` into a `.dtbo` file at `path`.
fn write_serial_off_dtbo(path: &Path) {
    let input = DtsInput {
        file: Path::new(SERIAL_OFF),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    fs::write(path, compile(&input).expect("compile overlay"))
        .expect("write dtbo");
}

#[test]
fn board_node_set_matches_the_snapshot() {
    let tree = build(&[], &[], &CliFixups::default()).expect("build");
    assert_eq!(node_paths(&tree), node_paths(&snapshot_tree()));
    assert_eq!(bootargs(&tree), None);
    assert_eq!(uart_status(&tree), None);
}

#[test]
fn snippet_source_overlay_changes_the_tree() {
    let tree =
        build(&["boot-quiet"], &[], &CliFixups::default()).expect("build");
    assert_eq!(bootargs(&tree).as_deref(), Some("quiet loglevel=3"));
    assert_eq!(
        node_paths(&tree),
        node_paths(&snapshot_tree()),
        "a snippet that only sets a property adds no node"
    );
}

#[test]
fn snippet_dtbo_overlay_changes_the_tree() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = temp_catalog(dir.path());
    let snippet = dir.path().join("snippets/serial-off");
    fs::create_dir(&snippet).expect("create snippet");
    fs::write(
        snippet.join("snippet.yml"),
        "name: serial-off\nappend:\n  overlays:\n    - serial-off.dtbo\n",
    )
    .expect("write snippet.yml");
    write_serial_off_dtbo(&snippet.join("serial-off.dtbo"));

    let target = target(&root);
    let tree = build_devicetree(
        &root,
        &target,
        &["serial-off"],
        &[],
        &CliFixups::default(),
    )
    .expect("build");
    assert_eq!(uart_status(&tree).as_deref(), Some("disabled"));
}

#[test]
fn extra_overlays_follow_the_source_versus_dtbo_rule() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dtbo = dir.path().join("serial-off.dtbo");
    write_serial_off_dtbo(&dtbo);
    let source = dir.path().join("args.dtsi");
    fs::write(&source, "/ { chosen { bootargs = \"debug\"; }; };\n")
        .expect("write source overlay");

    let tree = build(&["boot-quiet"], &[source, dtbo], &CliFixups::default())
        .expect("build");
    // The caller's source comes after the snippet and wins.
    assert_eq!(bootargs(&tree).as_deref(), Some("debug"));
    assert_eq!(uart_status(&tree).as_deref(), Some("disabled"));
}

#[test]
fn unknown_snippet_names_the_snippet() {
    let err = build(&["no-such-snippet"], &[], &CliFixups::default())
        .expect_err("unknown snippet");
    assert!(matches!(err, PlatformError::UnknownSnippet { .. }));
    assert!(err.to_string().contains("no-such-snippet"), "{err}");
}

#[test]
fn missing_overlay_file_names_the_path() {
    let missing = PathBuf::from("/nonexistent/machina/extra.dtbo");
    let err = build(&[], &[missing], &CliFixups::default())
        .expect_err("missing overlay");
    assert!(matches!(err, PlatformError::OverlayMissing { .. }));
    assert!(err.to_string().contains("/nonexistent/machina/extra.dtbo"));
}

#[test]
fn snippet_naming_a_missing_overlay_names_the_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = temp_catalog(dir.path());
    let snippet = dir.path().join("snippets/broken");
    fs::create_dir(&snippet).expect("create snippet");
    fs::write(
        snippet.join("snippet.yml"),
        "name: broken\nappend:\n  overlays:\n    - gone.overlay\n",
    )
    .expect("write snippet.yml");

    let target = target(&root);
    let err = build_devicetree(
        &root,
        &target,
        &["broken"],
        &[],
        &CliFixups::default(),
    )
    .expect_err("missing overlay");
    assert!(err.to_string().contains("gone.overlay"), "{err}");
}

#[test]
fn unsupported_overlay_extension_names_the_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("extra.txt");
    fs::write(&file, "").expect("write file");
    let err =
        build(&[], &[file], &CliFixups::default()).expect_err("bad extension");
    assert!(matches!(err, PlatformError::OverlayKind { .. }));
    assert!(err.to_string().contains("extra.txt"), "{err}");
}

#[test]
fn missing_board_source_names_the_path() {
    let root = real();
    let mut target = target(&root);
    target.variant = Some(String::from("nosuch"));
    let err = build_devicetree(&root, &target, &[], &[], &CliFixups::default())
        .expect_err("missing board source");
    assert!(matches!(err, PlatformError::BoardSourceMissing { .. }));
    assert!(err.to_string().contains("riscv64-ref_nosuch.dts"), "{err}");
}

#[test]
fn smp_and_snippet_produce_both_effects() {
    let fixups = CliFixups {
        smp: Some(2),
        ..CliFixups::default()
    };
    let tree = build(&["boot-quiet"], &[], &fixups).expect("build");
    assert_eq!(bootargs(&tree).as_deref(), Some("quiet loglevel=3"));
    assert_eq!(enabled_cpus(&tree), 2);
}

/// Counts the `/cpus/cpu@N` nodes the tree leaves enabled.
fn enabled_cpus(tree: &DeviceTree) -> usize {
    let cpus = tree.node_by_path("/cpus").expect("cpus");
    tree.children(cpus)
        .expect("children")
        .iter()
        .filter(|c| tree.name(**c).is_ok_and(|n| n.starts_with("cpu@")))
        .filter(|c| tree.get_str(**c, "status").ok() != Some("disabled"))
        .count()
}

#[test]
fn a_build_without_smp_enables_exactly_one_cpu_on_every_board() {
    let root = real();
    for board in ["riscv64-ref", "loongarch64-ref"] {
        let target = root.resolve_target(board).expect("resolve target");
        let tree =
            build_devicetree(&root, &target, &[], &[], &CliFixups::default())
                .expect("build");
        assert_eq!(enabled_cpus(&tree), 1, "{board}");
    }
}
