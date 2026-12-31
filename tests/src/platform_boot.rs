//! Tests for the boot-protocol layer of the platform crate.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;

use machina_core::address::GPA;
use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_dt::NodeId;
use machina_hw_core::fdt::FdtBuilder;
use machina_memory::region::MemoryRegion;

struct FdtReservation {
    address: u64,
    size: u64,
}

fn test_fixture_dtb_with_sdhci_nodes_bootargs_and_reservations(
    bootargs: &str,
    reservations: &[FdtReservation],
) -> Vec<u8> {
    let mut fdt = FdtBuilder::new();
    for reservation in reservations {
        fdt.reserve_memory(reservation.address, reservation.size);
    }
    fdt.begin_node("");
    fdt.property_u32("#address-cells", 2);
    fdt.property_u32("#size-cells", 2);
    fdt.begin_node("chosen");
    fdt.property_string("bootargs", bootargs);
    fdt.end_node();
    fdt.begin_node("soc");
    fdt.property_u32("#address-cells", 2);
    fdt.property_u32("#size-cells", 2);
    fdt.property_bytes("ranges", &[]);
    fdt.begin_node("sdhci0@91580000");
    fdt.property_string("status", "okay");
    fdt.end_node();
    fdt.begin_node("sdhci1@91581000");
    fdt.property_string("status", "okay");
    fdt.end_node();
    fdt.end_node();
    fdt.end_node();
    fdt.finish()
}
use machina_memory::AddressSpace;
use machina_platform::apply;
use machina_platform::boot_protocol;
use machina_platform::enabled_cpus;
use machina_platform::run_boot;
use machina_platform::select_boot_cpu;
use machina_platform::BiosMode;
use machina_platform::BootOptions;
use machina_platform::BootPrivilege;
use machina_platform::BootProtocol;
use machina_platform::BootProtocolId;
use machina_platform::BootState;
use machina_platform::CliFixups;
use machina_platform::CpuBootState;
use machina_platform::CpuPower;
use machina_platform::HwRoot;
use machina_platform::LoongarchLinuxBoot;
use machina_platform::PlatformError;
use machina_platform::RiscvFwDynamicBoot;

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
fn every_known_protocol_has_an_implementation() {
    for id in BootProtocolId::ALL {
        let proto = boot_protocol(id).expect("protocol implemented");
        assert_eq!(proto.id(), id);
    }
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

// -- riscv-fw-dynamic protocol --

const PLATFORM_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../catalog");
const GOLDEN_DIR: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/boards");
const REF_MROM_BASE: u64 = 0x0000_1000;
const REF_MROM_SIZE: u64 = 0x0000_F000;
const REF_RAM_BASE: u64 = 0x8000_0000;
const REF_RAM_SIZE: u64 = 0x0800_0000;

fn compile_dts_source(source: &str) -> DeviceTree {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("test.dts");
    std::fs::write(&path, source).expect("write dts");
    let input = DtsInput {
        file: &path,
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile dts");
    DeviceTree::from_dtb(&dtb).expect("parse dtb")
}

fn compile_riscv64_ref(smp: u32) -> DeviceTree {
    let root = Path::new(PLATFORM_DIR);
    let board_dts = root.join("boards/machina/riscv64-ref/riscv64-ref.dts");
    let dts_dir = root.join("socs");
    let inc_dir = root.join("include");
    let input = DtsInput {
        file: &board_dts,
        fragments: &[],
        include_dirs: &[dts_dir.as_path(), inc_dir.as_path()],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile riscv64-ref");
    let mut tree = DeviceTree::from_dtb(&dtb).expect("parse riscv64-ref");
    let board_file = HwRoot::open(PLATFORM_DIR)
        .expect("open catalog")
        .board("riscv64-ref")
        .expect("riscv64-ref")
        .file;
    let fixups = CliFixups {
        smp: Some(smp),
        ..CliFixups::default()
    };
    apply(&mut tree, &board_file, &fixups).expect("apply fixups");
    tree
}

fn ref_address_space() -> AddressSpace {
    let mut root = MemoryRegion::container("root", 0x1_0000_0000);
    let (mrom, _) = MemoryRegion::rom("mrom", REF_MROM_SIZE);
    let (ram, _) = MemoryRegion::ram("ram", REF_RAM_SIZE);
    root.add_subregion(mrom, GPA::new(REF_MROM_BASE));
    root.add_subregion(ram, GPA::new(REF_RAM_BASE));
    AddressSpace::new(root)
}

fn read_bytes(space: &AddressSpace, addr: u64, len: usize) -> Vec<u8> {
    (0..len)
        .map(|off| space.read(GPA::new(addr + off as u64), 1) as u8)
        .collect()
}

fn parse_golden_boot_txt(name: &str) -> BTreeMap<(usize, String), u64> {
    let path = Path::new(GOLDEN_DIR).join(name);
    let text = std::fs::read_to_string(&path).expect("read golden boot txt");
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let (cpu, kv) = line.split_once(' ').expect("cpu kv");
        let idx: usize =
            cpu.strip_prefix("cpu").expect("cpuN").parse().unwrap();
        let (key, val) = kv.split_once('=').expect("k=v");
        let val =
            u64::from_str_radix(val.trim_start_matches("0x"), 16).expect("hex");
        map.insert((idx, key.to_string()), val);
    }
    map
}

fn golden_dts_tree(name: &str) -> DeviceTree {
    let path = Path::new(GOLDEN_DIR).join(name);
    let input = DtsInput {
        file: &path,
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile golden dts");
    DeviceTree::from_dtb(&dtb).expect("parse golden dtb")
}

fn collect_tree_paths(tree: &DeviceTree, node: NodeId, out: &mut Vec<String>) {
    let path = tree.path(node).expect("path").to_string();
    if path == "/__symbols__" {
        return;
    }
    out.push(path);
    for &child in tree.children(node).expect("children") {
        collect_tree_paths(tree, child, out);
    }
}

fn resolved_irqs(tree: &DeviceTree, path: &str) -> Vec<(String, Vec<u32>)> {
    let node = tree.node_by_path(path).expect("irq node");
    tree.interrupts(node)
        .expect("interrupts")
        .into_iter()
        .map(|spec| {
            let ctrl = tree.path(spec.controller).expect("ctrl path");
            (ctrl.to_string(), spec.cells)
        })
        .collect()
}

/// Verifies a guest DTB matches a WP6 riscv64-ref snapshot semantically
/// (nodes, interrupt routing, and properties with phandles resolved by path).
fn assert_matches_ref_golden_dtb(guest_blob: &[u8], golden_name: &str) {
    let guest = DeviceTree::from_dtb(guest_blob).expect("parse guest dtb");
    let golden = golden_dts_tree(golden_name);

    assert!(guest.node_by_path("/__symbols__").is_none());

    let mut guest_paths = Vec::new();
    collect_tree_paths(&guest, guest.root(), &mut guest_paths);
    let guest_comparable: Vec<String> = guest_paths
        .into_iter()
        .filter(|p| p != "/aliases" && !p.starts_with("/cpus/cpu-map"))
        .collect();
    let mut golden_paths = Vec::new();
    collect_tree_paths(&golden, golden.root(), &mut golden_paths);

    let mut g1 = guest_comparable;
    let mut g2 = golden_paths;
    g1.sort();
    g2.sort();
    assert_eq!(g1, g2, "node set mismatch vs {golden_name}");

    for path in &g2 {
        let gnode = guest.node_by_path(path).expect("guest node");
        let snode = golden.node_by_path(path).expect("golden node");
        // No machina,* host properties may leak into the guest DTB.
        for name in guest.property_names(gnode).unwrap() {
            assert!(
                !name.starts_with("machina,"),
                "leaked host property {name} on {path}"
            );
        }
        for name in golden.property_names(snode).unwrap() {
            if matches!(
                name,
                "phandle"
                    | "linux,phandle"
                    | "interrupt-parent"
                    | "interrupts-extended"
            ) {
                continue;
            }
            assert_eq!(
                guest.property(gnode, name).unwrap(),
                golden.property(snode, name).unwrap(),
                "property {path}/{name} mismatch vs {golden_name}"
            );
        }
    }

    for irq_node in [
        "/soc/clint@2000000",
        "/soc/plic@c000000",
        "/soc/serial@10000000",
        "/soc/rtc@101000",
    ] {
        assert_eq!(
            resolved_irqs(&guest, irq_node),
            resolved_irqs(&golden, irq_node),
            "irq routing mismatch on {irq_node} vs {golden_name}"
        );
    }
}

fn csr_val(cpu: &CpuBootState, csr: u32) -> u64 {
    cpu.csrs
        .iter()
        .find_map(|&(id, val)| (id == csr).then_some(val))
        .unwrap_or(0)
}

fn gpr_val(cpu: &CpuBootState, reg: u32) -> u64 {
    cpu.gprs
        .iter()
        .find_map(|&(id, val)| (id == reg).then_some(val))
        .unwrap_or(0)
}

fn priv_num(p: BootPrivilege) -> u64 {
    match p {
        BootPrivilege::Reset | BootPrivilege::Machine => 3,
        BootPrivilege::Supervisor => 1,
    }
}

#[test]
fn riscv_fw_dynamic_default_matches_wp6_golden_dtb_and_mrom() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kernel = dir.path().join("Image");
    std::fs::write(&kernel, [0x13, 0x00, 0x00, 0x00]).unwrap();

    let tree = compile_riscv64_ref(1);
    let space = ref_address_space();
    let mut opts = BootOptions::new(select_boot_cpu(&tree).unwrap());
    opts.kernel = Some(kernel);
    let state = RiscvFwDynamicBoot.boot(&tree, &space, &opts).unwrap();

    let guest_dtb = state.guest_dtb.as_deref().expect("guest_dtb");
    let dtb_addr = state.dtb_addr.expect("dtb_addr");
    assert_eq!(dtb_addr & 0x7, 0);
    assert_eq!(read_bytes(&space, dtb_addr, guest_dtb.len()), guest_dtb);
    assert_matches_ref_golden_dtb(guest_dtb, "riscv64-ref_default.dts");

    // Default RustSBI firmware loaded at RAM_BASE, kernel at RAM_BASE + 2 MiB.
    assert_ne!(space.read_u32(GPA::new(REF_RAM_BASE)), 0);
    assert_eq!(
        space.read_u32(GPA::new(REF_RAM_BASE + 0x20_0000)),
        0x0000_0013
    );

    // MROM reset vector and OpenSBI fw_dynamic_info.
    assert_eq!(space.read_u32(GPA::new(REF_MROM_BASE)), 0x0000_0297);
    assert_eq!(space.read(GPA::new(REF_MROM_BASE + 24), 8), REF_RAM_BASE);
    assert_eq!(space.read(GPA::new(REF_MROM_BASE + 32), 8), dtb_addr);
    assert_eq!(space.read(GPA::new(REF_MROM_BASE + 40), 8), 0x4942_534f);
    assert_eq!(
        space.read(GPA::new(REF_MROM_BASE + 56), 8),
        REF_RAM_BASE + 0x20_0000
    );
    assert_eq!(space.read(GPA::new(REF_MROM_BASE + 64), 8), 1);

    let golden = parse_golden_boot_txt("riscv64-ref_boot_mrom.txt");
    assert_eq!(state.cpus.len(), 1);
    assert_eq!(state.cpus[0].power, CpuPower::On);
    assert_eq!(state.cpus[0].entry, golden[&(0, "pc".into())]);
    assert_eq!(
        priv_num(state.cpus[0].privilege),
        golden[&(0, "priv_level".into())]
    );
    assert_eq!(gpr_val(&state.cpus[0], 10), golden[&(0, "a0".into())]);
    assert_eq!(gpr_val(&state.cpus[0], 11), golden[&(0, "a1".into())]);
}

#[test]
fn riscv_fw_dynamic_smp2_bios_none_matches_wp6_snapshots() {
    let tree = compile_riscv64_ref(2);
    let space = ref_address_space();
    let mut opts = BootOptions::new(select_boot_cpu(&tree).unwrap());
    opts.bios = BiosMode::None;
    let state = RiscvFwDynamicBoot.boot(&tree, &space, &opts).unwrap();

    let guest_dtb = state.guest_dtb.as_deref().expect("guest_dtb");
    assert_matches_ref_golden_dtb(guest_dtb, "riscv64-ref_smp2.dts");

    // Without firmware, next_mode is M-mode (3).
    assert_eq!(space.read(GPA::new(REF_MROM_BASE + 64), 8), 3);

    let golden = parse_golden_boot_txt("riscv64-ref_boot_mrom.txt");
    assert_eq!(state.cpus.len(), 2);
    assert_eq!(state.cpus[0].power, CpuPower::On);
    assert_eq!(state.cpus[1], CpuBootState::off());
    for i in 0..2 {
        assert_eq!(state.cpus[i].entry, golden[&(i, "pc".into())]);
        assert_eq!(
            priv_num(state.cpus[i].privilege),
            golden[&(i, "priv_level".into())]
        );
        assert_eq!(gpr_val(&state.cpus[i], 10), golden[&(i, "a0".into())]);
        assert_eq!(gpr_val(&state.cpus[i], 11), golden[&(i, "a1".into())]);
        assert_eq!(
            csr_val(&state.cpus[i], 0x3A0),
            golden[&(i, "pmpcfg0".into())]
        );
        assert_eq!(
            csr_val(&state.cpus[i], 0x3B0),
            golden[&(i, "pmpaddr0".into())]
        );
        assert_eq!(
            csr_val(&state.cpus[i], 0x302),
            golden[&(i, "medeleg".into())]
        );
        assert_eq!(
            csr_val(&state.cpus[i], 0x303),
            golden[&(i, "mideleg".into())]
        );
    }
}

#[test]
fn riscv_fw_dynamic_bios_builtin_matches_wp6_sbi_snapshot() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kernel = dir.path().join("Image");
    std::fs::write(&kernel, [0x6f, 0x00, 0x00, 0x00]).unwrap();

    // Verify 1-CPU DTB matches riscv64-ref_bios_builtin.dts.
    let tree1 = compile_riscv64_ref(1);
    let space1 = ref_address_space();
    let mut opts1 = BootOptions::new(select_boot_cpu(&tree1).unwrap());
    opts1.bios = BiosMode::Builtin;
    opts1.kernel = Some(kernel.clone());
    let state1 = RiscvFwDynamicBoot.boot(&tree1, &space1, &opts1).unwrap();
    assert_matches_ref_golden_dtb(
        state1.guest_dtb.as_deref().unwrap(),
        "riscv64-ref_bios_builtin.dts",
    );

    // Verify 2-CPU boot state matches riscv64-ref_boot_sbi.txt.
    let tree2 = compile_riscv64_ref(2);
    let space2 = ref_address_space();
    let mut opts2 = BootOptions::new(select_boot_cpu(&tree2).unwrap());
    opts2.bios = BiosMode::Builtin;
    opts2.kernel = Some(kernel);
    let state2 = RiscvFwDynamicBoot.boot(&tree2, &space2, &opts2).unwrap();

    let dtb_addr = state2.dtb_addr.expect("dtb_addr");
    assert_eq!(dtb_addr & 0x7, 0);
    assert!(dtb_addr >= REF_RAM_BASE);
    assert!(
        dtb_addr + state2.guest_dtb.as_ref().unwrap().len() as u64
            <= REF_RAM_BASE + REF_RAM_SIZE - 0x1_0000
    );
    // MROM holds the `jal x0, 0` safety-net halt instruction.
    assert_eq!(space2.read_u32(GPA::new(REF_MROM_BASE)), 0x0000_006f);
    assert_eq!(space2.read_u32(GPA::new(REF_RAM_BASE)), 0x0000_006f);

    let golden = parse_golden_boot_txt("riscv64-ref_boot_sbi.txt");
    assert_eq!(state2.cpus.len(), 2);
    assert_eq!(state2.cpus[0].power, CpuPower::On);
    assert_eq!(state2.cpus[1], CpuBootState::off());
    assert_eq!(state2.cpus[0].entry, golden[&(0, "pc".into())]);
    assert_eq!(
        priv_num(state2.cpus[0].privilege),
        golden[&(0, "priv_level".into())]
    );
    assert_eq!(gpr_val(&state2.cpus[0], 10), golden[&(0, "a0".into())]);
    assert_eq!(gpr_val(&state2.cpus[0], 11), dtb_addr);
    assert_eq!(
        csr_val(&state2.cpus[0], 0x3A0),
        golden[&(0, "pmpcfg0".into())]
    );
    assert_eq!(
        csr_val(&state2.cpus[0], 0x3B0),
        golden[&(0, "pmpaddr0".into())]
    );
    assert_eq!(
        csr_val(&state2.cpus[0], 0x302),
        golden[&(0, "medeleg".into())]
    );
    assert_eq!(
        csr_val(&state2.cpus[0], 0x303),
        golden[&(0, "mideleg".into())]
    );
    assert_eq!(csr_val(&state2.cpus[0], 0x304), 1 << 7);
    assert_eq!(state2.cpus[1].entry, golden[&(1, "pc".into())]);
    assert_eq!(
        priv_num(state2.cpus[1].privilege),
        golden[&(1, "priv_level".into())]
    );
}

#[test]
fn riscv_fw_dynamic_honors_dt_params_initrd_cmdline_and_virtio_pruning() {
    let custom_dts = r#"
/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "machina,custom-rv";

    aliases {
        serial0 = "/soc/serial@10000000";
    };

    chosen {
        machina,boot-protocol = "riscv-fw-dynamic";
        machina,boot-rom = <&mrom>;
        machina,kernel-offset = <0x400000>;
    };

    cpus {
        #address-cells = <1>;
        #size-cells = <0>;
        cpu0: cpu@0 {
            device_type = "cpu";
            compatible = "riscv";
            reg = <0>;
            status = "okay";
            cpu0_intc: interrupt-controller {
                compatible = "riscv,cpu-intc";
                interrupt-controller;
                #interrupt-cells = <1>;
            };
        };
    };

    memory@80000000 {
        device_type = "memory";
        reg = <0x0 0x80000000 0x0 0x8000000>;
        machina,resizable;
    };

    soc {
        compatible = "simple-bus";
        #address-cells = <2>;
        #size-cells = <2>;
        ranges;

        mrom: rom@2000 {
            compatible = "machina,rom";
            reg = <0x0 0x2000 0x0 0x1000>;
        };

        serial@10000000 {
            compatible = "ns16550a";
            reg = <0x0 0x10000000 0x0 0x100>;
        };

        virtio_mmio@10001000 {
            compatible = "virtio,mmio";
            reg = <0x0 0x10001000 0x0 0x1000>;
            machina,drive = <0>;
            status = "okay";
        };

        virtio_mmio@10002000 {
            compatible = "virtio,mmio";
            reg = <0x0 0x10002000 0x0 0x1000>;
            machina,netdev = <0>;
            status = "disabled";
        };
    };
};
"#;
    let tree = compile_dts_source(custom_dts);
    let mut root = MemoryRegion::container("root", 0x1_0000_0000);
    let (mrom, _) = MemoryRegion::rom("mrom", 0x1000);
    let (ram, _) = MemoryRegion::ram("ram", REF_RAM_SIZE);
    root.add_subregion(mrom, GPA::new(0x2000));
    root.add_subregion(ram, GPA::new(REF_RAM_BASE));
    let space = AddressSpace::new(root);

    let dir = tempfile::tempdir().expect("tempdir");
    let fw = dir.path().join("fw.bin");
    let kernel = dir.path().join("Image");
    let initrd = dir.path().join("initrd.cpio");
    std::fs::write(&fw, [0x93, 0x00, 0x00, 0x00]).unwrap();
    std::fs::write(&kernel, [0x13, 0x05, 0x00, 0x00]).unwrap();
    std::fs::write(&initrd, b"INITRD_PAYLOAD").unwrap();

    let mut opts = BootOptions::new(select_boot_cpu(&tree).unwrap());
    opts.bios = BiosMode::File(fw);
    opts.kernel = Some(kernel);
    opts.initrd = Some(initrd);
    opts.cmdline = Some(String::from("console=ttyS0 root=/dev/ram0"));

    let state = run_boot(&tree, &space, &opts).unwrap();
    assert_eq!(state.cpus[0].entry, 0x2000);
    assert_eq!(space.read_u32(GPA::new(0x2000)), 0x0000_0297);
    assert_eq!(
        space.read(GPA::new(0x2000 + 56), 8),
        REF_RAM_BASE + 0x40_0000
    );
    assert_eq!(
        space.read_u32(GPA::new(REF_RAM_BASE + 0x40_0000)),
        0x0000_0513
    );

    let guest = DeviceTree::from_dtb(state.guest_dtb.as_deref().unwrap())
        .expect("parse guest dtb");
    // Host-only rom and disabled virtio nodes are stripped; active one stays.
    assert!(guest.node_by_path("/soc/rom@2000").is_none());
    assert!(guest.node_by_path("/soc/virtio_mmio@10002000").is_none());
    let vblk = guest
        .node_by_path("/soc/virtio_mmio@10001000")
        .expect("enabled virtio kept");
    assert!(guest.property(vblk, "machina,drive").is_err());

    let chosen = guest.node_by_path("/chosen").expect("chosen");
    assert_eq!(
        guest.get_str(chosen, "stdout-path").unwrap(),
        "/soc/serial@10000000"
    );
    assert_eq!(
        guest.get_str(chosen, "bootargs").unwrap(),
        "console=ttyS0 root=/dev/ram0"
    );
    let initrd_start = guest.get_u64(chosen, "linux,initrd-start").unwrap();
    let initrd_end = guest.get_u64(chosen, "linux,initrd-end").unwrap();
    assert_eq!(initrd_end - initrd_start, 14);
    assert_eq!(read_bytes(&space, initrd_start, 14), b"INITRD_PAYLOAD");
}

