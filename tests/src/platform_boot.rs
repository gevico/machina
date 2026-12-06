//! Tests for the boot-protocol layer of the platform crate.

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;

use machina_core::address::GPA;
use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_memory::region::MemoryRegion;
use machina_memory::AddressSpace;
use machina_platform::enabled_cpus;
use machina_platform::run_boot;
use machina_platform::select_boot_cpu;
use machina_platform::BootOptions;
use machina_platform::BootProtocolId;
use machina_platform::BootState;
use machina_platform::CpuBootState;
use machina_platform::CpuPower;
use machina_platform::PlatformError;

const FIXTURES: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/platform/boot");

fn tree(name: &str) -> DeviceTree {
    let file = format!("{FIXTURES}/{name}.dts");
    let input = DtsInput {
        file: Path::new(&file),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile dts");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

#[test]
fn protocol_defaults_to_elf() {
    let tree = tree("default");
    assert_eq!(
        BootProtocolId::from_tree(&tree).unwrap(),
        BootProtocolId::Elf
    );
    assert_eq!(BootProtocolId::DEFAULT.name(), "elf");
}

#[test]
fn protocol_is_read_from_the_tree() {
    let tree = tree("protocol-fw-dynamic");
    assert_eq!(
        BootProtocolId::from_tree(&tree).unwrap(),
        BootProtocolId::RiscvFwDynamic
    );
}

#[test]
fn every_protocol_name_parses_back() {
    for id in BootProtocolId::ALL {
        assert_eq!(BootProtocolId::parse(id.name()).unwrap(), id);
    }
}

#[test]
fn unknown_protocol_is_an_error_naming_the_value() {
    let err = BootProtocolId::from_tree(&tree("protocol-bogus")).unwrap_err();
    assert!(
        matches!(&err, PlatformError::UnknownBootProtocol { value }
            if value == "bogus-boot"),
        "{err:?}"
    );
    let text = err.to_string();
    assert!(text.contains("bogus-boot"), "{text}");
    assert!(text.contains("riscv-fw-dynamic"), "{text}");
}

#[test]
fn enabled_cpus_skip_disabled_ones_in_tree_order() {
    let cpus = enabled_cpus(&tree("default")).unwrap();
    let paths: Vec<&str> = cpus.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, ["/cpus/cpu@0", "/cpus/cpu@1"]);
    assert_eq!(cpus[1].index, 1);
}

#[test]
fn boot_cpu_defaults_to_the_first_enabled_cpu() {
    let cpu = select_boot_cpu(&tree("default")).unwrap();
    assert_eq!((cpu.index, cpu.path.as_str()), (0, "/cpus/cpu@0"));

    let cpu = select_boot_cpu(&tree("cpu-first-disabled")).unwrap();
    assert_eq!((cpu.index, cpu.path.as_str()), (0, "/cpus/cpu@1"));
}

#[test]
fn boot_cpu_property_selects_the_cpu() {
    let cpu = select_boot_cpu(&tree("cpu-second")).unwrap();
    assert_eq!((cpu.index, cpu.path.as_str()), (1, "/cpus/cpu@1"));
}

#[test]
fn disabled_boot_cpu_is_an_error_naming_it() {
    let err = select_boot_cpu(&tree("cpu-disabled")).unwrap_err();
    assert!(
        matches!(&err, PlatformError::DisabledBootCpu { node }
            if node == "/cpus/cpu@2"),
        "{err:?}"
    );
    assert!(err.to_string().contains("/cpus/cpu@2"), "{err}");
}

#[test]
fn boot_cpu_that_is_not_a_cpu_is_an_error_naming_it() {
    let err = select_boot_cpu(&tree("cpu-not-a-cpu")).unwrap_err();
    assert!(
        matches!(&err, PlatformError::UnknownBootCpu { reference }
            if reference == "/memory@80000000"),
        "{err:?}"
    );
}

#[test]
fn boot_state_starts_with_every_cpu_off() {
    let state = BootState::all_off(3);
    assert_eq!(state.cpus.len(), 3);
    assert!(state
        .cpus
        .iter()
        .all(|c| c.power == machina_platform::CpuPower::Off));
}

#[test]
fn protocols_without_an_implementation_report_it() {
    let tree = tree("protocol-fw-dynamic");
    let space = AddressSpace::new(MemoryRegion::container("root", 0x1000));
    let options = BootOptions::new(select_boot_cpu(&tree).unwrap());
    let err = run_boot(&tree, &space, &options).unwrap_err();
    assert!(
        matches!(&err, PlatformError::BootProtocolUnavailable { protocol }
            if *protocol == "riscv-fw-dynamic"),
        "{err:?}"
    );
}

// -- elf protocol --

const MEMORY_BASE: u64 = 0x8000_0000;
const MEMORY_SIZE: u64 = 0x10_0000;

fn gcc() -> Option<&'static str> {
    ["riscv64-elf-gcc", "riscv64-linux-gnu-gcc"]
        .into_iter()
        .find(|bin| {
            Command::new(bin)
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        })
}

/// Links a tiny RISC-V program at `text` and returns the ELF file, or
/// `None` after printing a visible SKIP message without a toolchain.
fn build_elf(dir: &Path, text: u64) -> Option<PathBuf> {
    let Some(gcc) = gcc() else {
        eprintln!(
            "SKIP: elf boot test needs riscv64-elf-gcc or \
             riscv64-linux-gnu-gcc"
        );
        return None;
    };
    let source = dir.join("kernel.S");
    std::fs::write(
        &source,
        ".globl _start\n_start:\n\tli a0, 0x2a\n1:\tj 1b\n",
    )
    .expect("write assembly");
    let out = dir.join("kernel.elf");
    let status = Command::new(gcc)
        .args(["-nostdlib", "-static", "-march=rv64g", "-mabi=lp64"])
        .arg(format!("-Wl,-Ttext-segment={text:#x}"))
        .args(["-Wl,-e,_start", "-Wl,-z,noseparate-code"])
        .arg("-o")
        .arg(&out)
        .arg(&source)
        .status()
        .expect("run gcc");
    assert!(status.success(), "{gcc} failed to link the test program");
    Some(out)
}

