//! Tests for `machina,unimplemented-device` and the K230 devicetree drivers.

use std::any::Any;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use machina_core::address::GPA;
use machina_core::machine::NetdevOpts;
use machina_dt::{compile, DeviceTree, DtsInput};
use machina_guest_riscv::riscv::cpu_model::RiscvCpuModel;
use machina_hw_core::block::BlockBackend;
use machina_hw_core::bus::{SysBus, SysBusMapping};
use machina_hw_core::chardev::CharFrontend;
use machina_hw_core::dt::{
    DriverRegistry, DtBackends, DtBuild, DtDevice, DtError, NoBackends,
    PowerHandle,
};
use machina_hw_riscv::dt::{K230GzipDmaDt, K230KpuDt, K230PufsDt, RiscvHartDt};
use machina_hw_sd::dt::SdhciDt;
use machina_hw_storage::MemBackend;
use machina_hw_watchdog::dt::K230WdtDt;
use machina_hw_watchdog::k230::{
    COMP_PARAM_1, COMP_PARAM_1_VAL, COMP_TYPE, COMP_TYPE_VAL, COMP_VERSION,
    COMP_VERSION_VAL, CR, CR_RMOD, CR_WDT_EN, EOI, STAT, STAT_INT, TORR,
};
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MemoryRegion;
use machina_platform::{
    build_devicetree, build_machine, driver_registry, list_compatibles,
    CliFixups, HwRoot, Machine, MachineOptions,
};

const PLATFORM: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../platform");
const K230_MEMMAP: &str = include_str!("../fixtures/boards/k230_memmap.txt");
const K230_IRQ: &str = include_str!("../fixtures/boards/k230_irq.txt");
const K230_IRQ_PATHS: &str =
    include_str!("../fixtures/boards/k230_irq_paths.txt");

const K230_DDR_BASE: u64 = 0x0000_0000;
const K230_DDR_SIZE: u64 = 0x8000_0000;
const K230_KPU_L2_BASE: u64 = 0x8000_0000;
const K230_SRAM_BASE: u64 = 0x8020_0000;
const K230_SRAM_SIZE: u64 = 0x0020_0000;
const K230_KPU_CFG_BASE: u64 = 0x8040_0000;
const K230_FFT_BASE: u64 = 0x8040_0800;
const K230_GZIP_DMA_BASE: u64 = 0x8080_0000;
const K230_WDT0_BASE: u64 = 0x9110_6000;
const K230_WDT1_BASE: u64 = 0x9110_6800;
const K230_BOOTROM_BASE: u64 = 0x9120_0000;
const K230_BOOTROM_SIZE: u64 = 0x0001_0000;
const K230_PUFS_BASE: u64 = 0x9121_0000;
const K230_UART0_BASE: u64 = 0x9140_0000;
const K230_SD0_BASE: u64 = 0x9158_0000;
const K230_PLIC_BASE: u64 = 0x000f_0000_0000;
const K230_CLINT_BASE: u64 = 0x000f_0400_0000;

const PLIC_PENDING: u64 = 0x1000;
const PLIC_ENABLE_BASE: u64 = 0x2000;
const PLIC_ENABLE_STRIDE: u64 = 0x80;
const PLIC_CONTEXT_BASE: u64 = 0x20_0000;
const PLIC_CONTEXT_STRIDE: u64 = 0x1000;

const MIP_MSIP: u64 = 1 << 3;
const MIP_SEIP: u64 = 1 << 9;
const MIP_MEIP: u64 = 1 << 11;

fn compile_dts(dir: &Path, source: &str) -> DeviceTree {
    let path = dir.join("test.dts");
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

fn assemble_tree<'t>(
    tree: &'t DeviceTree,
    registry: &DriverRegistry,
    backends: &dyn DtBackends,
) -> (DtBuild<'t>, SysBus, AddressSpace) {
    let mut sysbus = SysBus::new("sysbus0");
    let build = DtBuild::probe_all(tree, registry, &mut sysbus, backends)
        .expect("probe");
    build.connect_all(&mut sysbus).expect("connect");
    let mut space =
        AddressSpace::new(MemoryRegion::container("system", u64::MAX));
    build
        .post_build_all(&mut sysbus, &mut space)
        .expect("post-build");
    (build, sysbus, space)
}

