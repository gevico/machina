use std::process::Command;

use machina_hw_loongarch::virt_machine::VIRT_CPU_COUNT_MAX;

use crate::target_bin::{ensure_machina_built, machina_bin};

#[test]
fn smp_zero_is_rejected() {
    ensure_machina_built();

    let output = Command::new(machina_bin())
        .args(["-smp", "0"])
        .output()
        .expect("failed to spawn machina");

    assert!(
        !output.status.success(),
        "machina should reject -smp 0; got success exit",
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("-smp: CPU count must be greater than 0"),
        "expected CPU-count validation error in stderr; got: {stderr}",
    );
}

#[test]
fn loongarch_smp_above_machine_limit_is_rejected() {
    ensure_machina_built();

    let too_many_cpus = (VIRT_CPU_COUNT_MAX + 1).to_string();
    let output = Command::new(machina_bin())
        .args(["-M", "loongarch64-ref", "-smp", &too_many_cpus])
        .output()
        .expect("failed to spawn machina");

    assert!(
        !output.status.success(),
        "machina should reject too many LoongArch CPUs; got success exit",
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "loongarch64-ref supports at most {VIRT_CPU_COUNT_MAX} CPUs"
        )),
        "expected LoongArch CPU-count limit in stderr; got: {stderr}",
    );
}
