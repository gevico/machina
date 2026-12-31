use std::path::Path;

const DEVICE_SOURCE_FILES: &[&str] = &[
    "hw/char/src/pl011.rs",
    "hw/char/src/riscv_htif.rs",
    "hw/char/src/sifive_uart.rs",
    "hw/char/src/uart.rs",
    "hw/dma/src/pl080.rs",
    "hw/dma/src/sifive_pdma.rs",
    "hw/firmware/src/lib.rs",
    "hw/gpio/src/gpio_key.rs",
    "hw/gpio/src/gpio_pwr.rs",
    "hw/gpio/src/pl061.rs",
    "hw/gpio/src/sifive_gpio.rs",
    "hw/i2c/src/eeprom_at24c.rs",
    "hw/i2c/src/lib.rs",
    "hw/i2c/src/smbus_eeprom.rs",
    "hw/intc/src/aclint.rs",
    "hw/intc/src/aplic.rs",
    "hw/intc/src/dintc.rs",
    "hw/intc/src/eiointc.rs",
    "hw/intc/src/imsic.rs",
    "hw/intc/src/ipi.rs",
    "hw/intc/src/liointc.rs",
    "hw/intc/src/pch_msi.rs",
    "hw/intc/src/pch_pic.rs",
    "hw/intc/src/plic.rs",
    "hw/misc/src/cmgcr.rs",
    "hw/misc/src/cpc.rs",
    "hw/misc/src/led.rs",
    "hw/misc/src/pl050.rs",
    "hw/misc/src/pvpanic.rs",
    "hw/misc/src/sifive_e_aon.rs",
    "hw/misc/src/sifive_e_prci.rs",
    "hw/misc/src/sifive_u_otp.rs",
    "hw/misc/src/sifive_u_prci.rs",
    "hw/misc/src/unimp.rs",
    "hw/misc/src/virt_ctrl.rs",
    "hw/riscv/src/sifive_test.rs",
    "hw/rtc/src/ds1338.rs",
    "hw/rtc/src/goldfish_rtc.rs",
    "hw/rtc/src/ls7a_rtc.rs",
    "hw/rtc/src/pl031.rs",
    "hw/sd/src/card.rs",
    "hw/sd/src/lib.rs",
    "hw/sd/src/pl181.rs",
    "hw/sd/src/sdhci.rs",
    "hw/sd/src/ssi_sd.rs",
    "hw/sensor/src/tmp105.rs",
    "hw/sensor/src/tmp421.rs",
    "hw/ssi/src/lib.rs",
    "hw/ssi/src/m25p80.rs",
    "hw/ssi/src/pl022.rs",
    "hw/ssi/src/sifive_spi.rs",
    "hw/storage/src/lib.rs",
    "hw/storage/src/pflash.rs",
    "hw/timer/src/lib.rs",
    "hw/timer/src/sifive_pwm.rs",
    "hw/timer/src/sse_counter.rs",
    "hw/timer/src/sse_timer.rs",
    "hw/watchdog/src/lib.rs",
];

const MOM_CORE_FILES: &[&str] = &[
    "libs/core/src/mobject.rs",
    "hw/core/src/bus.rs",
    "hw/core/src/mdev.rs",
    "hw/core/src/reset.rs",
    "hw/core/src/typeinfo.rs",
];

const QEMU_C_QOM_TERMS: &[&str] =
    &["ParentField", "ParentInit", "qom_isa", "ObjectType"];

const HAND_WRITTEN_MOM_ACCESSORS: &[&str] = &[
    "pub fn attach_to_bus",
    "pub fn register_mmio",
    "pub fn with_mdevice",
    "pub fn object_info",
    "pub fn realized",
    "pub fn realize(self: &Arc<Self>)",
    "pub fn unrealize(self: &Arc<Self>)",
];

const LOW_LEVEL_MOM_ACCESSOR_HELPERS: &[&str] = &[
    "machina_std_mutex_sysbus_accessors!(",
    "machina_parking_lot_sysbus_accessors!(",
    "machina_direct_sysbus_accessors!(",
    "machina_parking_lot_sysbus_child_accessors!(",
    "machina_std_mutex_mdevice_accessors!(",
    "machina_parking_lot_mdevice_accessors!(",
];

const DIRECT_REGISTER_BANK_FIELDS: &[&str] = &[
    "regs: DeviceRefCell<",
    "regs: Mutex<",
    "regs: parking_lot::Mutex<",
];

#[test]
fn translated_device_sources_do_not_use_unsafe() {
    let repo = repo_root();
    let mut violations = Vec::new();

    for file in DEVICE_SOURCE_FILES {
        let content = std::fs::read_to_string(repo.join(file)).unwrap();
        if contains_token(&content, "unsafe") {
            violations.push(*file);
        }
    }

    assert!(
        violations.is_empty(),
        "translated device sources contain unsafe: {violations:#?}"
    );
}

