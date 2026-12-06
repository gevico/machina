//! Regression tests for #86: `machina -h` / `--help` should include
//! an Examples section so new users can see how to combine options to
//! start a complete emulation environment.

use std::process::Command;

use crate::target_bin::{ensure_machina_built, machina_bin};

fn run_help(flag: &str) -> String {
    ensure_machina_built();
    let output = Command::new(machina_bin())
        .arg(flag)
        .output()
        .expect("failed to spawn machina");
    assert!(
        output.status.success(),
        "{flag} should exit 0; got {:?}",
        output.status,
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn help_short_flag_includes_examples_section() {
    let stderr = run_help("-h");
    assert!(
        stderr.contains("Examples:"),
        "expected an Examples section in -h output; got: {stderr}",
    );
}

#[test]
fn help_long_flag_includes_examples_section() {
    let stderr = run_help("--help");
    assert!(
        stderr.contains("Examples:"),
        "expected an Examples section in --help output; got: {stderr}",
    );
}

#[test]
fn help_examples_cover_built_in_sbi_disk_network_and_gdb() {
    let stderr = run_help("--help");
    for snippet in [
        "machina -bios builtin -kernel vmlinux",
        "-drive file=rootfs.img",
        "-netdev tap,id=net0,ifname=tap0",
        "-device virtio-net-device,netdev=net0",
        "machina -kernel vmlinux -s -S",
    ] {
        assert!(
            stderr.contains(snippet),
            "expected example to contain `{snippet}`; got: {stderr}",
        );
    }
}
