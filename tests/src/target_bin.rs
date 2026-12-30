//! Locating and building workspace binaries for the same target
//! as this test harness.
//!
//! `cargo test --target <triple>` places test binaries under
//! `<target-dir>/<triple>/<profile>/deps/`, and the workspace
//! binaries built by that same command (for example `machina`,
//! `machina-irdump`) under `<target-dir>/<triple>/<profile>/`.
//! Building them for the host instead fails on Apple Silicon
//! until an AArch64 JIT backend exists, so tests must use the
//! target-local binaries. Without `--target` the layout is
//! unchanged: binaries live in `<target-dir>/<profile>/`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Mutex, OnceLock};

/// Repository root (one level above the `tests/` crate).
pub fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// Executable file name of a workspace binary on this platform.
fn exe_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// Profile directory holding binaries for this harness's target,
/// plus the target triple when the harness runs from a
/// `--target <triple>` layout.
///
/// Harness layout is `<target-dir>/<triple>/<profile>/deps/` with
/// `--target`, and `<target-dir>/<profile>/deps/` without it. The
/// directory above the profile dir is a triple directory exactly
/// when its parent contains Cargo's `CACHEDIR.TAG` marker file,
/// which Cargo writes at the target-dir root. Without `--target`
/// that parent is the workspace, which has no such file.
fn harness_layout() -> Option<(PathBuf, Option<String>)> {
    let exe = std::env::current_exe().ok()?;
    let deps = exe.parent()?;
    let profile = deps.parent()?;
    let root = profile.parent()?;
    // Treat the directory above the profile dir as a target triple
    // only when it sits directly inside the Cargo target directory,
    // identified by the CACHEDIR.TAG file Cargo writes there.
    let in_target_dir = root
        .parent()
        .is_some_and(|parent| parent.join("CACHEDIR.TAG").is_file());
    if in_target_dir {
        let triple = root.file_name().map(|n| n.to_string_lossy().into_owned());
        Some((profile.to_path_buf(), triple))
    } else {
        Some((profile.to_path_buf(), None))
    }
}

/// Target triple this harness was built for, when running under
/// `cargo test --target <triple>`; `None` for plain host runs.
pub fn target_triple() -> Option<String> {
    harness_layout().and_then(|(_, triple)| triple)
}

/// Path of a workspace binary built for this test's target.
pub fn bin_path(name: &str) -> PathBuf {
    match harness_layout() {
        Some((profile, _)) => profile.join(exe_name(name)),
        None => project_root()
            .join("target")
            .join("debug")
            .join(exe_name(name)),
    }
}

/// Path of the `machina` emulator binary for this test's target.
pub fn machina_bin() -> PathBuf {
    bin_path("machina")
}

/// Build the given workspace packages for this test's target.
///
/// Serialises concurrent builds: on Windows multiple linkers
/// cannot write the same `.exe` simultaneously. A poisoned lock
/// (a build panic in another test) must not cascade into
/// unrelated failures, so the guard recovers from poisoning.
pub fn ensure_bins_built(packages: &[&str]) {
    static BUILT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let mut built = BUILT
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let missing: Vec<&str> = packages
        .iter()
        .copied()
        .filter(|pkg| !built.contains(*pkg))
        .collect();
    if missing.is_empty() {
        return;
    }

    let mut cmd = Command::new("cargo");
    cmd.arg("build");
    for package in &missing {
        cmd.arg("-p").arg(package);
    }
    if let Some((_, Some(triple))) = harness_layout() {
        cmd.arg("--target").arg(triple);
    }
    let status = cmd
        .current_dir(project_root())
        .status()
        .expect("cargo build failed");
    assert!(status.success(), "cargo build failed");
    for package in missing {
        built.insert(package.to_string());
    }
}

/// Build the `machina` emulator for this test's target.
pub fn ensure_machina_built() {
    ensure_bins_built(&["machina-emu"]);
}
