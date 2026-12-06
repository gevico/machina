//! Tests for machina-dt DTS compilation, fragments and overlays.

use std::path::Path;
use std::path::PathBuf;

use machina_dt::apply_overlays;
use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtError;
use machina_dt::DtsInput;

const COMPILE_DIR: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/compile");

const FREQ_DEFINE: &str = "FREQ=24000000";

fn fixture(name: &str) -> PathBuf {
    Path::new(COMPILE_DIR).join(name)
}

fn compile_main(fragments: &[&Path], include_dirs: &[&Path]) -> DeviceTree {
    let main = fixture("main.dts");
    let input = DtsInput {
        file: main.as_path(),
        fragments,
        include_dirs,
        defines: &[FREQ_DEFINE],
    };
    let dtb = compile(&input).expect("compile main.dts");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

#[test]
fn include_dirs_and_defines_feed_compiled_tree() {
    // board.dtsi lives in inc/ and must be found through include_dirs,
    // not next to main.dts.
    let inc = fixture("inc");
    let tree = compile_main(&[], &[inc.as_path()]);

    let soc = tree.node_by_path("/soc").expect("soc node");
    assert_eq!(tree.get_str(soc, "compatible").unwrap(), "simple-bus");

    let uart = tree.node_by_path("/soc/serial@9000").expect("uart node");
    assert_eq!(tree.get_u32(uart, "freq").unwrap(), 24_000_000);
}

#[test]
fn fragments_override_and_extend_the_main_tree() {
    let inc = fixture("inc");
    let frag = fixture("frag.dts");
    let tree = compile_main(&[frag.as_path()], &[inc.as_path()]);

    let uart = tree.node_by_path("/soc/serial@9000").expect("uart node");
    // Fragments are included after the main file, so the override wins.
    assert_eq!(tree.get_str(uart, "status").unwrap(), "disabled");
    assert!(!tree.is_enabled(uart));
    // Properties from the main file must survive the merge.
    assert_eq!(tree.get_u32(uart, "freq").unwrap(), 24_000_000);

    let extra = tree
        .node_by_path("/soc/extra-device@e000")
        .expect("fragment-added node");
    assert_eq!(tree.get_str(extra, "compatible").unwrap(), "machina,extra");
}

#[test]
fn overlay_sets_property_on_the_base_node() {
    let inc = fixture("inc");
    let base_dtb = {
        let main = fixture("main.dts");
        let input = DtsInput {
            file: main.as_path(),
            fragments: &[],
            include_dirs: &[inc.as_path()],
            defines: &[FREQ_DEFINE],
        };
        compile(&input).expect("compile base tree")
    };

    // compile() runs dtc with -@, which the overlay needs for fixups.
    let overlay_src = fixture("overlay.dts");
    let overlay_input = DtsInput {
        file: overlay_src.as_path(),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let overlay = compile(&overlay_input).expect("compile overlay source");

    let merged = apply_overlays(&base_dtb, &[&overlay]).expect("apply overlay");
    let tree = DeviceTree::from_dtb(&merged).expect("parse merged tree");

    let uart = tree.node_by_path("/soc/serial@9000").expect("uart node");
    assert_eq!(tree.get_u32(uart, "current-speed").unwrap(), 115_200);
    assert_eq!(tree.get_u32(uart, "freq").unwrap(), 24_000_000);
}

#[test]
fn syntax_error_reports_dtc_diagnostics() {
    let bad = fixture("syntax-error.dts");
    let input = DtsInput {
        file: bad.as_path(),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let err = compile(&input).unwrap_err();
    let DtError::ToolFailed { stderr, .. } = &err else {
        panic!("expected a ToolFailed error, got {err}");
    };
    assert!(
        stderr.contains("syntax error") || stderr.contains("syntax-error.dts"),
        "expected dtc diagnostics, got {stderr}"
    );
}

#[test]
fn missing_include_reports_the_include_name() {
    let bad = fixture("missing-include.dts");
    let input = DtsInput {
        file: bad.as_path(),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let err = compile(&input).unwrap_err();
    let DtError::ToolFailed { stderr, .. } = &err else {
        panic!("expected a ToolFailed error, got {err}");
    };
    assert!(
        stderr.contains("missing-board.dtsi"),
        "expected the include name in the error, got {stderr}"
    );
}