#[test]
fn riscv_fw_dynamic_external_dtb_preserves_contents_and_applies_fixups() {
    let ext_dts = r#"
/dts-v1/;
/memreserve/ 0x81000000 0x10000;
/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "user,custom-dtb";
};
"#;
    let ext_tree = compile_dts_source(ext_dts);
    let dir = tempfile::tempdir().expect("tempdir");
    let dtb_path = dir.path().join("user.dtb");
    let initrd_path = dir.path().join("initrd.bin");
    std::fs::write(&dtb_path, ext_tree.to_dtb()).unwrap();
    std::fs::write(&initrd_path, b"USER_INITRD").unwrap();

    let board = compile_riscv64_ref(1);
    let space = ref_address_space();
    let mut opts = BootOptions::new(select_boot_cpu(&board).unwrap());
    opts.bios = BiosMode::None;
    opts.dtb = Some(dtb_path);
    opts.initrd = Some(initrd_path);
    opts.cmdline = Some(String::from("earlycon"));

    let state = RiscvFwDynamicBoot.boot(&board, &space, &opts).unwrap();
    let guest = DeviceTree::from_dtb(state.guest_dtb.as_deref().unwrap())
        .expect("parse guest dtb");
    assert_eq!(guest.compatible(guest.root()), ["user,custom-dtb"]);
    assert_eq!(guest.memory_reservations(), [(0x8100_0000, 0x1_0000)]);
    let chosen = guest.node_by_path("/chosen").expect("chosen added");
    assert_eq!(guest.get_str(chosen, "bootargs").unwrap(), "earlycon");
    let start = guest.get_u64(chosen, "linux,initrd-start").unwrap();
    let end = guest.get_u64(chosen, "linux,initrd-end").unwrap();
    assert_eq!(
        read_bytes(&space, start, (end - start) as usize),
        b"USER_INITRD"
    );
}

