//! Regression tests for #83: `-initrd` should fail fast with a clear
//! error when the file does not exist, instead of deferring the
//! failure to a later boot stage with a confusing message.

use std::process::Command;

use crate::target_bin::{ensure_machina_built, machina_bin};

#[test]
fn initrd_nonexistent_path_fails_fast() {
    ensure_machina_built();

    let bogus = "/this/path/does/not/exist/initrd.img";
    let output = Command::new(machina_bin())
        .args(["-initrd", bogus])
        .output()
        .expect("failed to spawn machina");

    assert!(
        !output.status.success(),
        "machina should reject a missing -initrd path; got success exit",
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("-initrd: file not found"),
        "expected 'file not found' message in stderr; got: {stderr}",
    );
    assert!(
        stderr.contains(bogus),
        "expected the offending path in stderr; got: {stderr}",
    );
    assert!(
        !stderr.contains("panicked at"),
        "expected friendly error, not panic; got: {stderr}",
    );
}
