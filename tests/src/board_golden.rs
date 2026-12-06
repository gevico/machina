use machina_core::machine::{Machine, MachineOpts};
use machina_hw_riscv::ref_machine::RefMachine;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn default_opts() -> MachineOpts {
    MachineOpts {
        ram_size: 128 * 1024 * 1024, // 128 MiB
        cpu_count: 1,
        kernel: None,
        bios: None,
        bios_builtin: false,
        append: None,
        nographic: false,
        drive: None,
        initrd: None,
        dtb: None,
        loaders: Vec::new(),
        netdev: None,
    }
}

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join("boards")
        .join(name)
}

fn dtb_to_dts(blob: &[u8]) -> String {
    let mut child = Command::new("dtc")
        .args(["-I", "dtb", "-O", "dts", "-s", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn dtc");
    child
        .stdin
        .as_mut()
        .expect("dtc stdin pipe")
        .write_all(blob)
        .expect("write dtb blob to dtc stdin");
    let output = child.wait_with_output().expect("wait for dtc");
    if !output.status.success() {
        panic!(
            "dtc failed with {}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    String::from_utf8(output.stdout).expect("dtc output is valid UTF-8")
}

fn check_golden(name: &str, actual: &str) {
    let path = golden_path(name);
    if std::env::var_os("MACHINA_BLESS").is_some() {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixtures directory");
        }
        fs::write(&path, actual).unwrap_or_else(|err| {
            panic!("write golden {}: {err}", path.display())
        });
        return;
    }
    let expected = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(_) => {
            panic!("run with MACHINA_BLESS=1 to create {}", path.display())
        }
    };
    assert_eq!(expected, actual, "golden mismatch for {name}");
}

#[test]
fn riscv64_ref_default_dtb() {
    let mut m = RefMachine::new();
    m.init(&default_opts()).expect("init failed");
    let blob = m.fdt_blob();
    check_golden("riscv64-ref_default.dts", &dtb_to_dts(blob));
}

#[test]
fn riscv64_ref_drive_dtb() {
    let mut image = tempfile::NamedTempFile::new().unwrap();
    image.write_all(&[0u8; 512]).unwrap();

    let mut m = RefMachine::new();
    let mut opts = default_opts();
    opts.drive = Some(image.path().to_path_buf());
    m.init(&opts).expect("init failed");
    let blob = m.fdt_blob();
    check_golden("riscv64-ref_drive.dts", &dtb_to_dts(blob));
}

#[test]
fn riscv64_ref_bios_builtin_dtb() {
    let mut m = RefMachine::new();
    let mut opts = default_opts();
    opts.bios_builtin = true;
    m.init(&opts).expect("init failed");
    let blob = m.fdt_blob();
    check_golden("riscv64-ref_bios_builtin.dts", &dtb_to_dts(blob));
}

#[test]
fn riscv64_ref_smp2_dtb() {
    let mut m = RefMachine::new();
    let mut opts = default_opts();
    opts.cpu_count = 2;
    m.init(&opts).expect("init failed");
    let blob = m.fdt_blob();
    check_golden("riscv64-ref_smp2.dts", &dtb_to_dts(blob));
}
