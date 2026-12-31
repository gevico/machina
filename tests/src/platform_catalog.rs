//! Tests for the machina-platform board and SoC catalog.

use machina_platform::{HwRoot, PlatformError};

const REAL_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../catalog");
const MALFORMED_ROOT: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/platform/malformed");
const VARIANT_ROOT: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/platform/variants");

fn real() -> HwRoot {
    HwRoot::open(REAL_ROOT).unwrap()
}

#[test]
fn lists_riscv64_ref_board() {
    let boards = real().list_boards().unwrap();
    let b = boards
        .iter()
        .find(|b| b.file.board.name == "riscv64-ref")
        .expect("riscv64-ref board");
    assert_eq!(b.file.board.vendor, "machina");
    assert_eq!(b.file.board.socs[0].name, "ref-rv64");
    let machina = b.file.machina.as_ref().unwrap();
    assert_eq!(machina.aliases, ["riscv64"]);
}

#[test]
fn lists_ref_rv64_soc() {
    let socs = real().list_socs().unwrap();
    let soc = socs
        .iter()
        .flat_map(|s| &s.file.family)
        .flat_map(|f| &f.series)
        .flat_map(|s| &s.socs)
        .find(|s| s.name == "ref-rv64")
        .expect("ref-rv64 soc");
    assert_eq!(soc.cpuclusters[0].name, "cluster0");
}

#[test]
fn lists_snippets() {
    let root = HwRoot::open(VARIANT_ROOT).unwrap();
    let snippets = root.list_snippets().unwrap();
    assert_eq!(snippets.len(), 1);
    assert_eq!(snippets[0].file.name, "extra-uart");
    let overlays = &snippets[0].file.append.as_ref().unwrap().overlays;
    assert_eq!(overlays, &["extra-uart.overlay", "extra-uart.dtbo"]);
}

#[test]
fn missing_catalog_directories_list_empty() {
    let root = HwRoot::open(MALFORMED_ROOT).unwrap();
    assert!(root.list_socs().unwrap().is_empty());
    assert!(root.list_snippets().unwrap().is_empty());
}

#[test]
fn looks_up_board_by_name() {
    let b = real().board("riscv64-ref").unwrap();
    assert!(b.dir.ends_with("boards/machina/riscv64-ref"));
}

#[test]
fn resolves_board_only_to_first_soc() {
    let t = real().resolve_target("riscv64-ref").unwrap();
    assert_eq!(t.board.file.board.name, "riscv64-ref");
    assert_eq!(t.soc, "ref-rv64");
    assert_eq!(t.variant, None);
}

#[test]
fn resolves_explicit_soc() {
    let t = real().resolve_target("riscv64-ref/ref-rv64").unwrap();
    assert_eq!(t.soc, "ref-rv64");
    assert_eq!(t.variant, None);
}

#[test]
fn resolves_explicit_variant() {
    let root = HwRoot::open(VARIANT_ROOT).unwrap();
    let t = root.resolve_target("variant-board/soc-a/smp").unwrap();
    assert_eq!(t.soc, "soc-a");
    assert_eq!(t.variant.as_deref(), Some("smp"));
    let t = root.resolve_target("variant-board/soc-b").unwrap();
    assert_eq!(t.soc, "soc-b");
}

#[test]
fn unknown_board_names_the_board() {
    let err = real().resolve_target("nope/ref-rv64").unwrap_err();
    assert!(matches!(err, PlatformError::UnknownBoard { .. }));
    let msg = err.to_string();
    assert!(msg.contains("unknown board 'nope'"), "{msg}");
}

#[test]
fn unknown_soc_names_the_soc() {
    let err = real().resolve_target("riscv64-ref/nosoc").unwrap_err();
    assert!(matches!(err, PlatformError::UnknownSoc { .. }));
    let msg = err.to_string();
    assert!(msg.contains("unknown soc 'nosoc'"), "{msg}");
    assert!(msg.contains("riscv64-ref"), "{msg}");
}

#[test]
fn unknown_variant_names_the_variant() {
    let err = real()
        .resolve_target("riscv64-ref/ref-rv64/novar")
        .unwrap_err();
    assert!(matches!(err, PlatformError::UnknownVariant { .. }));
    let msg = err.to_string();
    assert!(msg.contains("unknown variant 'novar'"), "{msg}");
}

#[test]
fn malformed_target_is_rejected() {
    let r = real();
    assert!(matches!(
        r.resolve_target("a/b/c/d").unwrap_err(),
        PlatformError::InvalidTarget { .. }
    ));
    assert!(matches!(
        r.resolve_target("riscv64-ref//x").unwrap_err(),
        PlatformError::InvalidTarget { .. }
    ));
}

#[test]
fn malformed_yml_error_names_the_file() {
    let root = HwRoot::open(MALFORMED_ROOT).unwrap();
    let err = root.list_boards().unwrap_err();
    assert!(matches!(err, PlatformError::Parse { .. }));
    let msg = err.to_string().replace('\\', "/");
    assert!(msg.contains("boards/test/malformed/board.yml"), "{msg}");
}

#[test]
fn opening_missing_root_names_the_path() {
    let err = HwRoot::open("/nonexistent/machina-platform").unwrap_err();
    assert!(err.to_string().contains("/nonexistent/machina-platform"));
}
