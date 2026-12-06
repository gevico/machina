//! Regression tests for #84: repeated `-bios` arguments must be
//! rejected with a clear error instead of silently letting the later
//! value override the earlier one.

use std::process::Command;

use crate::target_bin::{ensure_machina_built, machina_bin};

fn assert_repeated_bios_rejected(args: &[&str]) {
    ensure_machina_built();

    let output = Command::new(machina_bin())
        .args(args)
        .output()
        .expect("failed to spawn machina");

    assert!(
        !output.status.success(),
        "machina should reject repeated -bios; got success exit for {args:?}",
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("-bios: already specified"),
        "expected repeated-bios rejection in stderr; got: {stderr}",
    );
    assert!(
        !stderr.contains("panicked at"),
        "expected friendly error, not panic; got: {stderr}",
    );
}

#[test]
fn repeated_bios_builtin_then_path_is_rejected() {
    assert_repeated_bios_rejected(&[
        "-bios",
        "builtin",
        "-bios",
        "firmware.bin",
    ]);
}

#[test]
fn repeated_bios_path_then_builtin_is_rejected() {
    assert_repeated_bios_rejected(&[
        "-bios",
        "firmware.bin",
        "-bios",
        "builtin",
    ]);
}

#[test]
fn repeated_bios_two_paths_is_rejected() {
    assert_repeated_bios_rejected(&["-bios", "fw_a.bin", "-bios", "fw_b.bin"]);
}