fn le(data: &[u8], offset: usize, len: usize) -> u64 {
    let mut bytes = [0u8; 8];
    bytes[..len].copy_from_slice(&data[offset..offset + len]);
    u64::from_le_bytes(bytes)
}

fn elf_entry(data: &[u8]) -> u64 {
    le(data, 24, 8)
}

/// The file bytes of the program header segment that holds `addr`.
fn segment_word(data: &[u8], addr: u64) -> u32 {
    let phoff = le(data, 32, 8) as usize;
    let phentsize = le(data, 54, 2) as usize;
    let phnum = le(data, 56, 2) as usize;
    for i in 0..phnum {
        let ph = phoff + i * phentsize;
        let (offset, paddr, filesz) = (
            le(data, ph + 8, 8),
            le(data, ph + 24, 8),
            le(data, ph + 32, 8),
        );
        if le(data, ph, 4) == 1 && paddr <= addr && addr < paddr + filesz {
            return le(data, (offset + addr - paddr) as usize, 4) as u32;
        }
    }
    panic!("no segment holds {addr:#x}");
}

fn memory_space() -> AddressSpace {
    let mut root = MemoryRegion::container("root", 0x1_0000_0000);
    let (ram, _block) = MemoryRegion::ram("ram", MEMORY_SIZE);
    root.add_subregion(ram, GPA::new(MEMORY_BASE));
    AddressSpace::new(root)
}

fn elf_options(tree: &DeviceTree, kernel: &Path) -> BootOptions {
    let mut options = BootOptions::new(select_boot_cpu(tree).unwrap());
    options.kernel = Some(kernel.to_path_buf());
    options
}

#[test]
fn elf_boot_loads_the_image_and_enters_on_the_boot_cpu() {
    let dir = tempfile::tempdir().expect("tempdir");
    let Some(kernel) = build_elf(dir.path(), MEMORY_BASE) else {
        return;
    };
    let data = std::fs::read(&kernel).unwrap();
    let tree = tree("default");
    let space = memory_space();
    let state = run_boot(&tree, &space, &elf_options(&tree, &kernel)).unwrap();

    let entry = elf_entry(&data);
    assert!((MEMORY_BASE..MEMORY_BASE + MEMORY_SIZE).contains(&entry));
    assert_eq!(state.cpus.len(), 2);
    assert_eq!(state.cpus[0].power, CpuPower::On);
    assert_eq!(state.cpus[0].entry, entry);
    assert_eq!(state.cpus[1], CpuBootState::off());
    assert_eq!(space.read_u32(GPA::new(entry)), segment_word(&data, entry));
}

#[test]
fn elf_boot_starts_the_cpu_that_boot_cpu_selects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let Some(kernel) = build_elf(dir.path(), MEMORY_BASE) else {
        return;
    };
    let tree = tree("cpu-second");
    let space = memory_space();
    let state = run_boot(&tree, &space, &elf_options(&tree, &kernel)).unwrap();
    assert_eq!(state.cpus[0], CpuBootState::off());
    assert_eq!(state.cpus[1].power, CpuPower::On);
    let entry = elf_entry(&std::fs::read(&kernel).unwrap());
    assert_eq!(state.cpus[1].entry, entry);
}

#[test]
fn elf_segment_outside_memory_is_an_error_naming_the_address() {
    let dir = tempfile::tempdir().expect("tempdir");
    let Some(kernel) = build_elf(dir.path(), 0x9000_0000) else {
        return;
    };
    let tree = tree("default");
    let space = memory_space();
    let err =
        run_boot(&tree, &space, &elf_options(&tree, &kernel)).unwrap_err();
    assert!(
        matches!(&err, PlatformError::BootSegmentOutsideMemory {
            file, address, ..
        } if *file == kernel && *address == 0x9000_0000),
        "{err:?}"
    );
    let text = err.to_string();
    assert!(text.contains("0x90000000"), "{text}");
    assert!(text.contains("kernel.elf"), "{text}");
    assert_eq!(space.read_u32(GPA::new(MEMORY_BASE)), 0, "nothing written");
}

#[test]
fn elf_boot_rejects_a_file_that_is_not_an_elf() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kernel = dir.path().join("Image");
    std::fs::write(&kernel, b"this is not an ELF image, just text\n").unwrap();
    let tree = tree("default");
    let space = memory_space();
    let err =
        run_boot(&tree, &space, &elf_options(&tree, &kernel)).unwrap_err();
    assert!(
        matches!(&err, PlatformError::BootNotElf { file, .. }
            if *file == kernel),
        "{err:?}"
    );
    assert!(err.to_string().contains("Image"), "{err}");
}

#[test]
fn elf_boot_without_a_kernel_is_an_error() {
    let tree = tree("default");
    let space = memory_space();
    let options = BootOptions::new(select_boot_cpu(&tree).unwrap());
    let err = run_boot(&tree, &space, &options).unwrap_err();
    assert!(
        matches!(&err, PlatformError::BootKernelMissing { protocol }
            if *protocol == "elf"),
        "{err:?}"
    );
}