#[test]
fn translated_device_sources_do_not_embed_qemu_references() {
    let repo = repo_root();
    let mut violations = Vec::new();

    for file in DEVICE_SOURCE_FILES {
        let content = std::fs::read_to_string(repo.join(file)).unwrap();
        if content.contains("QEMU")
            || content.contains("~/qemu")
            || content.contains("qemu/")
            || contains_commit_reference(&content)
            || contains_hex_run(&content, 40)
        {
            violations.push(*file);
        }
    }

    assert!(
        violations.is_empty(),
        "translated device sources embed QEMU references: {violations:#?}"
    );
}

#[test]
fn translated_device_registers_use_private_device_regs() {
    let repo = repo_root();
    let mut violations = Vec::new();

    for file in DEVICE_SOURCE_FILES {
        let content = std::fs::read_to_string(repo.join(file)).unwrap();
        for (line_number, line) in content.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("pub struct ") && trimmed.contains("Regs") {
                violations
                    .push(format!("{file}:{}: {trimmed}", line_number + 1));
            }
            if trimmed.starts_with("pub fn regs")
                || trimmed.starts_with("pub(crate) fn regs")
                || trimmed.starts_with("pub regs:")
                || trimmed.starts_with("pub(crate) regs:")
            {
                violations
                    .push(format!("{file}:{}: {trimmed}", line_number + 1));
            }
            for pattern in DIRECT_REGISTER_BANK_FIELDS {
                if line.contains(pattern) && line.contains("Regs") {
                    violations.push(format!(
                        "{file}:{}: register banks must use DeviceRegs<T>",
                        line_number + 1
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "translated device register banks should be private and use DeviceRegs<T>: {violations:#?}"
    );
}

#[test]
fn mom_core_does_not_use_unsafe_or_qemu_c_qom_terms() {
    let repo = repo_root();
    let mut violations = Vec::new();

    for file in MOM_CORE_FILES {
        let content = std::fs::read_to_string(repo.join(file)).unwrap();
        if contains_token(&content, "unsafe") {
            violations.push(format!("{file}: unsafe"));
        }
        for term in QEMU_C_QOM_TERMS {
            if content.contains(term) {
                violations.push(format!("{file}: {term}"));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "MOM core must stay safe Rust and avoid QEMU C QOM binding terms: {violations:#?}"
    );
}

#[test]
fn platform_machine_object_infos_collect_probed_instances() {
    let repo = repo_root();
    let content =
        std::fs::read_to_string(repo.join("platform/src/machine.rs")).unwrap();
    let start = content
        .find("pub fn object_infos")
        .expect("Machine has object_infos");
    let rest = &content[start..];
    let end = rest.find("\n    ///").unwrap_or(rest.len());
    let body = &rest[..end];

    assert!(
        body.contains("self.instances"),
        "Machine::object_infos must iterate probed devicetree instances"
    );
    assert!(
        !repo.join("hw/riscv/src/ref_machine.rs").exists(),
        "legacy RefMachine source must remain removed"
    );
}

#[test]
fn translated_devices_use_mom_accessor_helpers() {
    let repo = repo_root();
    let mut violations = Vec::new();

    for file in DEVICE_SOURCE_FILES
        .iter()
        .copied()
        .chain(["hw/virtio/src/mmio.rs"])
    {
        let content = std::fs::read_to_string(repo.join(file)).unwrap();
        for accessor in HAND_WRITTEN_MOM_ACCESSORS {
            if content.contains(accessor) {
                violations.push(format!("{file}: {accessor}"));
            }
        }
        for helper in LOW_LEVEL_MOM_ACCESSOR_HELPERS {
            if content.contains(helper) {
                violations.push(format!("{file}: {helper}"));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "translated device sources should use MOM derive/attribute wrappers instead of hand-written forwarding or low-level accessor helpers: {violations:#?}"
    );
}

const TRUSTED_UNSAFE_PACKAGES: &[&str] = &[
    "machina-accel",
    "machina-memory",
    "machina-os",
    "machina-tests",
];

#[test]
fn workspace_crates_outside_tcb_forbid_unsafe_code() {
    let repo = repo_root();
    let cargo =
        std::env::var("CARGO").unwrap_or_else(|_| String::from("cargo"));
    let output = std::process::Command::new(cargo)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(repo)
        .output()
        .expect("run cargo metadata");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("parse cargo metadata");
    let packages = metadata["packages"]
        .as_array()
        .expect("metadata.packages array");
    assert!(!packages.is_empty(), "workspace has no packages");

    let mut violations = Vec::new();
    for pkg in packages {
        let name = pkg["name"].as_str().expect("package.name");
        if TRUSTED_UNSAFE_PACKAGES.contains(&name) {
            continue;
        }
        let manifest_path =
            Path::new(pkg["manifest_path"].as_str().expect("manifest_path"));
        let crate_dir = manifest_path.parent().expect("manifest parent dir");
        let targets = pkg["targets"].as_array().expect("package.targets");
        assert!(
            !targets.is_empty(),
            "package {name} has no targets in cargo metadata"
        );

        for target in targets {
            let src_path = Path::new(
                target["src_path"].as_str().expect("target.src_path"),
            );
            let content = std::fs::read_to_string(src_path)
                .unwrap_or_else(|e| panic!("read {}: {e}", src_path.display()));
            let stripped = strip_rust_comments_and_strings(&content);
            let has_forbid = stripped
                .lines()
                .any(|l| l.trim() == "#![forbid(unsafe_code)]");
            if !has_forbid {
                let rel = src_path.strip_prefix(repo).unwrap_or(src_path);
                violations.push(format!(
                    "{name} ({}): target root must declare #![forbid(unsafe_code)]",
                    rel.display()
                ));
            }
        }

        let mut stack = vec![crate_dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if path.file_name().is_some_and(|n| n == "target") {
                        continue;
                    }
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let src = std::fs::read_to_string(&path).unwrap();
                    let stripped = strip_rust_comments_and_strings(&src);
                    if contains_token(&stripped, "unsafe") {
                        let rel = path.strip_prefix(repo).unwrap_or(&path);
                        violations.push(format!(
                            "{}: contains `unsafe` outside the 3-crate TCB",
                            rel.display()
                        ));
                    }
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "unsafe code escaped the 3-crate TCB (accel, memory, libs/os):\n{}",
        violations.join("\n")
    );
}

/// Remove `//` line comments, nested `/* ... */` block comments, and string
/// literal bodies (standard `"..."`, byte/C strings, and raw `r#"..."#`
/// strings) from Rust source while preserving newlines so comment or string
/// contents can neither trigger false positives nor spoof `#![forbid]`.
fn strip_rust_comments_and_strings(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut block_depth = 0usize;
    while i < bytes.len() {
        if block_depth > 0 {
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                block_depth += 1;
                i += 2;
            } else if i + 1 < bytes.len()
                && bytes[i] == b'*'
                && bytes[i + 1] == b'/'
            {
                block_depth -= 1;
                i += 2;
            } else {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            block_depth = 1;
            i += 2;
            continue;
        }
        // Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#.
        let raw_r_pos = if bytes[i] == b'r' {
            Some(i)
        } else if (bytes[i] == b'b' || bytes[i] == b'c')
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'r'
        {
            Some(i + 1)
        } else {
            None
        };
        if let Some(r_pos) = raw_r_pos {
            let prev_is_ident = i > 0
                && (bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_');
            if !prev_is_ident {
                let mut j = r_pos + 1;
                while j < bytes.len() && bytes[j] == b'#' {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'"' {
                    let hashes = j - (r_pos + 1);
                    j += 1;
                    out.push_str("\"\"");
                    while j < bytes.len() {
                        if bytes[j] == b'\n' {
                            out.push('\n');
                        }
                        if bytes[j] == b'"' {
                            let mut k = 0;
                            while k < hashes
                                && j + 1 + k < bytes.len()
                                && bytes[j + 1 + k] == b'#'
                            {
                                k += 1;
                            }
                            if k == hashes {
                                j += 1 + hashes;
                                break;
                            }
                        }
                        j += 1;
                    }
                    i = j;
                    continue;
                }
            }
        }
        // Standard string literal: "..." (also covers b"..." / c"...").
        if bytes[i] == b'"' {
            out.push_str("\"\"");
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    if bytes[i + 1] == b'\n' {
                        out.push('\n');
                    }
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        // Char literal so '"' does not look like a string start.
        if bytes[i] == b'\'' {
            if i + 2 < bytes.len()
                && bytes[i + 1] != b'\\'
                && bytes[i + 2] == b'\''
            {
                out.push_str("' '");
                i += 3;
                continue;
            }
            if i + 3 < bytes.len()
                && bytes[i + 1] == b'\\'
                && bytes[i + 3] == b'\''
            {
                out.push_str("' '");
                i += 4;
                continue;
            }
        }
        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("tests crate has repo parent")
}

fn contains_token(content: &str, token: &str) -> bool {
    content
        .split(|c: char| !(c == '_' || c.is_ascii_alphanumeric()))
        .any(|part| part == token)
}

fn contains_commit_reference(content: &str) -> bool {
    content
        .split_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .any(|pair| {
            pair[0] == "commit" && pair[1].len() >= 7 && is_hex(pair[1])
        })
}

fn contains_hex_run(content: &str, len: usize) -> bool {
    let mut run = 0;
    for c in content.chars() {
        if c.is_ascii_hexdigit() {
            run += 1;
            if run >= len {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

fn is_hex(s: &str) -> bool {
    s.chars().all(|c| c.is_ascii_hexdigit())
}
