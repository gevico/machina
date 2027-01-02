//! Tests for the embedded catalog and extra catalog roots.

use std::fs;
use std::path::Path;

use machina_dt::compile;
use machina_dt::DtsInput;
use machina_platform::materialise_embedded;
use machina_platform::HwRoot;

const REAL_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../catalog");
const BOARD_SOURCE: &str = "boards/machina/riscv64-ref/riscv64-ref.dts";

fn board_names(root: &HwRoot) -> Vec<String> {
    root.list_boards()
        .unwrap()
        .into_iter()
        .map(|b| b.file.board.name)
        .collect()
}

fn compile_board(root: &Path) -> Vec<u8> {
    let dts = root.join("socs");
    let include = root.join("include");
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
    assert!(name.starts_with("catalog-"), "{name}");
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
            "aarch64-virt",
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
    let norm = err.replace('\\', "/");
    assert!(err.contains("riscv64-ref"), "{err}");
    assert!(norm.contains("catalog/boards/machina/riscv64-ref"), "{err}");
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
            "aarch64-virt",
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

#[test]
fn standard_search_respects_version_stamp_and_isolated_mode() {
    let _guard = env_lock();
    let saved_data = std::env::var_os(machina_platform::DATADIR_ENV);
    let saved_board = std::env::var_os(machina_platform::BOARD_ROOT_ENV);
    std::env::remove_var(machina_platform::BOARD_ROOT_ENV);

    let sys_dir = tempfile::tempdir().unwrap();
    write_board(sys_dir.path(), "acme", "sys-board");
    fs::write(
        sys_dir.path().join("VERSION"),
        format!("{}\n", machina_platform::catalog_version_stamp()),
    )
    .unwrap();
    std::env::set_var(machina_platform::DATADIR_ENV, sys_dir.path());

    // Matching VERSION selects the installed system catalog.
    let matched = HwRoot::from_standard_search(&[], false).unwrap();
    let roots = matched.list_roots().unwrap();
    assert!(
        roots
            .iter()
            .any(|(o, _)| *o == machina_platform::RootOrigin::System),
        "expected system root in {roots:?}"
    );
    assert!(matched.board("sys-board").is_ok());

    // Isolated mode skips system/env/user roots and uses embedded catalog.
    let iso = HwRoot::from_standard_search(&[], true).unwrap();
    let iso_roots = iso.list_roots().unwrap();
    assert_eq!(iso_roots.len(), 1);
    assert_eq!(iso_roots[0].0, machina_platform::RootOrigin::Embedded);

    // Mismatched VERSION falls back to embedded catalog instead of stale dir.
    fs::write(sys_dir.path().join("VERSION"), "0.0.0-stale\n").unwrap();
    let stale = HwRoot::from_standard_search(&[], false).unwrap();
    let stale_roots = stale.list_roots().unwrap();
    assert!(
        stale_roots
            .iter()
            .all(|(o, _)| *o != machina_platform::RootOrigin::System),
        "stale system root must be skipped: {stale_roots:?}"
    );
    assert!(stale_roots
        .iter()
        .any(|(o, _)| *o == machina_platform::RootOrigin::Embedded));

    restore_env(machina_platform::DATADIR_ENV, saved_data);
    restore_env(machina_platform::BOARD_ROOT_ENV, saved_board);
}

#[test]
fn resolved_board_listing_applies_precedence_and_exports_board() {
    let cli_dir = tempfile::tempdir().unwrap();
    write_board(cli_dir.path(), "acme", "riscv64-ref");
    write_board(cli_dir.path(), "acme", "custom-board");

    let mut root = HwRoot::open(cli_dir.path()).unwrap();
    root.add_root_with_origin(REAL_ROOT, machina_platform::RootOrigin::System)
        .unwrap();

    let resolved = root.list_boards_resolved().unwrap();
    let rv_cli = resolved
        .iter()
        .find(|(b, o, _)| {
            b.file.board.name == "riscv64-ref"
                && *o == machina_platform::RootOrigin::Cli
        })
        .unwrap();
    assert!(!rv_cli.2, "winning cli entry must not be marked overridden");
    let rv_sys = resolved
        .iter()
        .find(|(b, o, _)| {
            b.file.board.name == "riscv64-ref"
                && *o == machina_platform::RootOrigin::System
        })
        .unwrap();
    assert!(rv_sys.2, "shadowed system entry must be marked overridden");
    assert!(resolved.iter().any(|(b, o, overridden)| {
        *o == machina_platform::RootOrigin::System
            && b.file.board.name == "k230"
            && !overridden
    }));

    // Export a real board and verify files + firmware discovery.
    let export_dir = tempfile::tempdir().unwrap();
    let out = export_dir.path().join("my-riscv64");
    let real = HwRoot::open(REAL_ROOT).unwrap();
    real.export_board("riscv64-ref", &out).unwrap();
    assert!(out.join("board.yml").is_file());
    assert!(out.join("riscv64-ref.dts").is_file());
    assert!(real
        .find_firmware("rustsbi-riscv64-machina-fw_dynamic.bin")
        .is_some());
}

#[test]
fn project_overlay_discovery_orders_project_and_target_overlays() {
    let proj = tempfile::tempdir().unwrap();
    let overlays = proj.path().join("overlays");
    fs::create_dir_all(&overlays).unwrap();
    let p_ov = proj.path().join("project.overlay");
    let b_ov = overlays.join("myboard.overlay");
    let bs_ov = overlays.join("myboard_mysoc.overlay");
    let bsv_ov = overlays.join("myboard_mysoc_v2.overlay");
    for f in [&p_ov, &b_ov, &bs_ov, &bsv_ov] {
        fs::write(f, "/ {};\n").unwrap();
    }
    // Picks project.overlay plus the single most specific matching overlay.
    let found = machina_platform::discover_project_overlays(
        proj.path(),
        "myboard",
        Some("mysoc"),
        Some("v2"),
    );
    assert_eq!(found, vec![p_ov.clone(), bsv_ov]);
    let found_soc = machina_platform::discover_project_overlays(
        proj.path(),
        "myboard",
        Some("mysoc"),
        None,
    );
    assert_eq!(found_soc, vec![p_ov.clone(), bs_ov]);
    let found_board = machina_platform::discover_project_overlays(
        proj.path(),
        "myboard",
        None,
        None,
    );
    assert_eq!(found_board, vec![p_ov, b_ov]);
}

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn restore_env(key: &str, value: Option<std::ffi::OsString>) {
    match value {
        Some(v) => std::env::set_var(key, v),
        None => std::env::remove_var(key),
    }
}
