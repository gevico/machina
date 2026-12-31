//! Integration tests for machina-irdump --emit-bin and machina-irbackend.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use crate::target_bin::{bin_path, ensure_bins_built, project_root};

fn guest_elf() -> PathBuf {
    project_root().join("tests/firmware/sbi_smoke.elf")
}

fn tmp_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(name)
}

/// Build both tools before running tests.
fn ensure_built() {
    ensure_bins_built(&["machina-irdump", "machina-irbackend"]);
}

#[test]
fn irdump_emit_bin_produces_file() {
    ensure_built();
    let tmp = tmp_path("tcg-test-irdump.tcgir");
    let _ = fs::remove_file(&tmp);

    let status = Command::new(bin_path("machina-irdump"))
        .args([
            guest_elf().to_str().unwrap(),
            "--emit-bin",
            tmp.to_str().unwrap(),
            "--count",
            "2",
        ])
        .status()
        .expect("machina-irdump failed to run");
    assert!(status.success(), "machina-irdump exited with error");

    let data = fs::read(&tmp).expect("output file missing");
    // Verify magic header
    assert!(data.len() > 20, "file too small");
    assert_eq!(&data[..4], b"TCIR");

    let _ = fs::remove_file(&tmp);
}

#[test]
fn irbackend_hex_dump() {
    ensure_built();
    let tmp_ir = tmp_path("tcg-test-irbackend.tcgir");
    let _ = fs::remove_file(&tmp_ir);

    // Generate IR
    let status = Command::new(bin_path("machina-irdump"))
        .args([
            guest_elf().to_str().unwrap(),
            "--emit-bin",
            tmp_ir.to_str().unwrap(),
            "--count",
            "1",
        ])
        .status()
        .expect("machina-irdump failed");
    assert!(status.success());

    // Run backend
    let output = Command::new(bin_path("machina-irbackend"))
        .arg(&tmp_ir)
        .output()
        .expect("machina-irbackend failed");
    assert!(
        output.status.success(),
        "machina-irbackend failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    // Should contain hex dump lines like "0000:  xx xx ..."
    assert!(
        stdout.contains("0000:"),
        "expected hex dump output, got: {stdout}"
    );

    let _ = fs::remove_file(&tmp_ir);
}

#[test]
fn irbackend_raw_output() {
    ensure_built();
    let tmp_ir = tmp_path("tcg-test-irbackend-raw.tcgir");
    let tmp_bin = tmp_path("tcg-test-irbackend-raw.bin");
    let _ = fs::remove_file(&tmp_ir);
    let _ = fs::remove_file(&tmp_bin);

    // Generate IR
    let status = Command::new(bin_path("machina-irdump"))
        .args([
            guest_elf().to_str().unwrap(),
            "--emit-bin",
            tmp_ir.to_str().unwrap(),
            "--count",
            "1",
        ])
        .status()
        .expect("machina-irdump failed");
    assert!(status.success());

    // Run backend with --raw -o
    let status = Command::new(bin_path("machina-irbackend"))
        .args([
            tmp_ir.to_str().unwrap(),
            "--raw",
            "-o",
            tmp_bin.to_str().unwrap(),
        ])
        .status()
        .expect("machina-irbackend failed");
    assert!(status.success());

    let data = fs::read(&tmp_bin).expect("raw output missing");
    assert!(!data.is_empty(), "raw output should not be empty");

    let _ = fs::remove_file(&tmp_ir);
    let _ = fs::remove_file(&tmp_bin);
}

/// Spawn one of the IR tools with a single dummy positional plus the
/// supplied option set, capturing stdout+stderr. Used by the
/// friendly-error tests below: the tools must reject malformed input
/// with a non-zero exit and a clear message, never with a panic.
fn run_tool_args(name: &str, extra_args: &[&str]) -> (bool, String) {
    ensure_built();
    let mut cmd = Command::new(bin_path(name));
    cmd.arg("dummy.elf");
    cmd.args(extra_args);
    let out = cmd.output().expect("failed to spawn tool");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    (out.status.success(), combined)
}

fn assert_friendly_error(name: &str, args: &[&str], must_contain: &[&str]) {
    let (success, combined) = run_tool_args(name, args);
    assert!(
        !success,
        "{name} must reject {args:?}; got success exit\n{combined}",
    );
    assert!(
        !combined.contains("panicked at"),
        "{name} must not panic on {args:?}\n{combined}",
    );
    for needle in must_contain {
        assert!(
            combined.contains(needle),
            "{name} {args:?}: expected `{needle}` in output\n{combined}",
        );
    }
}

#[test]
fn irdump_missing_value_for_arch_is_friendly() {
    assert_friendly_error(
        "machina-irdump",
        &["--arch"],
        &["--arch requires argument"],
    );
}

#[test]
fn irdump_missing_value_for_output_is_friendly() {
    assert_friendly_error("machina-irdump", &["-o"], &["-o requires argument"]);
}

#[test]
fn irdump_missing_value_for_emit_bin_is_friendly() {
    assert_friendly_error(
        "machina-irdump",
        &["--emit-bin"],
        &["--emit-bin requires argument"],
    );
}

#[test]
fn irdump_invalid_count_is_friendly() {
    assert_friendly_error(
        "machina-irdump",
        &["--count", "not-a-number"],
        &["invalid --count", "not-a-number"],
    );
}

#[test]
fn irdump_invalid_start_is_friendly() {
    assert_friendly_error(
        "machina-irdump",
        &["--start", "ZZZ"],
        &["invalid --start", "ZZZ"],
    );
}

#[test]
fn irdump_invalid_max_insns_is_friendly() {
    assert_friendly_error(
        "machina-irdump",
        &["--max-insns", "abc"],
        &["invalid --max-insns", "abc"],
    );
}

#[test]
fn irdump_unknown_option_is_friendly() {
    assert_friendly_error(
        "machina-irdump",
        &["--no-such-flag"],
        &["unknown option: --no-such-flag"],
    );
}

#[test]
fn irbackend_missing_output_value_is_friendly() {
    assert_friendly_error(
        "machina-irbackend",
        &["-o"],
        &["-o requires argument"],
    );
}

#[test]
fn irbackend_unknown_option_is_friendly() {
    assert_friendly_error(
        "machina-irbackend",
        &["--no-such-flag"],
        &["unknown option: --no-such-flag"],
    );
}

#[test]
fn irbackend_multiple_tbs() {
    ensure_built();
    let tmp_ir = tmp_path("tcg-test-irbackend-multi.tcgir");
    let _ = fs::remove_file(&tmp_ir);

    // Generate 5 TBs
    let status = Command::new(bin_path("machina-irdump"))
        .args([
            guest_elf().to_str().unwrap(),
            "--emit-bin",
            tmp_ir.to_str().unwrap(),
            "--count",
            "5",
        ])
        .status()
        .expect("machina-irdump failed");
    assert!(status.success());

    let output = Command::new(bin_path("machina-irbackend"))
        .arg(&tmp_ir)
        .output()
        .expect("machina-irbackend failed");
    assert!(
        output.status.success(),
        "machina-irbackend failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    // Should report loading 5 TBs
    assert!(
        stderr.contains("loaded 5 TB(s)"),
        "expected 5 TBs loaded, got: {stderr}"
    );

    let _ = fs::remove_file(&tmp_ir);
}

fn ensure_machina_built() {
    ensure_bins_built(&["machina-emu"]);
}

#[test]
fn task84_loongarch_rejects_unsupported_gdb_options() {
    ensure_machina_built();

    for args in [
        ["-M", "loongarch64-ref", "-S"].as_slice(),
        ["-M", "loongarch64-ref", "-gdb", "tcp::0"].as_slice(),
    ] {
        let output = Command::new(bin_path("machina"))
            .args(args)
            .current_dir(project_root())
            .output()
            .expect("machina process failed to start");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(
            !output.status.success(),
            "loongarch64-ref GDB option must be rejected; args={args:?}\n{combined}"
        );
        assert!(
            combined.contains("loongarch64-ref does not support -S or -gdb"),
            "missing LoongArch GDB rejection message; args={args:?}\n{combined}"
        );
    }
}

#[test]
fn task87_loongarch_rejects_unsupported_monitor_options() {
    ensure_machina_built();

    let output = Command::new(bin_path("machina"))
        .args(["-M", "loongarch64-ref", "-monitor", "tcp:127.0.0.1:0"])
        .current_dir(project_root())
        .output()
        .expect("machina process failed to start");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        !output.status.success(),
        "loongarch64-ref monitor option must be rejected\n{combined}"
    );
    assert!(
        combined.contains("loongarch64-ref does not support -monitor"),
        "missing LoongArch monitor rejection message\n{combined}"
    );
}

#[test]
fn loongarch_ref_machine_name_is_listed_and_old_virt_name_is_rejected() {
    ensure_machina_built();

    let list = Command::new(bin_path("machina"))
        .args(["-M", "?"])
        .current_dir(project_root())
        .output()
        .expect("machina process failed to start");
    let listed = format!(
        "{}{}",
        String::from_utf8_lossy(&list.stdout),
        String::from_utf8_lossy(&list.stderr),
    );
    assert!(list.status.success(), "machine list failed\n{listed}");
    assert!(
        listed.contains("loongarch64-ref"),
        "LoongArch reference machine must be listed\n{listed}"
    );
    assert!(
        !listed.contains("loongarch64-virt"),
        "old virt-facing machine name must not be advertised\n{listed}"
    );

    let old = Command::new(bin_path("machina"))
        .args(["-M", "loongarch64-virt", "-bios", "none"])
        .current_dir(project_root())
        .output()
        .expect("machina process failed to start");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&old.stdout),
        String::from_utf8_lossy(&old.stderr),
    );
    assert!(
        !old.status.success(),
        "old LoongArch machine name must be rejected\n{combined}"
    );
    assert!(
        combined.contains("unknown machine: loongarch64-virt"),
        "old machine name should fail as unknown\n{combined}"
    );
}