#[test]
fn riscv_fw_dynamic_reports_missing_kernel_firmware_and_unmapped_rom() {
    let board = compile_riscv64_ref(1);
    let space = ref_address_space();

    // Builtin mode requires -kernel.
    let mut opts = BootOptions::new(select_boot_cpu(&board).unwrap());
    opts.bios = BiosMode::Builtin;
    let err = RiscvFwDynamicBoot.boot(&board, &space, &opts).unwrap_err();
    assert!(
        matches!(
            err,
            PlatformError::BootKernelMissing {
                protocol: "riscv-fw-dynamic"
            }
        ),
        "{err:?}"
    );

    // Unknown firmware name reports BootFirmwareMissing.
    let missing_fw = compile_dts_source(
        r#"
/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;
    chosen {
        machina,boot-protocol = "riscv-fw-dynamic";
        machina,firmware = "no-such-firmware-blob.bin";
    };
    cpus {
        #address-cells = <1>;
        #size-cells = <0>;
        cpu@0 { device_type = "cpu"; compatible = "riscv"; reg = <0>; };
    };
    memory@80000000 {
        device_type = "memory";
        reg = <0x0 0x80000000 0x0 0x8000000>;
    };
};
"#,
    );
    let opts = BootOptions::new(select_boot_cpu(&missing_fw).unwrap());
    let err = run_boot(&missing_fw, &space, &opts).unwrap_err();
    assert!(
        matches!(&err, PlatformError::BootFirmwareMissing { name }
            if name == "no-such-firmware-blob.bin"),
        "{err:?}"
    );

    // Unmapped MROM reports BootRomUnmapped.
    let mut ram_only = MemoryRegion::container("root", 0x1_0000_0000);
    let (ram, _) = MemoryRegion::ram("ram", REF_RAM_SIZE);
    ram_only.add_subregion(ram, GPA::new(REF_RAM_BASE));
    let ram_space = AddressSpace::new(ram_only);
    let mut opts = BootOptions::new(select_boot_cpu(&board).unwrap());
    opts.bios = BiosMode::None;
    let err = RiscvFwDynamicBoot
        .boot(&board, &ram_space, &opts)
        .unwrap_err();
    assert!(
        matches!(
            err,
            PlatformError::BootRomUnmapped {
                address: REF_MROM_BASE,
                ..
            }
        ),
        "{err:?}"
    );
}

