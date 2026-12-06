//! Tests for the memory-versus-device overlap check of board trees.

use std::path::Path;

use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_platform::build_devicetree;
use machina_platform::validate_memory;
use machina_platform::CliFixups;
use machina_platform::HwRoot;
use machina_platform::PlatformError;

const PLATFORM: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../platform");
const OVERLAP_MEMORY: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/platform/validate/overlap-memory.dts"
);
const DISABLED_WINDOW: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/platform/validate/disabled-window.dts"
);

/// The loongarch64-ref memory ranges before the last one add up to this
/// many bytes, and the last one starts at `LA_LAST_ADDR`.
const LA_FIXED_TOTAL: u64 = 0x1fe_f000;
const LA_LAST_ADDR: u64 = 0x201_0000;
/// Start of the interrupt controller window (`/platic@10000000`).
const LA_PCH_PIC: u64 = 0x1000_0000;
/// The largest `-m` whose last range still ends at the controller window.
const LA_MAX_TOTAL: u64 = LA_FIXED_TOTAL + (LA_PCH_PIC - LA_LAST_ADDR);

fn build(
    board: &str,
    memory: Option<u64>,
) -> Result<DeviceTree, PlatformError> {
    let root = HwRoot::open(PLATFORM).expect("open catalog");
    let target = root.resolve_target(board).expect("resolve target");
    let fixups = CliFixups {
        memory_size: memory,
        ..CliFixups::default()
    };
    build_devicetree(&root, &target, &[], &[], &fixups)
}

fn compile_tree(file: &str) -> DeviceTree {
    let input = DtsInput {
        file: Path::new(file),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile dts");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

#[test]
fn boards_built_without_dash_m_pass_validation() {
    for board in ["riscv64-ref", "loongarch64-ref"] {
        let tree =
            build(board, None).unwrap_or_else(|e| panic!("{board}: {e}"));
        let report = validate_memory(&tree).expect("validate");
        assert!(report.memory_ranges > 0, "{board}");
        assert!(report.windows > 0, "{board}");
    }
}

#[test]
fn dash_m_reaching_the_controller_window_is_rejected() {
    let err = build("loongarch64-ref", Some(LA_MAX_TOTAL + 1)).unwrap_err();
    assert!(
        matches!(
            &err,
            PlatformError::MemoryOverlap { memory, other, start, end }
                if memory == "/memory@0"
                    && other == "/platic@10000000"
                    && *start == LA_PCH_PIC
                    && *end == LA_PCH_PIC + 1
        ),
        "{err:?}"
    );
    let text = err.to_string();
    assert!(text.contains("/memory@0"), "{text}");
    assert!(text.contains("/platic@10000000"), "{text}");
    assert!(text.contains("0x10000000..0x10000001"), "{text}");
}

#[test]
fn largest_dash_m_that_fits_is_accepted() {
    let tree = build("loongarch64-ref", Some(LA_MAX_TOTAL)).expect("fits");
    let node = tree.node_by_path("/memory@0").expect("memory node");
    let last = *tree.reg(node).expect("reg").last().expect("range");
    assert_eq!(last.addr + last.size, LA_PCH_PIC);
    validate_memory(&tree).expect("validate");
}

#[test]
fn overlapping_memory_nodes_are_rejected() {
    let tree = compile_tree(OVERLAP_MEMORY);
    let err = validate_memory(&tree).unwrap_err();
    assert!(
        matches!(
            &err,
            PlatformError::MemoryOverlap { memory, other, start, end }
                if memory == "/memory@80000000"
                    && other == "/memory@84000000"
                    && *start == 0x8400_0000
                    && *end == 0x8800_0000
        ),
        "{err:?}"
    );
}

#[test]
fn windows_in_disabled_or_untranslatable_nodes_are_skipped() {
    let tree = compile_tree(DISABLED_WINDOW);
    let report = validate_memory(&tree).expect("validate");
    assert_eq!(report.memory_ranges, 1);
    assert_eq!(report.windows, 0);
    let skipped: Vec<(&str, &str)> = report
        .skipped
        .iter()
        .map(|s| (s.node.as_str(), s.reason.as_str()))
        .collect();
    assert!(
        skipped.contains(&("/serial@80001000", "disabled")),
        "{skipped:?}"
    );
    assert!(skipped.contains(&("/soc", "disabled")), "{skipped:?}");
    assert!(
        skipped
            .iter()
            .any(|(node, reason)| *node == "/bus/timer@80002000"
                && reason.contains("no ranges")),
        "{skipped:?}"
    );
}