fn device_at<T: DtDevice>(
    instances: &[machina_hw_core::dt::DtInstance],
    tree: &DeviceTree,
    path: &str,
) -> Arc<T> {
    let node = tree.node_by_path(path).expect("node");
    let instance = instances
        .iter()
        .find(|inst| inst.node == node)
        .unwrap_or_else(|| panic!("no instance for {path}"));
    let any: Arc<dyn Any + Send + Sync> = instance.device.clone();
    any.downcast::<T>()
        .unwrap_or_else(|_| panic!("{path} has another device type"))
}

struct OneDrive {
    drive: Arc<MemBackend>,
}

impl DtBackends for OneDrive {
    fn drive(&self, index: u32) -> Option<Arc<dyn BlockBackend>> {
        (index == 0).then(|| Arc::clone(&self.drive) as Arc<dyn BlockBackend>)
    }

    fn netdev(&self, _index: u32) -> Option<NetdevOpts> {
        None
    }

    fn chardev(&self, _path: &str) -> Option<CharFrontend> {
        None
    }

    fn power(&self) -> Option<PowerHandle> {
        None
    }
}

/// Writes a minimal RISC-V ET_EXEC ELF at `addr` for `build_machine`.
fn write_elf(dir: &Path, addr: u64) -> PathBuf {
    const PHDR_OFFSET: u64 = 64;
    const PAYLOAD_OFFSET: u64 = 0x1000;
    let mut elf = Vec::new();
    elf.extend_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1, 0]);
    elf.extend_from_slice(&[0; 8]);
    elf.extend_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    elf.extend_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    elf.extend_from_slice(&1u32.to_le_bytes());
    elf.extend_from_slice(&addr.to_le_bytes());
    elf.extend_from_slice(&PHDR_OFFSET.to_le_bytes());
    elf.extend_from_slice(&0u64.to_le_bytes());
    elf.extend_from_slice(&0u32.to_le_bytes());
    elf.extend_from_slice(&64u16.to_le_bytes());
    elf.extend_from_slice(&56u16.to_le_bytes());
    elf.extend_from_slice(&1u16.to_le_bytes());
    elf.extend_from_slice(&64u16.to_le_bytes());
    elf.extend_from_slice(&[0; 4]);
    assert_eq!(elf.len() as u64, PHDR_OFFSET);
    elf.extend_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    elf.extend_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
    elf.extend_from_slice(&PAYLOAD_OFFSET.to_le_bytes());
    elf.extend_from_slice(&addr.to_le_bytes());
    elf.extend_from_slice(&addr.to_le_bytes());
    elf.extend_from_slice(&4u64.to_le_bytes());
    elf.extend_from_slice(&4u64.to_le_bytes());
    elf.extend_from_slice(&PAYLOAD_OFFSET.to_le_bytes());
    elf.resize(PAYLOAD_OFFSET as usize, 0);
    elf.extend_from_slice(&0x0000_006fu32.to_le_bytes()); // j .
    let path = dir.join("kernel.elf");
    std::fs::write(&path, elf).expect("write elf");
    path
}

/// Builds the real `k230` board through `machina_platform::build_machine`,
/// overriding `/chosen/machina,boot-protocol` to `"elf"` because the
/// `k230-sdk` protocol is not yet implemented in `machina-platform`.
fn build_k230_machine(dir: &Path, smp: Option<u32>) -> Machine {
    let overlay = dir.join("elf-boot.overlay");
    std::fs::write(
        &overlay,
        "/ { chosen { machina,boot-protocol = \"elf\"; }; };\n",
    )
    .expect("write overlay");
    let kernel = write_elf(dir, K230_DDR_BASE);
    let root = HwRoot::open(PLATFORM).expect("open catalog");
    let target = root.resolve_target("k230").expect("resolve k230");
    let options = MachineOptions {
        overlays: vec![overlay],
        fixups: CliFixups {
            smp,
            ..CliFixups::default()
        },
        kernel: Some(kernel),
        ..MachineOptions::default()
    };
    build_machine(&root, &target, &options, &NoBackends).expect("build k230")
}

