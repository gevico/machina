//! Tests for the embedded catalog and extra catalog roots.

use std::fs;
use std::path::Path;

use machina_dt::compile;
use machina_dt::DtsInput;
use machina_platform::materialise_embedded;
use machina_platform::HwRoot;

const REAL_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../platform");
const BOARD_SOURCE: &str = "boards/machina/riscv64-ref/riscv64-ref.dts";

fn board_names(root: &HwRoot) -> Vec<String> {
    root.list_boards()
        .unwrap()
        .into_iter()
        .map(|b| b.file.board.name)
        .collect()
}

fn compile_board(root: &Path) -> Vec<u8> {
    let dts = root.join("dts");
    let include = dts.join("include");
    let board = root.join(BOARD_SOURCE);
    let input = DtsInput {
        file: &board,
        fragments: &[],
        include_dirs: &[dts.as_path(), include.as_path()],
        defines: &[],
    };
    compile(&input).unwrap()
}

#[test]
fn embedded_catalog_lists_the_boards_on_disk() {
    let disk = HwRoot::open(REAL_ROOT).unwrap();
    let embedded = HwRoot::embedded();
    assert_eq!(board_names(&embedded), board_names(&disk));
    assert!(board_names(&embedded).contains(&"riscv64-ref".to_owned()));
    let soc_count = |r: &HwRoot| r.list_socs().unwrap().len();
    assert_eq!(soc_count(&embedded), soc_count(&disk));
    let snippets = |r: &HwRoot| {
        let list = r.list_snippets().unwrap();
        list.into_iter().map(|s| s.file.name).collect::<Vec<_>>()
    };
    assert_eq!(snippets(&embedded), snippets(&disk));
}

#[test]
fn materialised_catalog_compiles_like_the_repository() {
    let dir = materialise_embedded().unwrap();
    assert_eq!(dir.parent().unwrap().file_name().unwrap(), "machina");
    let name = dir.file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with("hw-"), "{name}");
    assert_eq!(compile_board(&dir), compile_board(Path::new(REAL_ROOT)),);
}

#[test]
fn materialising_twice_reuses_the_directory() {
    let first = materialise_embedded().unwrap();
    let marker = first.join(BOARD_SOURCE);
    let before = fs::metadata(&marker).unwrap().modified().unwrap();
    let second = materialise_embedded().unwrap();
    assert_eq!(first, second);
    let after = fs::metadata(&marker).unwrap().modified().unwrap();
    assert_eq!(before, after);
}

#[test]
fn embedded_root_reports_its_materialised_directory() {
    let root = HwRoot::embedded();
    assert_eq!(root.dir().unwrap(), materialise_embedded().unwrap());
}