// -- k230-sdk protocol --

const K230_DDR_BASE: u64 = 0x0000_0000;
const K230_DDR_SIZE: u64 = 0x8000_0000;
const K230_BOOTROM_BASE: u64 = 0x9120_0000;
const K230_BOOTROM_SIZE: u64 = 0x0001_0000;

fn compile_k230(smp: u32) -> DeviceTree {
    let root = Path::new(PLATFORM_DIR);
    let board_dts = root.join("boards/canaan/k230/k230.dts");
    let dts_dir = root.join("socs");
    let inc_dir = root.join("include");
    let input = DtsInput {
        file: &board_dts,
        fragments: &[],
        include_dirs: &[dts_dir.as_path(), inc_dir.as_path()],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile k230");
    let mut tree = DeviceTree::from_dtb(&dtb).expect("parse k230");
    let board_file = HwRoot::open(PLATFORM_DIR)
        .expect("open catalog")
        .board("k230")
        .expect("k230")
        .file;
    let fixups = CliFixups {
        smp: Some(smp),
        ..CliFixups::default()
    };
    apply(&mut tree, &board_file, &fixups).expect("apply k230 fixups");
    tree
}

fn k230_address_space() -> AddressSpace {
    let mut root = MemoryRegion::container("root", 0x10_0000_0000);
    let (ddr, _) = MemoryRegion::ram("ddr", K230_DDR_SIZE);
    let (bootrom, _) = MemoryRegion::rom("bootrom", K230_BOOTROM_SIZE);
    root.add_subregion(ddr, GPA::new(K230_DDR_BASE));
    root.add_subregion(bootrom, GPA::new(K230_BOOTROM_BASE));
    AddressSpace::new(root)
}

fn dtb_to_sorted_dts(blob: &[u8]) -> String {
    let mut child = Command::new("dtc")
        .args(["-I", "dtb", "-O", "dts", "-s", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn dtc");
    child
        .stdin
        .as_mut()
        .expect("dtc stdin")
        .write_all(blob)
        .expect("write dtb");
    let out = child.wait_with_output().expect("wait dtc");
    assert!(
        out.status.success(),
        "dtc failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf-8 dts")
}

fn k230_sdk_window_dtb(
    base: u64,
    size: u64,
    rsv: Option<(u64, u64)>,
) -> Vec<u8> {
    let memreserve = match rsv {
        Some((addr, sz)) => format!("/memreserve/ {addr:#x} {sz:#x};\n"),
        None => String::new(),
    };
    let dts = format!(
        "/dts-v1/;\n\
         {memreserve}\
         / {{\n\
         \t#address-cells = <2>;\n\
         \t#size-cells = <2>;\n\
         \tchosen {{ }};\n\
         \tmemory@0 {{\n\
         \t\tdevice_type = \"memory\";\n\
         \t\treg = <{:#x} {:#x} {:#x} {:#x}>;\n\
         \t}};\n\
         \tsoc {{\n\
         \t\tsdhci0@91580000 {{ status = \"okay\"; }};\n\
         \t\tsdhci1@91581000 {{ status = \"okay\"; }};\n\
         \t}};\n\
         }};\n",
        (base >> 32) as u32,
        base as u32,
        (size >> 32) as u32,
        size as u32,
    );
    compile_dts_source(&dts).to_dtb()
}

#[test]
fn k230_sdk_dtb_fixup_and_boot_state_match_wp6_golden() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dtb_path = dir.path().join("sdk.dtb");
    let sdk_blob = test_fixture_dtb_with_sdhci_nodes_bootargs_and_reservations(
        "console=ttyS0,115200 root=/dev/mmcblk0p2 rw",
        &[FdtReservation {
            address: 0x0820_0000,
            size: 0x0010_0000,
        }],
    );
    std::fs::write(&dtb_path, &sdk_blob).unwrap();

    let tree = compile_k230(1);
    assert_eq!(
        BootProtocolId::from_tree(&tree).unwrap(),
        BootProtocolId::K230Sdk
    );
    let space = k230_address_space();
    let mut opts = BootOptions::new(select_boot_cpu(&tree).unwrap());
    opts.bios = BiosMode::None;
    opts.dtb = Some(dtb_path);

    let state = run_boot(&tree, &space, &opts).unwrap();
    let guest_dtb = state.guest_dtb.as_deref().expect("fixed-up dtb");
    let dtb_addr = state.dtb_addr.expect("dtb_addr");
    assert_eq!(dtb_addr & 0x7, 0);
    assert_eq!(read_bytes(&space, dtb_addr, guest_dtb.len()), guest_dtb);

    // Exact match against WP6 k230_sdk_fixup.dts golden fixture.
    let expected_dts = std::fs::read_to_string(
        Path::new(GOLDEN_DIR).join("k230_sdk_fixup.dts"),
    )
    .expect("read k230_sdk_fixup.dts")
    .replace("\r\n", "\n");
    assert_eq!(
        dtb_to_sorted_dts(guest_dtb).replace("\r\n", "\n"),
        expected_dts
    );

    // BootROM reset vector points to DDR base 0 and fixed-up DTB.
    assert_eq!(space.read_u32(GPA::new(K230_BOOTROM_BASE)), 0x0000_0297);
    assert_eq!(space.read(GPA::new(K230_BOOTROM_BASE + 24), 8), 0);
    assert_eq!(space.read(GPA::new(K230_BOOTROM_BASE + 32), 8), dtb_addr);
    assert_eq!(space.read(GPA::new(K230_BOOTROM_BASE + 40), 8), 0x4942_534f);
    assert_eq!(space.read(GPA::new(K230_BOOTROM_BASE + 64), 8), 3);

    // Boot state matches WP6 k230_boot.txt.
    let golden = parse_golden_boot_txt("k230_boot.txt");
    assert_eq!(state.cpus.len(), 1);
    assert_eq!(state.cpus[0].power, CpuPower::On);
    assert_eq!(state.cpus[0].entry, golden[&(0, "pc".into())]);
    assert_eq!(
        priv_num(state.cpus[0].privilege),
        golden[&(0, "priv_level".into())]
    );
    assert_eq!(gpr_val(&state.cpus[0], 10), golden[&(0, "a0".into())]);
    assert_eq!(gpr_val(&state.cpus[0], 11), golden[&(0, "a1".into())]);
    assert_eq!(
        csr_val(&state.cpus[0], 0x3A0),
        golden[&(0, "pmpcfg0".into())]
    );
    assert_eq!(
        csr_val(&state.cpus[0], 0x3B0),
        golden[&(0, "pmpaddr0".into())]
    );
    assert_eq!(
        csr_val(&state.cpus[0], 0x302),
        golden[&(0, "medeleg".into())]
    );
    assert_eq!(
        csr_val(&state.cpus[0], 0x303),
        golden[&(0, "mideleg".into())]
    );
}

#[test]
fn k230_sdk_builtin_matches_wp6_golden_boot_state() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kernel = dir.path().join("Image");
    std::fs::write(&kernel, [0x6f, 0x00, 0x00, 0x00]).unwrap();

    let tree = compile_k230(1);
    let space = k230_address_space();
    let mut opts = BootOptions::new(select_boot_cpu(&tree).unwrap());
    opts.bios = BiosMode::Builtin;
    opts.kernel = Some(kernel);

    let state = run_boot(&tree, &space, &opts).unwrap();
    assert!(state.guest_dtb.is_none());
    assert!(state.dtb_addr.is_none());
    assert_eq!(space.read_u32(GPA::new(K230_BOOTROM_BASE)), 0x0000_006f);
    assert_eq!(space.read_u32(GPA::new(K230_DDR_BASE)), 0x0000_006f);

    let golden = parse_golden_boot_txt("k230_boot_builtin.txt");
    assert_eq!(state.cpus.len(), 1);
    assert_eq!(state.cpus[0].power, CpuPower::On);
    assert_eq!(state.cpus[0].entry, golden[&(0, "pc".into())]);
    assert_eq!(
        priv_num(state.cpus[0].privilege),
        golden[&(0, "priv_level".into())]
    );
    assert_eq!(gpr_val(&state.cpus[0], 10), golden[&(0, "a0".into())]);
    assert_eq!(gpr_val(&state.cpus[0], 11), golden[&(0, "a1".into())]);
    assert_eq!(
        csr_val(&state.cpus[0], 0x3A0),
        golden[&(0, "pmpcfg0".into())]
    );
    assert_eq!(
        csr_val(&state.cpus[0], 0x3B0),
        golden[&(0, "pmpaddr0".into())]
    );
    assert_eq!(
        csr_val(&state.cpus[0], 0x302),
        golden[&(0, "medeleg".into())]
    );
    assert_eq!(
        csr_val(&state.cpus[0], 0x303),
        golden[&(0, "mideleg".into())]
    );
    assert_eq!(csr_val(&state.cpus[0], 0x304), 1 << 7);
}

#[test]
fn k230_sdk_default_firmware_loads_rustsbi_into_sdk_window_with_initrd() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kernel = dir.path().join("Image");
    let dtb = dir.path().join("k230.dtb");
    let initrd = dir.path().join("rootfs.cpio");
    std::fs::write(&kernel, [0x13, 0x00, 0x00, 0x00]).unwrap();
    std::fs::write(
        &dtb,
        k230_sdk_window_dtb(
            0x0820_0000,
            0x07df_f000,
            Some((0x0800_0000, 0x10_0000)),
        ),
    )
    .unwrap();
    std::fs::write(&initrd, b"K230_INITRD_DATA").unwrap();

    let tree = compile_k230(1);
    let space = k230_address_space();
    let mut opts = BootOptions::new(select_boot_cpu(&tree).unwrap());
    opts.bios = BiosMode::Default;
    opts.kernel = Some(kernel);
    opts.dtb = Some(dtb);
    opts.initrd = Some(initrd);
    opts.cmdline = Some(String::from("console=ttyS0,115200"));

    let state = run_boot(&tree, &space, &opts).unwrap();
    assert_eq!(state.cpus[0].entry, K230_BOOTROM_BASE);
    assert_eq!(state.cpus[0].privilege, BootPrivilege::Machine);

    // K230 RustSBI loaded at DDR base 0, kernel in Linux window at 0x0820_0000.
    assert_ne!(space.read_u32(GPA::new(0)), 0);
    assert_eq!(space.read_u32(GPA::new(0x0820_0000)), 0x0000_0013);

    let guest_dtb = state.guest_dtb.as_deref().expect("guest_dtb");
    let dtb_addr = state.dtb_addr.expect("dtb_addr");
    assert_eq!(dtb_addr & 0x7, 0);
    assert!(dtb_addr >= 0x0820_0000);
    assert!(dtb_addr + guest_dtb.len() as u64 <= 0x0820_0000 + 0x07df_f000);

    // Reset vector and fw_dynamic_info in BootROM.
    assert_eq!(space.read(GPA::new(K230_BOOTROM_BASE + 24), 8), 0);
    assert_eq!(space.read(GPA::new(K230_BOOTROM_BASE + 32), 8), dtb_addr);
    assert_eq!(space.read(GPA::new(K230_BOOTROM_BASE + 40), 8), 0x4942_534f);
    assert_eq!(space.read(GPA::new(K230_BOOTROM_BASE + 56), 8), 0x0820_0000);
    assert_eq!(space.read(GPA::new(K230_BOOTROM_BASE + 64), 8), 1);

    // Fixed-up DTB preserves /memreserve/ and updates /chosen.
    let parsed = DeviceTree::from_dtb(guest_dtb).expect("parse fixed dtb");
    assert_eq!(parsed.memory_reservations(), [(0x0800_0000, 0x10_0000)]);
    let chosen = parsed.node_by_path("/chosen").expect("chosen");
    assert_eq!(
        parsed.get_str(chosen, "bootargs").unwrap(),
        "console=ttyS0,115200"
    );
    let initrd_start = parsed.get_u64(chosen, "linux,initrd-start").unwrap();
    let initrd_end = parsed.get_u64(chosen, "linux,initrd-end").unwrap();
    assert_eq!(initrd_end - initrd_start, 16);
    assert_eq!(read_bytes(&space, initrd_start, 16), b"K230_INITRD_DATA");
}