fn sbi_smoke_bin() -> PathBuf {
    project_root().join("tests/firmware/sbi_smoke.bin")
}

/// End-to-end boot test: bundled RustSBI Prototyper +
/// sbi_smoke.bin payload. Asserts RustSBI banner and
/// MACHINA_SBI_OK marker in combined output.
#[test]
fn boot_rustsbi_with_sbi_smoke_payload() {
    ensure_machina_built();

    let child = Command::new(bin_path("machina"))
        .args([
            "-M",
            "riscv64-ref",
            "-m",
            "128",
            "-kernel",
            sbi_smoke_bin().to_str().unwrap(),
            "-nographic",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("machina process failed to start");

    let output = child
        .wait_with_output()
        .expect("failed to wait for machina");

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    assert!(
        combined.contains("RustSBI"),
        "output must contain RustSBI banner.\n\
         combined output:\n{}",
        combined,
    );
    assert!(
        combined.contains("MACHINA_SBI_OK"),
        "output must contain MACHINA_SBI_OK marker.\n\
         combined output:\n{}",
        combined,
    );
    assert!(
        output.status.success(),
        "machina must exit with code 0.\n\
         exit status: {:?}\ncombined output:\n{}",
        output.status,
        combined,
    );
}

fn sifive_pass_bin() -> PathBuf {
    project_root().join("tests/firmware/sifive_pass.bin")
}

fn sifive_reset_bin() -> PathBuf {
    project_root().join("tests/firmware/sifive_reset.bin")
}

/// SiFive Test PASS: bare-metal kernel writes 0x5555,
/// machina should exit cleanly with code 0.
#[test]
fn sifive_test_pass_clean_exit() {
    ensure_machina_built();
    let child = Command::new(bin_path("machina"))
        .args([
            "-M",
            "riscv64-ref",
            "-m",
            "128",
            "-bios",
            "none",
            "-kernel",
            sifive_pass_bin().to_str().unwrap(),
            "-nographic",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("machina failed to start");
    let output = child.wait_with_output().expect("wait failed");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        combined.contains("shutdown (pass)"),
        "expected 'shutdown (pass)' in output.\n{}",
        combined,
    );
    assert!(
        output.status.success(),
        "PASS must exit with code 0.\n\
         status: {:?}\n{}",
        output.status,
        combined,
    );
}

/// SiFive Test RESET: bare-metal kernel writes 0x7777,
/// machina should reboot and re-enter execution loop.
#[test]
fn sifive_test_reset_reboots() {
    ensure_machina_built();
    let mut child = Command::new(bin_path("machina"))
        .args([
            "-M",
            "riscv64-ref",
            "-m",
            "128",
            "-bios",
            "none",
            "-kernel",
            sifive_reset_bin().to_str().unwrap(),
            "-nographic",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("machina failed to start");

    // Give it 3 seconds to reboot a few times.
    std::thread::sleep(std::time::Duration::from_secs(3));

    // Kill the process (it will loop forever).
    let _ = child.kill();

    let output = child.wait_with_output().expect("wait failed");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    // Must see at least 2 reboot cycles.
    let reboot_count = combined.matches("reset, rebooting").count();
    assert!(
        reboot_count >= 2,
        "expected >= 2 reboot cycles, got {}.\n{}",
        reboot_count,
        combined,
    );
}