fn parse_hex(text: &str) -> u64 {
    u64::from_str_radix(text.trim_start_matches("0x"), 16).expect("hex")
}

fn k230_snapshot_windows() -> Vec<(u64, u64, String, String)> {
    K230_MEMMAP
        .lines()
        .map(|line| {
            let mut fields = line.split_whitespace();
            let base = parse_hex(fields.next().expect("base"));
            let size = parse_hex(fields.next().expect("size"));
            let owner = fields.next().expect("owner").to_string();
            let name = fields.next().expect("name").to_string();
            (base, size, owner, name)
        })
        .collect()
}

fn k230_snapshot_sources() -> Vec<(String, u32)> {
    K230_IRQ
        .lines()
        .map(|line| {
            let (name, source) =
                line.split_once(" plic_source=").expect("line");
            (name.to_string(), source.parse().expect("source"))
        })
        .collect()
}

fn hart_mip(machine: &Machine, hart_id: u32) -> Arc<AtomicU64> {
    machine
        .instances()
        .iter()
        .find_map(|inst| {
            let dev: &dyn Any = &*inst.device;
            dev.downcast_ref::<RiscvHartDt>()
                .filter(|h| h.hart_id() == hart_id)
                .map(|h| Arc::clone(h.mip()))
        })
        .expect("hart device")
}

// -- machina,unimplemented-device --

#[test]
fn unimplemented_device_reads_zero_and_ignores_writes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tree = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            #address-cells = <2>;
            #size-cells = <2>;
            stub@10000000 {
                compatible = "machina,unimplemented-device";
                reg = <0x0 0x10000000 0x0 0x1000>;
            };
            multi@20000000 {
                compatible = "machina,unimplemented-device";
                reg = <0x0 0x20000000 0x0 0x400>,
                      <0x0 0x20001000 0x0 0x800>;
            };
        };
        "#,
    );
    let mut registry = DriverRegistry::new();
    registry
        .add(machina_hw_misc::dt::dt_drivers())
        .expect("register misc");
    let (_build, sysbus, space) = assemble_tree(&tree, &registry, &NoBackends);

    assert!(sysbus.mappings().contains(&SysBusMapping {
        owner: String::from("stub@10000000"),
        name: String::from("stub@10000000"),
        base: GPA::new(0x1000_0000),
        size: 0x1000,
    }));
    assert!(sysbus.mappings().contains(&SysBusMapping {
        owner: String::from("multi@20000000.0"),
        name: String::from("multi@20000000.0"),
        base: GPA::new(0x2000_0000),
        size: 0x400,
    }));
    assert!(sysbus.mappings().contains(&SysBusMapping {
        owner: String::from("multi@20000000.1"),
        name: String::from("multi@20000000.1"),
        base: GPA::new(0x2000_1000),
        size: 0x800,
    }));

    for (base, size) in [
        (0x1000_0000u64, 0x1000u64),
        (0x2000_0000, 0x400),
        (0x2000_1000, 0x800),
    ] {
        assert!(space.is_mapped(GPA::new(base), 4));
        assert!(space.is_mapped(GPA::new(base + size - 4), 4));
        assert!(!space.is_mapped(GPA::new(base + size), 4));
        for width in [1u32, 2, 4, 8] {
            space.write(GPA::new(base), width, 0xdead_beef_cafe_babe);
            assert_eq!(space.read(GPA::new(base), width), 0);
        }
    }
}