#[test]
fn k230_sdk_builtin_places_kernel_and_dtb_in_unaligned_small_window() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kernel = dir.path().join("Image");
    let dtb = dir.path().join("k230.dtb");
    let mem_base = 0x0820_1000;
    let mem_size = 0x1_0000;
    std::fs::write(&kernel, [0x13, 0x00, 0x00, 0x00]).unwrap();
    std::fs::write(&dtb, k230_sdk_window_dtb(mem_base, mem_size, None))
        .unwrap();

    let tree = compile_k230(1);
    let space = k230_address_space();
    let mut opts = BootOptions::new(select_boot_cpu(&tree).unwrap());
    opts.bios = BiosMode::Builtin;
    opts.kernel = Some(kernel);
    opts.dtb = Some(dtb);

    let state = run_boot(&tree, &space, &opts).unwrap();
    let dtb_addr = state.dtb_addr.expect("dtb_addr");
    let dtb_len = state.guest_dtb.as_ref().unwrap().len() as u64;
    assert_eq!(state.cpus[0].entry, mem_base);
    assert_eq!(gpr_val(&state.cpus[0], 11), dtb_addr);
    assert_eq!(dtb_addr & 0x7, 0);
    assert!(dtb_addr >= mem_base);
    assert!(dtb_addr + dtb_len <= mem_base + mem_size);
    assert_ne!(dtb_addr & 0x1f_ffff, 0);
    assert_eq!(space.read_u32(GPA::new(mem_base)), 0x0000_0013);
}

