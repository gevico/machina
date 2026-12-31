//! Regression tests for #77: `-m 0` should fail fast with a clear
//! error instead of silently booting the machine with zero bytes of
//! RAM and producing confusing memory access errors later.

use std::process::Command;

use crate::target_bin::{ensure_machina_built, machina_bin};

#[test]
fn ram_zero_is_rejected() {
    ensure_machina_built();

    let output = Command::new(machina_bin())
        .args(["-m", "0"])
        .output()
        .expect("failed to spawn machina");

    assert!(
        !output.status.success(),
        "machina should reject -m 0; got success exit",
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("-m: RAM size must be greater than 0"),
        "expected RAM-size validation error in stderr; got: {stderr}",
    );
}

#[test]
fn ram_zero_with_m_suffix_is_rejected() {
    ensure_machina_built();

    let output = Command::new(machina_bin())
        .args(["-m", "0M"])
        .output()
        .expect("failed to spawn machina");

    assert!(
        !output.status.success(),
        "machina should reject -m 0M; got success exit",
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("-m: RAM size must be greater than 0"),
        "expected RAM-size validation error in stderr; got: {stderr}",
    );
}