#[test]
fn unimplemented_device_rejects_empty_and_zero_size_reg() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut registry = DriverRegistry::new();
    registry
        .add(machina_hw_misc::dt::dt_drivers())
        .expect("register misc");

    for reg in ["<>", "<0x0 0x1000 0x0 0x0>"] {
        let dts = format!(
            r#"
            /dts-v1/;
            / {{
                #address-cells = <2>;
                #size-cells = <2>;
                stub@1000 {{
                    compatible = "machina,unimplemented-device";
                    reg = {reg};
                }};
            }};
            "#
        );
        let tree = compile_dts(dir.path(), &dts);
        let mut sysbus = SysBus::new("sysbus0");
        let err = match DtBuild::probe_all(
            &tree,
            &registry,
            &mut sysbus,
            &NoBackends,
        ) {
            Ok(_) => panic!("reg = {reg} must be rejected"),
            Err(err) => err,
        };
        assert!(
            matches!(&err, DtError::InvalidProperty { node, prop, .. }
                if node == "/stub@1000" && prop == "reg"),
            "{err:?}"
        );
    }
}

// -- K230 device drivers --

#[test]
fn k230_kpu_honors_reg_names_and_rejects_invalid_windows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tree = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            #address-cells = <2>;
            #size-cells = <2>;
            kpu@80400000 {
                compatible = "machina,k230-kpu";
                reg = <0x0 0x80400000 0x0 0x800>,
                      <0x0 0x80000000 0x0 0x200000>;
                reg-names = "cfg", "l2-cache";
            };
        };
        "#,
    );
    let registry = driver_registry().expect("registry");
    let (build, _sysbus, space) = assemble_tree(&tree, &registry, &NoBackends);

    // CFG scratch retains writes; L2-cache is a zero stub.
    space.write(GPA::new(K230_KPU_CFG_BASE + 0x10), 4, 0x1234_5678);
    assert_eq!(
        space.read(GPA::new(K230_KPU_CFG_BASE + 0x10), 4),
        0x1234_5678
    );
    space.write(GPA::new(K230_KPU_L2_BASE), 4, 0xffff_ffff);
    assert_eq!(space.read(GPA::new(K230_KPU_L2_BASE), 4), 0);

    let kpu: Arc<K230KpuDt> =
        device_at(build.instances(), &tree, "/kpu@80400000");
    kpu.reset();
    assert_eq!(space.read(GPA::new(K230_KPU_CFG_BASE + 0x10), 4), 0);

    // Missing "cfg" in reg-names is rejected.
    let bad_names = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            #address-cells = <2>;
            #size-cells = <2>;
            kpu@80000000 {
                compatible = "machina,k230-kpu";
                reg = <0x0 0x80000000 0x0 0x200000>,
                      <0x0 0x80400000 0x0 0x800>;
                reg-names = "l2-cache", "other";
            };
        };
        "#,
    );
    let mut sysbus = SysBus::new("sysbus0");
    let err = match DtBuild::probe_all(
        &bad_names,
        &registry,
        &mut sysbus,
        &NoBackends,
    ) {
        Ok(_) => panic!("missing cfg reg-name must fail"),
        Err(err) => err,
    };
    assert!(
        matches!(&err, DtError::InvalidProperty { prop, .. }
            if prop == "reg-names"),
        "{err:?}"
    );
}

#[test]
fn k230_device_drivers_reject_too_small_windows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = driver_registry().expect("registry");

    let cases = [
        ("machina,k230-gzip-dma", 0xbfffu32),
        ("machina,k230-pufs", 0x7fffu32),
        ("machina,k230-wdt", 0xffu32),
        ("snps,dwcmshc-sdhci", 0xfffu32),
    ];
    for (compat, size) in cases {
        let dts = format!(
            r#"
            /dts-v1/;
            / {{
                #address-cells = <2>;
                #size-cells = <2>;
                dev@10000000 {{
                    compatible = "{compat}";
                    reg = <0x0 0x10000000 0x0 {size:#x}>;
                }};
            }};
            "#
        );
        let tree = compile_dts(dir.path(), &dts);
        let mut sysbus = SysBus::new("sysbus0");
        let err = match DtBuild::probe_all(
            &tree,
            &registry,
            &mut sysbus,
            &NoBackends,
        ) {
            Ok(_) => panic!("{compat} window {size:#x} must fail"),
            Err(err) => err,
        };
        assert!(
            matches!(&err, DtError::InvalidProperty { node, prop, .. }
                if node == "/dev@10000000" && prop == "reg"),
            "{compat}: {err:?}"
        );
    }
}