#[test]
fn k230_sdk_rejects_initrd_without_dtb_and_builtin_without_kernel() {
    let dir = tempfile::tempdir().expect("tempdir");
    let initrd = dir.path().join("initrd");
    std::fs::write(&initrd, b"x").unwrap();

    let tree = compile_k230(1);
    let space = k230_address_space();

    let mut opts = BootOptions::new(select_boot_cpu(&tree).unwrap());
    opts.bios = BiosMode::None;
    opts.initrd = Some(initrd);
    let err = run_boot(&tree, &space, &opts).unwrap_err();
    assert!(
        matches!(
            err,
            PlatformError::BootInvalidOptions {
                protocol: "k230-sdk",
                ..
            }
        ),
        "{err:?}"
    );

    let mut opts = BootOptions::new(select_boot_cpu(&tree).unwrap());
    opts.bios = BiosMode::Builtin;
    let err = run_boot(&tree, &space, &opts).unwrap_err();
    assert!(
        matches!(
            err,
            PlatformError::BootKernelMissing {
                protocol: "k230-sdk"
            }
        ),
        "{err:?}"
    );
}

// -- loongarch-linux protocol --

fn compile_loongarch64_ref(smp: u32) -> DeviceTree {
    let root = HwRoot::open(PLATFORM_DIR).unwrap();
    let target = root.resolve_target("loongarch64-ref").unwrap();
    let fixups = CliFixups {
        smp: Some(smp),
        ..Default::default()
    };
    machina_platform::build_devicetree(&root, &target, &[], &[], &fixups)
        .unwrap()
}

fn loongarch_address_space(tree: &DeviceTree) -> AddressSpace {
    let mut root = MemoryRegion::container("root", u64::MAX);
    let mem = tree.node_by_path("/memory@0").expect("/memory@0");
    for (idx, r) in tree.mmio_ranges(mem).unwrap().into_iter().enumerate() {
        let (ram, _) = MemoryRegion::ram(&format!("ram{idx}"), r.size);
        root.add_subregion(ram, GPA::new(r.addr));
    }
    AddressSpace::new(root)
}

fn read_as_u32(space: &AddressSpace, addr: u64) -> u32 {
    space.read(GPA::new(addr), 4) as u32
}

