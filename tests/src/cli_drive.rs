//! Regression tests for #78: `-drive` only honours `file=<path>`, but
//! other suboptions such as `format=qcow2`, `id=disk0`, and `if=none`
//! used to be silently dropped. Now machina emits a warning for each
//! unsupported suboption so the user knows the request had no effect.

use std::process::Command;

use crate::target_bin::{ensure_machina_built, machina_bin};

/// Pair the `-drive` value with a sentinel `-kernel` arg that fails
/// parse fast, so machina never tries to boot but warnings still land
/// in stderr.
fn run_with_drive(value: &str) -> String {
    ensure_machina_built();

    let output = Command::new(machina_bin())
        .args(["-drive", value, "-kernel", "/no/such/kernel.img"])
        .output()
        .expect("failed to spawn machina");

    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn drive_format_suboption_warns() {
    let stderr = run_with_drive("file=disk.img,format=qcow2");
    assert!(
        stderr.contains("warning") && stderr.contains("-drive format"),
        "expected warning naming format=; got: {stderr}",
    );
    assert!(
        stderr.contains("not implemented"),
        "expected 'not implemented' wording; got: {stderr}",
    );
}

#[test]
fn drive_multiple_unknown_suboptions_each_warn() {
    let stderr = run_with_drive("file=disk.img,format=qcow2,id=disk0,if=none");
    for key in ["format", "id", "if"] {
        assert!(
            stderr.contains(&format!("-drive {key}")),
            "expected per-suboption warning for {key}; got: {stderr}",
        );
    }
}

#[test]
fn drive_file_only_does_not_warn() {
    let stderr = run_with_drive("file=disk.img");
    assert!(
        !stderr.contains("-drive ") || !stderr.contains("not implemented"),
        "file-only -drive should not warn; got: {stderr}",
    );
}

#[test]
fn drive_missing_file_is_rejected() {
    let stderr = run_with_drive("format=qcow2,id=disk0");
    assert!(
        stderr.contains("-drive: missing file=<path>"),
        "expected missing-file error; got: {stderr}",
    );
}
