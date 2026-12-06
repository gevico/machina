//! Locating and building workspace binaries for the same target
//! as this test harness.
//!
//! `cargo test --target x86_64-apple-darwin` places test binaries
//! under `target/x86_64-apple-darwin/debug/deps/`, and the
//! workspace binaries built by that same command (for example
//! `machina`, `machina-irdump`) under
//! `target/x86_64-apple-darwin/debug/`. Building them for the
//! host instead fails on Apple Silicon until an AArch64 JIT
//! backend exists, so tests must use the target-local binaries.
//! Without `--target` the layout is unchanged: binaries live in
//! `target/debug/`.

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
/// Harness layout is `<target-root>/<profile>/deps/<harness>`
/// with `--target`, and `<target-root>/<profile>/deps/` directly
/// under the workspace `target` directory without it.
fn harness_layout() -> Option<(PathBuf, Option<String>)> {
    let exe = std::env::current_exe().ok()?;
    let deps = exe.parent()?;
    let profile = deps.parent()?;
    let root = profile.parent()?;
    // Only treat the directory above the profile dir as a target
    // triple when it sits directly under the conventional
    // workspace `target` directory.
    let under_target = root
        .parent()
        .and_then(|p| p.file_name())
        .map_or(false, |name| name == "target");
    if under_target {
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
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = LOCK
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let mut cmd = Command::new("cargo");
    cmd.arg("build");
    for package in packages {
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
}

/// Build the `machina` emulator for this test's target.
pub fn ensure_machina_built() {
    ensure_bins_built(&["machina-emu"]);
}