fn read_as_u64(space: &AddressSpace, addr: u64) -> u64 {
    space.read(GPA::new(addr), 8)
}

#[test]
fn loongarch_linux_matches_wp6_golden_efi_memmap_and_handoff() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kernel = dir.path().join("vmlinux.bin");
    std::fs::write(&kernel, 0x0340_0000u32.to_le_bytes()).unwrap();

    // 1. Verify EFI memory map on -smp 1 (64 MiB) matches golden fixture.
    let tree1 = compile_loongarch64_ref(1);
    let space1 = loongarch_address_space(&tree1);
    let mut opts1 = BootOptions::new(select_boot_cpu(&tree1).unwrap());
    opts1.kernel = Some(kernel.clone());
    let state1 = LoongarchLinuxBoot.boot(&tree1, &space1, &opts1).unwrap();
    let sys_tbl = gpr_val(&state1.cpus[0], 6);
    assert_eq!(sys_tbl, 0x3ff_0000);
    assert_eq!(gpr_val(&state1.cpus[0], 4), 1);
    assert_eq!(gpr_val(&state1.cpus[0], 5), 0x3fe_0000);
    assert_eq!(state1.dtb_addr, Some(0x3fe_2000));

    let nr_tables = read_as_u64(&space1, sys_tbl + 104);
    let cfg_tbl = read_as_u64(&space1, sys_tbl + 112);
    assert_eq!(nr_tables, 2);
    let memmap_addr = read_as_u64(&space1, cfg_tbl + 16);
    let dt_guid_addr = read_as_u64(&space1, cfg_tbl + 24 + 16);
    assert_eq!(dt_guid_addr, 0x3fe_2000);

    let map_size = read_as_u64(&space1, memmap_addr);
    let desc_size = read_as_u64(&space1, memmap_addr + 8);
    let desc_ver = read_as_u32(&space1, memmap_addr + 16);
    let buff_size = read_as_u64(&space1, memmap_addr + 32);
    assert_eq!(desc_size, 40);
    assert_eq!(desc_ver, 1);
    assert_eq!(buff_size, map_size);
    let count = map_size / desc_size;
    let mut actual = String::new();
    for i in 0..count {
        let base = memmap_addr + 40 + i * desc_size;
        let ty = read_as_u32(&space1, base);
        let phys = read_as_u64(&space1, base + 8);
        let pages = read_as_u64(&space1, base + 24);
        let attr = read_as_u64(&space1, base + 32);
        actual.push_str(&format!(
            "type={ty} phys={phys:#x} pages={pages:#x} attr={attr:#x}\n"
        ));
    }
    actual.push_str(&format!(
        "system_table={sys_tbl:#x}\ndevice_tree_guid={dt_guid_addr:#x}\n"
    ));
    let golden_memmap = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/boards/loongarch64-ref_efi_memmap.txt"
    ))
    .unwrap()
    .replace("\r\n", "\n");
    assert_eq!(actual, golden_memmap);

    // 2. Verify -smp 4 handoff registers & secondary boot code match golden.
    let tree4 = compile_loongarch64_ref(4);
    let space4 = loongarch_address_space(&tree4);
    let mut opts4 = BootOptions::new(select_boot_cpu(&tree4).unwrap());
    opts4.kernel = Some(kernel.clone());
    let state4 = LoongarchLinuxBoot.boot(&tree4, &space4, &opts4).unwrap();
    assert_eq!(state4.cpus.len(), 4);
    assert_eq!(state4.cpus[0].power, CpuPower::On);
    assert_eq!(state4.cpus[0].entry, 0x9000_0000_0020_0000);
    assert_eq!(gpr_val(&state4.cpus[0], 4), 1);
    assert_eq!(gpr_val(&state4.cpus[0], 5), 0x3fe_0000);
    assert_eq!(gpr_val(&state4.cpus[0], 6), 0x3ff_0000);
    for idx in 1..4 {
        assert_eq!(state4.cpus[idx].power, CpuPower::On);
        assert_eq!(state4.cpus[idx].entry, 0x9000_0000_0000_1000);
        assert_eq!(gpr_val(&state4.cpus[idx], 4), 0);
        assert_eq!(gpr_val(&state4.cpus[idx], 5), 0x3fe_0000);
        assert_eq!(gpr_val(&state4.cpus[idx], 6), 0);
    }
    assert_eq!(read_as_u32(&space4, 0x1000), 0x0400_302c);

    let guest4 =
        DeviceTree::from_dtb(state4.guest_dtb.as_ref().unwrap()).unwrap();
    let mem4 = guest4.node_by_path("/memory@0").unwrap();
    let ranges4: Vec<(u64, u64)> = guest4
        .mmio_ranges(mem4)
        .unwrap()
        .into_iter()
        .map(|r| (r.addr, r.size))
        .collect();
    assert_eq!(
        ranges4,
        vec![
            (0x0, 0x1000),
            (0x2000, 0x6000),
            (0x18000, 0xfe8000),
            (0x1001000, 0xfff000),
            (0x2010000, 0x1ff0000),
        ]
    );

    // 3. Verify initrd placement and EFI initrd config table entry.
    let initrd = dir.path().join("initrd.bin");
    std::fs::write(&initrd, b"INIT").unwrap();
    let tree_i = compile_loongarch64_ref(1);
    let space_i = loongarch_address_space(&tree_i);
    let mut opts_i = BootOptions::new(select_boot_cpu(&tree_i).unwrap());
    opts_i.kernel = Some(kernel);
    opts_i.initrd = Some(initrd);
    let state_i = LoongarchLinuxBoot.boot(&tree_i, &space_i, &opts_i).unwrap();
    let guest_i =
        DeviceTree::from_dtb(state_i.guest_dtb.as_ref().unwrap()).unwrap();
    let chosen_i = guest_i.node_by_path("/chosen").unwrap();
    assert_eq!(
        guest_i.get_u64(chosen_i, "linux,initrd-start").unwrap(),
        0x3fdf000
    );
    assert_eq!(
        guest_i.get_u64(chosen_i, "linux,initrd-end").unwrap(),
        0x3fdf004
    );
    assert_eq!(read_as_u64(&space_i, 0x3ff_0000 + 104), 3);

    // 4. Missing kernel returns BootKernelMissing.
    let err = LoongarchLinuxBoot
        .boot(
            &tree1,
            &space1,
            &BootOptions::new(select_boot_cpu(&tree1).unwrap()),
        )
        .unwrap_err();
    assert!(matches!(
        err,
        PlatformError::BootKernelMissing {
            protocol: "loongarch-linux"
        }
    ));
}

