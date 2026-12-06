//! Regression tests for #76: `-gdb stdio` was accepted at parse time
//! but never wired up to a real RSP transport. Now reject it during
//! argument parsing so users see the failure immediately instead of a
//! misleading "machina: gdb on stdio" line followed by silent drop.

use std::process::Command;

use crate::target_bin::{ensure_machina_built, machina_bin};

#[test]
fn gdb_stdio_is_rejected_at_parse_time() {
    ensure_machina_built();

    let output = Command::new(machina_bin())
        .args(["-gdb", "stdio"])
        .output()
        .expect("failed to spawn machina");

    assert!(
        !output.status.success(),
        "machina should reject -gdb stdio; got success exit",
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("-gdb: stdio transport is not implemented"),
        "expected stdio-not-implemented error in stderr; got: {stderr}",
    );
    assert!(
        !stderr.contains("machina: gdb on stdio"),
        "must not announce a gdb server that never starts; got: {stderr}",
    );
    assert!(
        !stderr.contains("panicked at"),
        "expected friendly error, not panic; got: {stderr}",
    );
}

#[test]
fn gdb_unsupported_transport_is_rejected() {
    ensure_machina_built();

    let output = Command::new(machina_bin())
        .args(["-gdb", "pipe:nope"])
        .output()
        .expect("failed to spawn machina");

    assert!(
        !output.status.success(),
        "machina should reject unknown -gdb transports",
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("-gdb: unsupported"),
        "expected unsupported-transport error; got: {stderr}",
    );
}