#[test]
fn sdhci_driver_attaches_card_when_drive_is_supplied() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tree = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            #address-cells = <2>;
            #size-cells = <2>;
            mmc@91581000 {
                compatible = "snps,dwcmshc-sdhci";
                reg = <0x0 0x91581000 0x0 0x1000>;
                machina,drive = <0>;
            };
        };
        "#,
    );
    let registry = driver_registry().expect("registry");
    let backends = OneDrive {
        drive: Arc::new(MemBackend::new(vec![0u8; 4096], false)),
    };
    let (build, _sysbus, space) = assemble_tree(&tree, &registry, &backends);

    let sdhci: Arc<SdhciDt> =
        device_at(build.instances(), &tree, "/mmc@91581000");
    assert!(sdhci.bus().get_inserted());

    // Capabilities bit 22 = SDMA; Present State bit 16 = Card Inserted.
    let caps = space.read(GPA::new(0x9158_1000 + 0x40), 4);
    let present = space.read(GPA::new(0x9158_1000 + 0x24), 4);
    assert_ne!(caps & (1 << 22), 0);
    assert_ne!(present & (1 << 16), 0);
}

// -- Full K230 board assembly from catalog --

#[test]
fn k230_catalog_tree_binds_every_device_without_unclaimed_peripherals() {
    let root = HwRoot::open(PLATFORM).expect("open catalog");
    let target = root.resolve_target("k230").expect("resolve k230");
    let registry = driver_registry().expect("registry");

    for smp in [1u32, 2] {
        let fixups = CliFixups {
            smp: Some(smp),
            ..CliFixups::default()
        };
        let tree = build_devicetree(&root, &target, &[], &[], &fixups)
            .expect("build k230 dt");
        let (build, _sysbus, _space) =
            assemble_tree(&tree, &registry, &NoBackends);

        let mut unbound: Vec<String> = build
            .plan()
            .unbound
            .iter()
            .map(|n| tree.path(*n).expect("path").to_string())
            .collect();
        unbound.sort();

        // Only the board root, transparent simple-bus, and per-hart
        // cpu-intc children (served by their parent hart driver) stay
        // unbound.
        let mut expected = vec![String::from("/"), String::from("/soc")];
        for hart in 0..smp {
            expected.push(format!("/cpus/cpu@{hart}/interrupt-controller"));
        }
        expected.sort();
        assert_eq!(unbound, expected, "smp {smp}");
    }
}

#[test]
fn k230_machine_memory_map_matches_golden_snapshot_bases_and_sizes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let machine = build_k230_machine(dir.path(), Some(2));
    let snapshot = k230_snapshot_windows();

    let mut found: Vec<(u64, u64, String, String)> = machine
        .sysbus()
        .mappings()
        .iter()
        .map(|m| (m.base.0, m.size, m.owner.clone(), m.name.clone()))
        .collect();
    found.sort();

    assert_eq!(found.len(), snapshot.len(), "sysbus window count");
    for (base, size, owner, _) in &snapshot {
        assert!(
            found.iter().any(|w| w.0 == *base && w.1 == *size),
            "snapshot window {owner} at {base:#x}+{size:#x} missing"
        );
    }
    for (base, size, owner, name) in &found {
        assert!(
            snapshot.iter().any(|s| s.0 == *base && s.1 == *size),
            "extra DT window {owner} ({name}) at {base:#x}+{size:#x}"
        );
    }

    // Intentional naming difference: DT drivers name windows after their
    // devicetree node (`watchdog@91106000`, `serial@91400000`,
    // `kpu@80000000.cfg`, ...) instead of legacy K230Machine identifiers
    // (`k230-wdt0`, `uart0`, `k230-kpu-cfg`, ...).
    let owners: BTreeSet<&str> = found.iter().map(|w| w.2.as_str()).collect();
    for expected_owner in [
        "kpu@80000000",
        "dma@80800000",
        "watchdog@91106000",
        "watchdog@91106800",
        "pufs@91210000",
        "serial@91400000",
        "mmc@91580000",
        "mmc@91581000",
        "plic@f00000000",
        "clint@f04000000",
        "fft@80400800",
        "flash@c0000000",
    ] {
        assert!(owners.contains(expected_owner), "missing {expected_owner}");
    }
    for legacy_owner in ["k230-kpu", "k230-wdt0", "uart0", "plic0", "aclint0"] {
        assert!(!owners.contains(legacy_owner), "unexpected {legacy_owner}");
    }
}

