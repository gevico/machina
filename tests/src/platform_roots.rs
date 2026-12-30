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

fn write_board(root: &Path, vendor: &str, name: &str) {
    let dir = root.join("boards").join(vendor).join(name);
    fs::create_dir_all(&dir).unwrap();
    let yml = format!(
        "board:\n  name: {name}\n  full_name: Extra root board\n  \
         vendor: {vendor}\n  socs:\n    - name: soc-x\n"
    );
    fs::write(dir.join("board.yml"), yml).unwrap();
}

fn names(root: &HwRoot) -> Vec<String> {
    board_names(root)
}

#[test]
fn extra_root_boards_are_listed_and_resolvable() {
    let extra = tempfile::tempdir().unwrap();
    write_board(extra.path(), "acme", "acme-board");
    let mut root = HwRoot::open(REAL_ROOT).unwrap();
    root.add_root(extra.path()).unwrap();
    assert_eq!(
        names(&root),
        [
            "k230",
            "hetero-demo",
            "loongarch64-ref",
            "riscv64-ref",
            "acme-board"
        ]
    );
    let board = root.board("acme-board").unwrap();
    assert!(board.dir.starts_with(extra.path()));
    let target = root.resolve_target("acme-board/soc-x").unwrap();
    assert_eq!(target.soc, "soc-x");
    // The primary root still resolves its own boards.
    assert!(root.board("riscv64-ref").is_ok());
}

#[test]
fn board_defined_in_two_roots_is_an_error_naming_both() {
    let extra = tempfile::tempdir().unwrap();
    write_board(extra.path(), "acme", "riscv64-ref");
    let mut root = HwRoot::open(REAL_ROOT).unwrap();
    root.add_root(extra.path()).unwrap();
    let err = root.list_boards().unwrap_err().to_string();
    assert!(err.contains("riscv64-ref"), "{err}");
    assert!(err.contains("platform/boards/machina/riscv64-ref"), "{err}");
    assert!(err.contains(&extra.path().display().to_string()), "{err}");
    // A lookup takes the first match and does not scan for clashes.
    let board = root.board("riscv64-ref").unwrap();
    assert!(!board.dir.starts_with(extra.path()));
}

#[test]
fn board_root_env_adds_each_listed_root() {
    let one = tempfile::tempdir().unwrap();
    let two = tempfile::tempdir().unwrap();
    write_board(one.path(), "acme", "board-one");
    write_board(two.path(), "acme", "board-two");
    let list = std::env::join_paths([one.path(), two.path()]).unwrap();
    let saved = std::env::var_os(machina_platform::BOARD_ROOT_ENV);
    std::env::set_var(machina_platform::BOARD_ROOT_ENV, &list);
    let mut root = HwRoot::open(REAL_ROOT).unwrap();
    let added = root.add_roots_from_env();
    match saved {
        Some(value) => {
            std::env::set_var(machina_platform::BOARD_ROOT_ENV, value)
        }
        None => std::env::remove_var(machina_platform::BOARD_ROOT_ENV),
    }
    added.unwrap();
    assert_eq!(
        names(&root),
        [
            "k230",
            "hetero-demo",
            "loongarch64-ref",
            "riscv64-ref",
            "board-one",
            "board-two"
        ]
    );
}

#[test]
fn board_root_list_rejects_a_missing_directory() {
    let extra = tempfile::tempdir().unwrap();
    let missing = extra.path().join("absent");
    let list = std::env::join_paths([extra.path(), missing.as_path()]);
    let mut root = HwRoot::open(REAL_ROOT).unwrap();
    let err = root.add_roots_from_list(&list.unwrap()).unwrap_err();
    assert!(err.to_string().contains("absent"), "{err}");
}