#[test]
fn loongarch_linux_validation_fw_cfg_and_auto_protocol_selection() {
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. `loongarch64-ref.dts` selects `loongarch-linux` automatically via
    // `build_machine` and populates `fw_cfg` (surviving `reset_and_reload`).
    let kernel = dir.path().join("raw.bin");
    std::fs::write(&kernel, 0x0340_0000u32.to_le_bytes()).unwrap();
    let root = HwRoot::open(PLATFORM_DIR).unwrap();
    let target = root.resolve_target("loongarch64-ref").unwrap();
    let mut opts = machina_platform::MachineOptions::default();
    opts.kernel = Some(kernel.clone());
    opts.cmdline = Some(String::from("console=ttyS0"));
    let mut machine = machina_platform::build_machine(
        &root,
        &target,
        &opts,
        &machina_platform::RuntimeBackends::new(),
    )
    .expect("build loongarch64-ref with auto loongarch-linux protocol");
    assert_eq!(machine.boot().cpus[0].entry, 0x9000_0000_0020_0000);
    assert_eq!(gpr_val(&machine.boot().cpus[0], 4), 1);

    let fw_cfg = machine
        .device::<machina_hw_firmware::dt::FwCfgDt>("/fw_cfg@1e020000")
        .expect("fw_cfg device");
    let check_fw_cfg = || {
        use machina_hw_firmware::keys;
        assert_eq!(
            fw_cfg.device().get_entry(keys::NB_CPUS).unwrap().data.len(),
            2
        );
        assert_eq!(
            fw_cfg.device().get_entry(keys::KERNEL_DATA).unwrap().data,
            0x0340_0000u32.to_le_bytes()
        );
        assert_eq!(
            fw_cfg.device().get_entry(keys::CMDLINE_DATA).unwrap().data,
            b"console=ttyS0\0"
        );
    };
    check_fw_cfg();
    machine.reset_and_reload(&opts).expect("reset_and_reload");
    check_fw_cfg();

    // 2. Oversized raw kernel hitting MMIO hole at 0x100_0000 is rejected.
    let tree1 = compile_loongarch64_ref(1);
    let space1 = loongarch_address_space(&tree1);
    let big_kernel = dir.path().join("too_big.bin");
    std::fs::write(&big_kernel, vec![0u8; 15 * 1024 * 1024]).unwrap();
    let mut big_opts = BootOptions::new(select_boot_cpu(&tree1).unwrap());
    big_opts.kernel = Some(big_kernel);
    let err = LoongarchLinuxBoot
        .boot(&tree1, &space1, &big_opts)
        .unwrap_err();
    assert!(
        matches!(err, PlatformError::BootInvalidOptions { .. }),
        "{err:?}"
    );

    // 3. ELF with wrong e_machine (RISC-V 243) is rejected.
    let mut bad_elf = vec![0u8; 64 + 56 + 4];
    bad_elf[0..4].copy_from_slice(b"\x7fELF");
    bad_elf[4] = 2;
    bad_elf[5] = 1;
    bad_elf[16..18].copy_from_slice(&2u16.to_le_bytes());
    bad_elf[18..20].copy_from_slice(&243u16.to_le_bytes());
    bad_elf[24..32].copy_from_slice(&0x20_0000u64.to_le_bytes());
    bad_elf[32..40].copy_from_slice(&64u64.to_le_bytes());
    bad_elf[54..56].copy_from_slice(&56u16.to_le_bytes());
    bad_elf[56..58].copy_from_slice(&1u16.to_le_bytes());
    let bad_elf_path = dir.path().join("wrong_arch.elf");
    std::fs::write(&bad_elf_path, &bad_elf).unwrap();
    let mut bad_opts = BootOptions::new(select_boot_cpu(&tree1).unwrap());
    bad_opts.kernel = Some(bad_elf_path);
    assert!(matches!(
        LoongarchLinuxBoot.boot(&tree1, &space1, &bad_opts),
        Err(PlatformError::BootImageLoad { .. })
    ));

    // 4. `stdout-path = "serial0:115200n8"` resolves alias & preserves options,
    // and `machina,start-powered-off` on boot CPU is rejected.
    let alias_tree = compile_dts_source(
        r#"/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;
    aliases { serial0 = &uart0; };
    chosen {
        stdout-path = "serial0:115200n8";
        machina,boot-protocol = "loongarch-linux";
    };
    cpus {
        #address-cells = <1>;
        #size-cells = <0>;
        cpu@0 { device_type = "cpu"; compatible = "loongarch,la464"; reg = <0>; };
    };
    memory@0 {
        device_type = "memory";
        reg = <0x0 0x0 0x0 0x4000000>;
    };
    uart0: serial@1fe001e0 {
        compatible = "ns16550a";
        reg = <0x0 0x1fe001e0 0x0 0x8>;
    };
};
"#,
    );
    let alias_space = loongarch_address_space(&alias_tree);
    let mut alias_opts =
        BootOptions::new(select_boot_cpu(&alias_tree).unwrap());
    alias_opts.kernel = Some(kernel.clone());
    let alias_state = LoongarchLinuxBoot
        .boot(&alias_tree, &alias_space, &alias_opts)
        .unwrap();
    let guest_dt =
        DeviceTree::from_dtb(alias_state.guest_dtb.as_ref().unwrap()).unwrap();
    let chosen = guest_dt.node_by_path("/chosen").unwrap();
    assert_eq!(
        guest_dt.get_str(chosen, "stdout-path").unwrap(),
        "/serial@1fe001e0:115200n8"
    );

    // External `-dtb` preserves existing `bootargs` when `-append` is absent.
    let ext_dt = compile_dts_source(
        r#"/dts-v1/;
/ {
    chosen { bootargs = "keep-external-arg"; };
};
"#,
    );
    let ext_dtb = dir.path().join("ext.dtb");
    std::fs::write(&ext_dtb, ext_dt.to_dtb()).unwrap();
    let mut ext_opts = BootOptions::new(select_boot_cpu(&tree1).unwrap());
    ext_opts.kernel = Some(kernel.clone());
    ext_opts.dtb = Some(ext_dtb);
    let ext_state =
        LoongarchLinuxBoot.boot(&tree1, &space1, &ext_opts).unwrap();
    let ext_guest =
        DeviceTree::from_dtb(ext_state.guest_dtb.as_ref().unwrap()).unwrap();
    let ext_chosen = ext_guest.node_by_path("/chosen").unwrap();
    assert_eq!(
        ext_guest.get_str(ext_chosen, "bootargs").unwrap(),
        "keep-external-arg"
    );

    // Boot CPU with `machina,start-powered-off` is rejected.
    let off_tree = compile_dts_source(
        r#"/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;
    chosen { machina,boot-protocol = "loongarch-linux"; };
    cpus {
        #address-cells = <1>;
        #size-cells = <0>;
        cpu@0 {
            device_type = "cpu";
            compatible = "loongarch,la464";
            reg = <0>;
            machina,start-powered-off;
        };
    };
    memory@0 {
        device_type = "memory";
        reg = <0x0 0x0 0x0 0x4000000>;
    };
};
"#,
    );
    let off_space = loongarch_address_space(&off_tree);
    let mut off_opts = BootOptions::new(select_boot_cpu(&off_tree).unwrap());
    off_opts.kernel = Some(kernel);
    assert!(matches!(
        LoongarchLinuxBoot.boot(&off_tree, &off_space, &off_opts),
        Err(PlatformError::BootInvalidOptions { .. })
    ));
}