#[test]
fn k230_machine_maps_ddr_sram_bootrom_and_real_devices() {
    let dir = tempfile::tempdir().expect("tempdir");
    let machine = build_k230_machine(dir.path(), Some(2));
    let space = machine.address_space();

    // Two T-Head C908 harts are probed.
    let harts: Vec<&RiscvHartDt> = machine
        .instances()
        .iter()
        .filter_map(|inst| {
            let dev: &dyn Any = &*inst.device;
            dev.downcast_ref::<RiscvHartDt>()
        })
        .collect();
    assert_eq!(harts.len(), 2);
    assert_eq!(harts[0].hart_id(), 0);
    assert_eq!(harts[0].model(), RiscvCpuModel::TheadC908);
    assert_eq!(harts[1].hart_id(), 1);
    assert_eq!(harts[1].model(), RiscvCpuModel::TheadC908);

    // DDR RAM (2 GiB at 0x0), SRAM (2 MiB at 0x8020_0000), and BootROM
    // (64 KiB read-only at 0x9120_0000).
    let ddr_probe = GPA::new(K230_DDR_BASE + 0x2000);
    space.write_u32(ddr_probe, 0xfeed_face);
    assert_eq!(space.read_u32(ddr_probe), 0xfeed_face);
    assert!(space.is_mapped(GPA::new(K230_DDR_BASE + K230_DDR_SIZE - 4), 4));

    let sram_probe = GPA::new(K230_SRAM_BASE + 0x100);
    space.write_u32(sram_probe, 0x1122_3344);
    assert_eq!(space.read_u32(sram_probe), 0x1122_3344);
    assert!(space.is_mapped(GPA::new(K230_SRAM_BASE + K230_SRAM_SIZE - 4), 4));

    let rom_probe = GPA::new(K230_BOOTROM_BASE);
    assert!(space.is_mapped(rom_probe, 4));
    assert!(
        space.is_mapped(GPA::new(K230_BOOTROM_BASE + K230_BOOTROM_SIZE - 4), 4)
    );
    space.write_u32(rom_probe, 0xdead_beef);
    assert_eq!(space.read_u32(rom_probe), 0);

    // Real K230 devices respond at their hardware addresses.
    space.write(GPA::new(K230_KPU_CFG_BASE + 0x20), 4, 0xcafe_babe);
    assert_eq!(
        space.read(GPA::new(K230_KPU_CFG_BASE + 0x20), 4),
        0xcafe_babe
    );
    space.write(GPA::new(K230_KPU_L2_BASE), 4, 0xffff_ffff);
    assert_eq!(space.read(GPA::new(K230_KPU_L2_BASE), 4), 0);

    space.write(GPA::new(K230_GZIP_DMA_BASE + 0x8008), 4, 0x1234);
    assert_eq!(space.read(GPA::new(K230_GZIP_DMA_BASE + 0x8008), 4), 0x1234);

    assert_eq!(space.read(GPA::new(K230_PUFS_BASE), 4), 0x5044_30d6);
    space.write(GPA::new(K230_PUFS_BASE + 0x818), 4, 0x03);
    assert_eq!(space.read(GPA::new(K230_PUFS_BASE + 0x818), 4), 0x03);

    assert_eq!(
        space.read(GPA::new(K230_WDT0_BASE + COMP_TYPE), 4),
        u64::from(COMP_TYPE_VAL)
    );
    assert_eq!(
        space.read(GPA::new(K230_WDT0_BASE + COMP_VERSION), 4),
        u64::from(COMP_VERSION_VAL)
    );
    assert_eq!(
        space.read(GPA::new(K230_WDT1_BASE + COMP_PARAM_1), 4),
        u64::from(COMP_PARAM_1_VAL)
    );

    // Shifted DW-APB UART0 (reg-shift = 2): LSR idle at offset 5 * 4.
    assert_eq!(
        space.read(GPA::new(K230_UART0_BASE + 5 * 4), 4) & 0x60,
        0x60
    );

    // SDHCI0 reports SDMA capability (bit 22) and no card inserted.
    let sd0_caps = space.read(GPA::new(K230_SD0_BASE + 0x40), 4);
    let sd0_present = space.read(GPA::new(K230_SD0_BASE + 0x24), 4);
    assert_ne!(sd0_caps & (1 << 22), 0);
    assert_eq!(sd0_present & (1 << 16), 0);

    // Unimplemented stub window (fft@80400800) reads zero and drops writes.
    space.write(GPA::new(K230_FFT_BASE), 4, 0xdead_beef);
    assert_eq!(space.read(GPA::new(K230_FFT_BASE), 4), 0);

    // Concrete DT device wrappers can be downcast for DMA/runtime control.
    let _: Arc<K230GzipDmaDt> =
        device_at(machine.instances(), machine.tree(), "/soc/dma@80800000");
    let _: Arc<K230PufsDt> =
        device_at(machine.instances(), machine.tree(), "/soc/pufs@91210000");
    let _: Arc<SdhciDt> =
        device_at(machine.instances(), machine.tree(), "/soc/mmc@91580000");
}

