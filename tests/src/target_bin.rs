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

use std::collections::{HashMap, HashSet};
use std::path::{Component, PathBuf};
use std::process::{Command, Stdio};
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

/// Exact executable paths reported by `cargo build --message-format=json`.
fn built_bin_paths() -> &'static Mutex<HashMap<String, PathBuf>> {
    static PATHS: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
    PATHS.get_or_init(Mutex::default)
}

/// Profile directory holding binaries for this harness's target,
/// plus the target triple when the harness runs from a
/// `--target <triple>` layout.
///
/// Walks `current_exe()` ancestors to find Cargo's `CACHEDIR.TAG` marker so
/// both classic `<target-dir>/[<triple>/]<profile>/deps/` and newer
/// build-directory layouts resolve to `<target-dir>/[<triple>/]<profile>/`.
fn harness_layout() -> Option<(PathBuf, Option<String>)> {
    let exe = std::env::current_exe().ok()?;
    let target_dir = exe
        .ancestors()
        .find(|dir| dir.join("CACHEDIR.TAG").is_file())?;
    let rel = exe.strip_prefix(target_dir).ok()?;
    let mut parts = rel.components().filter_map(|c| match c {
        Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
        _ => None,
    });
    let first = parts.next()?;
    if matches!(first.as_str(), "debug" | "release") {
        return Some((target_dir.join(first), None));
    }
    let second = parts.next()?;
    if matches!(second.as_str(), "debug" | "release") {
        return Some((target_dir.join(&first).join(second), Some(first)));
    }
    None
}

/// Target triple this harness was built for, when running under
/// `cargo test --target <triple>`; `None` for plain host runs.
pub fn target_triple() -> Option<String> {
    harness_layout().and_then(|(_, triple)| triple)
}

/// Path of a workspace binary built for this test's target.
pub fn bin_path(name: &str) -> PathBuf {
    if let Some(path) = built_bin_paths()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(name)
        .cloned()
    {
        return path;
    }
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
    cmd.arg("build")
        .arg("--message-format=json-render-diagnostics");
    for package in &missing {
        cmd.arg("-p").arg(package);
    }
    if let Some((profile_dir, triple)) = harness_layout() {
        if profile_dir.file_name().is_some_and(|n| n == "release") {
            cmd.arg("--release");
        }
        if let Some(triple) = triple {
            cmd.arg("--target").arg(triple);
        }
    }
    let output = cmd
        .current_dir(project_root())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .expect("cargo build failed");
    assert!(output.status.success(), "cargo build failed");

    let mut paths = built_bin_paths().lock().unwrap_or_else(|e| e.into_inner());
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if val.get("reason").and_then(|v| v.as_str())
            != Some("compiler-artifact")
        {
            continue;
        }
        let Some(exe) = val.get("executable").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(name) = val
            .get("target")
            .and_then(|t| t.get("name"))
            .and_then(|v| v.as_str())
        else {
            continue;
        };
        paths.insert(name.to_string(), PathBuf::from(exe));
    }

    for package in missing {
        built.insert(package.to_string());
    }
}

/// Build the `machina` emulator for this test's target.
pub fn ensure_machina_built() {
    ensure_bins_built(&["machina-emu"]);
}