#[test]
fn k230_machine_irq_wiring_matches_golden_snapshots() {
    let dir = tempfile::tempdir().expect("tempdir");
    let machine = build_k230_machine(dir.path(), Some(2));
    let tree = machine.tree();
    let space = machine.address_space();
    let plic = tree.node_by_path("/soc/plic@f00000000").expect("plic");
    let plic_domain = machine.irq_domains().get(&plic).expect("plic domain");

    // Every source in k230_irq.txt maps through the PLIC domain.
    let device_paths = [
        ("SD0", "/soc/mmc@91580000"),
        ("SD1", "/soc/mmc@91581000"),
        ("UART0", "/soc/serial@91400000"),
        ("UART1", "/soc/serial@91401000"),
        ("UART2", "/soc/serial@91402000"),
        ("UART3", "/soc/serial@91403000"),
        ("UART4", "/soc/serial@91404000"),
        ("WDT0", "/soc/watchdog@91106000"),
        ("WDT1", "/soc/watchdog@91106800"),
    ];
    let sources = k230_snapshot_sources();
    assert_eq!(sources.len(), device_paths.len());
    for (name, source) in &sources {
        let (_, path) = device_paths
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("unmapped snapshot IRQ {name}"));
        let node = tree.node_by_path(path).expect("device node");
        let specs = tree.interrupts(node).expect("interrupts");
        assert_eq!(specs.len(), 1, "{path}");
        assert_eq!(specs[0].controller, plic, "{path}");
        assert_eq!(specs[0].cells, [*source], "{name}");
        plic_domain.map(&specs[0].cells).expect("plic maps source");
    }

    // Verify k230_irq_paths.txt routing live across both harts:
    // 1. CLINT MSIP reaches hart0:3 and hart1:3 independently.
    assert!(K230_IRQ_PATHS.contains("aclint -> hart0:3"));
    assert!(K230_IRQ_PATHS.contains("aclint -> hart1:3"));
    let (mip0, mip1) = (hart_mip(&machine, 0), hart_mip(&machine, 1));
    space.write(GPA::new(K230_CLINT_BASE), 4, 1);
    assert_eq!(mip0.load(Ordering::SeqCst), MIP_MSIP);
    assert_eq!(mip1.load(Ordering::SeqCst), 0);
    space.write(GPA::new(K230_CLINT_BASE), 4, 0);
    space.write(GPA::new(K230_CLINT_BASE + 4), 4, 1);
    assert_eq!(mip0.load(Ordering::SeqCst), 0);
    assert_eq!(mip1.load(Ordering::SeqCst), MIP_MSIP);
    space.write(GPA::new(K230_CLINT_BASE + 4), 4, 0);
    assert_eq!(mip1.load(Ordering::SeqCst), 0);

    // 2. WDT0 timeout (PLIC source 107) reaches hart0 MEI (ctx 0) and
    //    hart1 SEI (ctx 3), matching k230_irq_paths.txt.
    assert!(K230_IRQ_PATHS.contains("wdt0 -> plic:107 -> hart0:0:11"));
    assert!(K230_IRQ_PATHS.contains("wdt0 -> plic:107 -> hart1:3:9"));
    let src = 107u64;
    let word = src / 32;
    let bit = 1u64 << (src % 32);
    // Priority = 1 for source 107; threshold = 0 and enable for ctx 0 & 3.
    space.write(GPA::new(K230_PLIC_BASE + src * 4), 4, 1);
    for ctx in [0u64, 3] {
        space.write(
            GPA::new(
                K230_PLIC_BASE
                    + PLIC_ENABLE_BASE
                    + ctx * PLIC_ENABLE_STRIDE
                    + word * 4,
            ),
            4,
            bit,
        );
        space.write(
            GPA::new(
                K230_PLIC_BASE + PLIC_CONTEXT_BASE + ctx * PLIC_CONTEXT_STRIDE,
            ),
            4,
            0,
        );
    }

    let wdt0: Arc<K230WdtDt> =
        device_at(machine.instances(), tree, "/soc/watchdog@91106000");
    space.write(GPA::new(K230_WDT0_BASE + TORR), 4, 0);
    space.write(
        GPA::new(K230_WDT0_BASE + CR),
        4,
        u64::from(CR_RMOD | CR_WDT_EN),
    );
    wdt0.device().trigger_timeout();

    assert_ne!(
        space.read(GPA::new(K230_WDT0_BASE + STAT), 4) & u64::from(STAT_INT),
        0
    );
    assert_ne!(
        space.read(GPA::new(K230_PLIC_BASE + PLIC_PENDING + word * 4), 4) & bit,
        0
    );
    assert_eq!(mip0.load(Ordering::SeqCst), MIP_MEIP);
    assert_eq!(mip1.load(Ordering::SeqCst), MIP_SEIP);

    // Clearing WDT0 via EOI drops the line; claiming and completing on
    // PLIC context 0 clears pending and drops both harts' MIP bits.
    space.write(GPA::new(K230_WDT0_BASE + EOI), 4, 1);
    let claim0 = GPA::new(K230_PLIC_BASE + PLIC_CONTEXT_BASE + 4);
    assert_eq!(space.read(claim0, 4), src);
    space.write(claim0, 4, src);
    assert_eq!(mip0.load(Ordering::SeqCst), 0);
    assert_eq!(mip1.load(Ordering::SeqCst), 0);
}

#[test]
fn registry_lists_all_k230_and_unimplemented_compatibles() {
    let entries = list_compatibles();
    let names: BTreeSet<&str> = entries.iter().map(|e| e.compatible).collect();
    for compat in [
        "machina,unimplemented-device",
        "machina,k230-kpu",
        "machina,k230-gzip-dma",
        "machina,k230-pufs",
        "machina,k230-wdt",
        "snps,dwcmshc-sdhci",
        "snps,dw-apb-uart",
        "thead,c908",
        "thead,c900-plic",
        "thead,c900-clint",
        "mmio-sram",
        "machina,rom",
    ] {
        assert!(names.contains(compat), "missing compatible {compat}");
    }
}
