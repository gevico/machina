//! End-to-end golden snapshot parity tests verifying `machina-platform`
//! against the WP6 board fixtures under `tests/fixtures/boards/`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;

use machina_core::address::GPA;
use machina_dt::{DeviceTree, NodeId};
use machina_hw_core::fdt::FdtBuilder;
use machina_hw_intc::dt::{ClintDt, PlicDt};
use machina_hw_storage::FileBackend;
use machina_platform::{
    build_machine, BiosMode, BootPrivilege, CpuBootState, HwRoot, Machine,
    MachineOptions, RuntimeBackends,
};

const LOONGARCH_BOOT_PARAM_WINDOW_SIZE: u64 = 0x2_0000;
const LOONGARCH_BOOT_MEMMAP_OFFSET: u64 = 0x1_2000;
const LOONGARCH_EFI_SYSTEM_TABLE_SIGNATURE: u64 = 0x5453_5953_2049_4249;
const LOONGARCH_EFI_CONFIG_TABLE_SIZE: u64 = 24;
const LOONGARCH_EFI_BOOT_MEMMAP_SIZE: usize = 40;
const LOONGARCH_EFI_MEMORY_DESC_SIZE: usize = 40;
const LOONGARCH_DEVICE_TREE_GUID: [u8; 16] = [
    0xd5, 0x21, 0xb6, 0xb1, 0x9c, 0xf1, 0xa5, 0x41, 0x83, 0x0b, 0xd9, 0x15,
    0x2c, 0x69, 0xaa, 0xe0,
];
const LOONGARCH_DEFAULT_RAM_END: u64 = 64 * 1024 * 1024;

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join("boards")
        .join(name)
}

fn read_golden(name: &str) -> String {
    let path = golden_path(name);
    fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read golden {}: {e}", path.display()))
        .replace("\r\n", "\n")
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
    assert!(
        output.status.success(),
        "dtc failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("dtc output UTF-8")
        .replace("\r\n", "\n")
}

fn build_board(
    board: &str,
    opts: &MachineOptions,
    backends: &RuntimeBackends,
) -> Machine {
    let root = HwRoot::embedded();
    let target = root.resolve_target(board).expect("resolve board");
    build_machine(&root, &target, opts, backends)
        .unwrap_or_else(|e| panic!("build {board}: {e}"))
}

fn compile_golden_dts(name: &str) -> DeviceTree {
    let path = golden_path(name);
    let input = machina_dt::DtsInput {
        file: &path,
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let blob = machina_dt::compile(&input).expect("compile golden dts");
    DeviceTree::from_dtb(&blob).expect("parse golden dtb")
}

/// Asserts that `actual` guest DTB matches the WP6 golden DTS on every node
/// path, non-phandle property, and phandle-resolved interrupt route.
fn assert_dt_matches_golden(name: &str, actual: &DeviceTree) {
    let expected = compile_golden_dts(name);

    fn collect(
        dt: &DeviceTree,
        node: NodeId,
        out: &mut BTreeMap<String, NodeId>,
    ) {
        let path = dt.path(node).unwrap().to_string();
        if path == "/__symbols__"
            || path == "/aliases"
            || path == "/cpus/cpu-map"
            || path.starts_with("/cpus/cpu-map/")
        {
            return;
        }
        out.insert(path, node);
        for &child in dt.children(node).unwrap() {
            collect(dt, child, out);
        }
    }

    let mut exp_nodes = BTreeMap::new();
    let mut act_nodes = BTreeMap::new();
    collect(&expected, expected.root(), &mut exp_nodes);
    collect(actual, actual.root(), &mut act_nodes);

    let exp_keys: Vec<_> = exp_nodes.keys().collect();
    let act_keys: Vec<_> = act_nodes.keys().collect();
    assert_eq!(act_keys, exp_keys, "node set mismatch vs {name}");

    for (path, &exp_node) in &exp_nodes {
        let act_node = act_nodes[path];
        let skip = |p: &str| {
            matches!(
                p,
                "phandle"
                    | "linux,phandle"
                    | "interrupt-parent"
                    | "interrupts-extended"
                    | "rng-seed"
            )
        };
        let mut exp_props: Vec<&str> = expected
            .property_names(exp_node)
            .unwrap()
            .into_iter()
            .filter(|p| !skip(p))
            .collect();
        let mut act_props: Vec<&str> = actual
            .property_names(act_node)
            .unwrap()
            .into_iter()
            .filter(|p| !skip(p))
            .collect();
        exp_props.sort_unstable();
        act_props.sort_unstable();
        assert_eq!(act_props, exp_props, "properties at {path} vs {name}");

        for prop in exp_props {
            let ev = expected.property(exp_node, prop).unwrap();
            let av = actual.property(act_node, prop).unwrap();
            assert_eq!(av, ev, "property {path}/{prop} vs {name}");
        }

        // Compare `interrupt-parent` by resolved target path (independent of
        // assigned phandle numbers).
        let exp_ip =
            expected
                .get_u32(exp_node, "interrupt-parent")
                .ok()
                .map(|ph| {
                    expected
                        .node_by_phandle(ph)
                        .and_then(|n| expected.path(n).ok())
                        .expect("expected interrupt-parent phandle")
                });
        let act_ip =
            actual.get_u32(act_node, "interrupt-parent").ok().map(|ph| {
                actual
                    .node_by_phandle(ph)
                    .and_then(|n| actual.path(n).ok())
                    .expect("actual interrupt-parent phandle")
            });
        assert_eq!(
            act_ip, exp_ip,
            "resolved interrupt-parent mismatch at {path} vs {name}"
        );

        // Compare `interrupts-extended` by resolved `(target_path, cells)`.
        let resolve_ie = |tree: &DeviceTree, node: NodeId| {
            let Ok(cells) = tree.get_u32_list(node, "interrupts-extended")
            else {
                return None;
            };
            let mut entries = Vec::new();
            let mut i = 0;
            while i < cells.len() {
                let target = tree
                    .node_by_phandle(cells[i])
                    .expect("interrupts-extended phandle");
                let target_path = tree.path(target).unwrap().to_string();
                let ncells = tree
                    .get_u32(target, "#interrupt-cells")
                    .unwrap_or(1) as usize;
                let spec = cells[i + 1..i + 1 + ncells].to_vec();
                entries.push((target_path, spec));
                i += 1 + ncells;
            }
            Some(entries)
        };
        assert_eq!(
            resolve_ie(actual, act_node),
            resolve_ie(&expected, exp_node),
            "resolved interrupts-extended mismatch at {path} vs {name}"
        );
    }
}

fn riscv_boot_state_text(cpus: &[CpuBootState]) -> String {
    let mut out = String::new();
    for (i, cpu) in cpus.iter().enumerate() {
        let mut rv = machina_guest_riscv::riscv::cpu::RiscvCpu::new();
        rv.pc = cpu.entry;
        rv.set_priv(machina_guest_riscv::riscv::csr::PrivLevel::Machine);
        for &(reg, val) in &cpu.gprs {
            if reg > 0 && (reg as usize) < rv.gpr.len() {
                rv.gpr[reg as usize] = val;
            }
        }
        for &(addr, val) in &cpu.csrs {
            rv.try_csr_write(addr as u16, val).unwrap();
        }
        match cpu.privilege {
            BootPrivilege::Reset | BootPrivilege::Machine => {
                rv.set_priv(machina_guest_riscv::riscv::csr::PrivLevel::Machine)
            }
            BootPrivilege::Supervisor => rv.set_priv(
                machina_guest_riscv::riscv::csr::PrivLevel::Supervisor,
            ),
        }
        for (key, value) in [
            ("pc", rv.pc),
            ("priv_level", rv.priv_level as u64),
            ("a0", rv.gpr[10]),
            ("a1", rv.gpr[11]),
            ("pmpcfg0", rv.csr.pmpcfg[0]),
            ("pmpaddr0", rv.csr.pmpaddr[0]),
            ("mstatus", rv.csr.mstatus),
            ("medeleg", rv.csr.medeleg),
            ("mideleg", rv.csr.mideleg),
        ] {
            out += &format!("cpu{i} {key}={value:#x}\n");
        }
    }
    out
}

fn parse_memmap_ranges(golden_name: &str) -> Vec<(u64, u64)> {
    let mut ranges: Vec<(u64, u64)> = read_golden(golden_name)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let mut it = line.split_whitespace();
            let base = u64::from_str_radix(
                it.next().unwrap().trim_start_matches("0x"),
                16,
            )
            .unwrap();
            let size = u64::from_str_radix(
                it.next().unwrap().trim_start_matches("0x"),
                16,
            )
            .unwrap();
            (base, size)
        })
        .collect();
    ranges.sort_unstable();
    ranges
}

fn sdk_input_dtb() -> Vec<u8> {
    let mut fdt = FdtBuilder::new();
    fdt.reserve_memory(0x0820_0000, 0x0010_0000);
    fdt.begin_node("");
    fdt.property_u32("#address-cells", 2);
    fdt.property_u32("#size-cells", 2);
    fdt.begin_node("chosen");
    fdt.property_string(
        "bootargs",
        "console=ttyS0,115200 root=/dev/mmcblk0p2 rw",
    );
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

fn irq_paths_text(
    enabled_harts: u32,
    devices: &[(&str, u32)],
    plic: &machina_hw_intc::plic::Plic,
    aclint: &machina_hw_intc::aclint::Aclint,
) -> String {
    let mut lines = Vec::new();
    for hart in 0..enabled_harts {
        for ctx in [2 * hart, 2 * hart + 1] {
            let bit = plic
                .context_output_irq(ctx)
                .expect("PLIC context wired to a CPU input");
            for &(name, source) in devices {
                lines.push(format!(
                    "{name} -> plic:{source} -> hart{hart}:{ctx}:{bit}"
                ));
            }
        }
        let mti = aclint.mti_output_irq(hart).expect("MTI wired");
        let msi = aclint.msi_output_irq(hart).expect("MSI wired");
        lines.push(format!("aclint -> hart{hart}:{mti}"));
        lines.push(format!("aclint -> hart{hart}:{msi}"));
    }
    lines.sort();
    lines.join("\n") + "\n"
}

#[test]
fn riscv64_ref_default_and_smp2_and_drive_and_sbi_dtbs_match_golden() {
    let mut opts = MachineOptions::default();
    opts.bios = BiosMode::None;
    let m = build_board("riscv64-ref", &opts, &RuntimeBackends::new());
    let dt = DeviceTree::from_dtb(m.boot().guest_dtb.as_deref().unwrap())
        .expect("guest dtb");
    assert_dt_matches_golden("riscv64-ref_default.dts", &dt);

    let mut smp2 = opts.clone();
    smp2.fixups.smp = Some(2);
    let m2 = build_board("riscv64-ref", &smp2, &RuntimeBackends::new());
    let dt2 = DeviceTree::from_dtb(m2.boot().guest_dtb.as_deref().unwrap())
        .expect("guest dtb smp2");
    assert_dt_matches_golden("riscv64-ref_smp2.dts", &dt2);

    let mut img = tempfile::NamedTempFile::new().unwrap();
    img.write_all(&[0u8; 512]).unwrap();
    let mut drv_opts = opts.clone();
    drv_opts.fixups.drives.insert(0);
    let mut backends = RuntimeBackends::new();
    backends
        .drives
        .push(Arc::new(FileBackend::open(img.path(), false).unwrap()));
    let md = build_board("riscv64-ref", &drv_opts, &backends);
    let dtd = DeviceTree::from_dtb(md.boot().guest_dtb.as_deref().unwrap())
        .expect("guest dtb drive");
    assert_dt_matches_golden("riscv64-ref_drive.dts", &dtd);

    let mut kernel = tempfile::NamedTempFile::new().unwrap();
    kernel.write_all(&[0x6f, 0x00, 0x00, 0x00]).unwrap();
    let mut sbi_opts = MachineOptions::default();
    sbi_opts.bios = BiosMode::Builtin;
    sbi_opts.kernel = Some(kernel.path().to_path_buf());
    let ms = build_board("riscv64-ref", &sbi_opts, &RuntimeBackends::new());
    let dts = DeviceTree::from_dtb(ms.boot().guest_dtb.as_deref().unwrap())
        .expect("guest dtb sbi");
    assert_dt_matches_golden("riscv64-ref_bios_builtin.dts", &dts);
}

#[test]
fn riscv64_ref_memmap_and_boot_states_and_irq_paths_match_golden() {
    let mut opts = MachineOptions::default();
    opts.bios = BiosMode::None;
    opts.fixups.smp = Some(2);
    let m = build_board("riscv64-ref", &opts, &RuntimeBackends::new());

    let mut actual_ranges: Vec<(u64, u64)> = m
        .sysbus()
        .mappings()
        .iter()
        .map(|w| (w.base.0, w.size))
        .collect();
    actual_ranges.sort_unstable();
    assert_eq!(actual_ranges, parse_memmap_ranges("riscv64-ref_memmap.txt"));

    assert_eq!(
        riscv_boot_state_text(&m.boot().cpus),
        read_golden("riscv64-ref_boot_mrom.txt")
    );
    // Also cross-check the actual runtime-prepared boot CPU registers.
    let prepared = m
        .prepare_difftest_riscv_cpu(std::sync::Arc::new(
            std::sync::atomic::AtomicBool::new(true),
        ))
        .expect("prepare riscv boot cpu");
    let rv0 = &prepared.cpu().cpu;
    assert_eq!(rv0.pc, m.boot().cpus[0].entry);
    assert_eq!(rv0.csr.mstatus, 0x2000);

    let plic = m.device::<PlicDt>("/soc/plic@c000000").expect("plic");
    let clint = m.device::<ClintDt>("/soc/clint@2000000").expect("clint");
    let irq_of = |path: &str| -> u32 {
        let node = m.tree().node_by_path(path).expect(path);
        m.tree().get_u32(node, "interrupts").expect("interrupts")
    };
    let devices = [
        ("rtc", irq_of("/soc/rtc@101000")),
        ("uart0", irq_of("/soc/serial@10000000")),
        ("virtio_base", irq_of("/soc/virtio_mmio@10001000")),
        ("virtio_net", irq_of("/soc/virtio_mmio@10002000")),
    ];
    assert_eq!(
        irq_paths_text(
            m.cpus().len() as u32,
            &devices,
            plic.device(),
            clint.device(),
        ),
        read_golden("riscv64-ref_irq_paths.txt")
    );

    let mut kernel = tempfile::NamedTempFile::new().unwrap();
    kernel.write_all(&[0x6f, 0x00, 0x00, 0x00]).unwrap();
    let mut sbi_opts = MachineOptions::default();
    sbi_opts.fixups.smp = Some(2);
    sbi_opts.bios = BiosMode::Builtin;
    sbi_opts.kernel = Some(kernel.path().to_path_buf());
    let ms = build_board("riscv64-ref", &sbi_opts, &RuntimeBackends::new());
    // `a1` holds the guest DTB placement below 0x87ff_0000 (8-byte aligned),
    // which shifts slightly because the board DTB keeps /aliases and cpu-map.
    let sbi_a1 = ms.boot().cpus[0]
        .gprs
        .iter()
        .find(|&&(r, _)| r == 11)
        .map(|&(_, v)| v)
        .expect("a1 dtb_addr");
    assert_eq!(sbi_a1 & 7, 0);
    assert!(sbi_a1 > 0x87fe_0000 && sbi_a1 < 0x87ff_0000, "{sbi_a1:#x}");
    let strip_a1 = |text: String| -> String {
        text.lines()
            .filter(|l| !l.starts_with("cpu0 a1="))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(
        strip_a1(riscv_boot_state_text(&ms.boot().cpus)),
        strip_a1(read_golden("riscv64-ref_boot_sbi.txt"))
    );
}

#[test]
fn k230_dtb_fixup_boot_states_memmap_and_irq_paths_match_golden() {
    let mut dtb = tempfile::NamedTempFile::new().unwrap();
    dtb.write_all(&sdk_input_dtb()).unwrap();

    let mut opts = MachineOptions::default();
    opts.bios = BiosMode::None;
    opts.dtb = Some(dtb.path().to_path_buf());
    let m = build_board("k230", &opts, &RuntimeBackends::new());
    assert_eq!(
        dtb_to_dts(m.boot().guest_dtb.as_deref().unwrap()),
        read_golden("k230_sdk_fixup.dts")
    );
    assert_eq!(
        riscv_boot_state_text(&m.boot().cpus),
        read_golden("k230_boot.txt")
    );

    let mut actual_ranges: Vec<(u64, u64)> = m
        .sysbus()
        .mappings()
        .iter()
        .map(|w| (w.base.0, w.size))
        .collect();
    actual_ranges.sort_unstable();
    assert_eq!(actual_ranges, parse_memmap_ranges("k230_memmap.txt"));

    let mut kernel = tempfile::NamedTempFile::new().unwrap();
    kernel.write_all(&[0x6f, 0x00, 0x00, 0x00]).unwrap();
    let mut sbi_opts = MachineOptions::default();
    sbi_opts.bios = BiosMode::Builtin;
    sbi_opts.kernel = Some(kernel.path().to_path_buf());
    let ms = build_board("k230", &sbi_opts, &RuntimeBackends::new());
    assert_eq!(
        riscv_boot_state_text(&ms.boot().cpus),
        read_golden("k230_boot_builtin.txt")
    );

    let mut smp2 = MachineOptions::default();
    smp2.bios = BiosMode::None;
    smp2.fixups.smp = Some(2);
    let m2 = build_board("k230", &smp2, &RuntimeBackends::new());
    let plic = m2.device::<PlicDt>("/soc/plic@f00000000").expect("plic");
    let clint = m2.device::<ClintDt>("/soc/clint@f04000000").expect("clint");
    let k230_irq = |path: &str| -> u32 {
        let node = m2.tree().node_by_path(path).expect(path);
        m2.tree().get_u32(node, "interrupts").expect("interrupts")
    };
    let devices = [
        ("sd0", k230_irq("/soc/mmc@91580000")),
        ("sd1", k230_irq("/soc/mmc@91581000")),
        ("uart0", k230_irq("/soc/serial@91400000")),
        ("uart1", k230_irq("/soc/serial@91401000")),
        ("uart2", k230_irq("/soc/serial@91402000")),
        ("uart3", k230_irq("/soc/serial@91403000")),
        ("uart4", k230_irq("/soc/serial@91404000")),
        ("wdt0", k230_irq("/soc/watchdog@91106000")),
        ("wdt1", k230_irq("/soc/watchdog@91106800")),
    ];
    assert_eq!(
        irq_paths_text(
            m2.cpus().len() as u32,
            &devices,
            plic.device(),
            clint.device(),
        ),
        read_golden("k230_irq_paths.txt")
    );
}

fn read_bytes(machine: &Machine, addr: u64, len: usize) -> Vec<u8> {
    (0..len)
        .map(|off| {
            machine.address_space().read(GPA::new(addr + off as u64), 1) as u8
        })
        .collect()
}

#[test]
fn loongarch64_ref_dtbs_handoff_and_efi_memmap_match_golden() {
    let mut kernel = tempfile::NamedTempFile::new().unwrap();
    kernel.write_all(&[0x11, 0x22, 0x33, 0x44, 0x55]).unwrap();

    let mut opts = MachineOptions::default();
    opts.kernel = Some(kernel.path().to_path_buf());
    let m1 = build_board("loongarch64-ref", &opts, &RuntimeBackends::new());
    let dt1 = DeviceTree::from_dtb(m1.boot().guest_dtb.as_deref().unwrap())
        .expect("la smp1 dtb");
    assert_dt_matches_golden("loongarch64-ref_smp1.dts", &dt1);

    let mut opts4 = opts.clone();
    opts4.fixups.smp = Some(4);
    let m4 = build_board("loongarch64-ref", &opts4, &RuntimeBackends::new());
    let dt4 = DeviceTree::from_dtb(m4.boot().guest_dtb.as_deref().unwrap())
        .expect("la smp4 dtb");
    assert_dt_matches_golden("loongarch64-ref_smp4.dts", &dt4);

    let mut handoff = String::new();
    for i in 0..m4.cpus().len() {
        let prepared = m4
            .prepare_loongarch_cpu(
                i,
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            )
            .expect("prepare la cpu");
        let la_cpu = &prepared.cpu().cpu;
        for (key, value) in [
            ("pc", la_cpu.pc()),
            ("crmd", la_cpu.crmd()),
            ("gpr4", la_cpu.read_gpr(4)),
            ("gpr5", la_cpu.read_gpr(5)),
            ("gpr6", la_cpu.read_gpr(6)),
        ] {
            handoff += &format!("cpu{i} {key}={value:#x}\n");
        }
    }
    assert_eq!(handoff, read_golden("loongarch64-ref_boot_handoff.txt"));

    let mut initrd = tempfile::NamedTempFile::new().unwrap();
    initrd.write_all(&[0x33, 0x44, 0x55, 0x66]).unwrap();
    let mut optsi = opts;
    optsi.initrd = Some(initrd.path().to_path_buf());
    let mi = build_board("loongarch64-ref", &optsi, &RuntimeBackends::new());
    let dti = DeviceTree::from_dtb(mi.boot().guest_dtb.as_deref().unwrap())
        .expect("la initrd dtb");
    assert_dt_matches_golden("loongarch64-ref_initrd.dts", &dti);

    // Verify EFI system table, DEVICE_TREE_GUID, and EFI boot memmap against
    // the WP6 golden fixture.
    let system_table_addr = m1.boot().cpus[0]
        .gprs
        .iter()
        .find(|&&(r, _)| r == 6)
        .map(|&(_, v)| v)
        .expect("gpr6");
    let st = read_bytes(&m1, system_table_addr, 120);
    assert_eq!(
        u64::from_le_bytes(st[0..8].try_into().unwrap()),
        LOONGARCH_EFI_SYSTEM_TABLE_SIGNATURE
    );
    let nr_tables = u64::from_le_bytes(st[104..112].try_into().unwrap());
    let cfg_addr = u64::from_le_bytes(st[112..120].try_into().unwrap());
    let mut dt_ptr = None;
    for idx in 0..nr_tables {
        let data = read_bytes(
            &m1,
            cfg_addr + idx * LOONGARCH_EFI_CONFIG_TABLE_SIZE,
            24,
        );
        if data[0..16] == LOONGARCH_DEVICE_TREE_GUID {
            dt_ptr = Some(u64::from_le_bytes(data[16..24].try_into().unwrap()));
        }
    }
    let dt_ptr = dt_ptr.expect("DEVICE_TREE_GUID entry");

    let memmap_addr = LOONGARCH_DEFAULT_RAM_END
        - LOONGARCH_BOOT_PARAM_WINDOW_SIZE
        + LOONGARCH_BOOT_MEMMAP_OFFSET;
    let hdr = read_bytes(&m1, memmap_addr, LOONGARCH_EFI_BOOT_MEMMAP_SIZE);
    let map_size = u64::from_le_bytes(hdr[0..8].try_into().unwrap()) as usize;
    let desc_size = u64::from_le_bytes(hdr[8..16].try_into().unwrap()) as usize;
    assert_eq!(desc_size, LOONGARCH_EFI_MEMORY_DESC_SIZE);
    let body = read_bytes(
        &m1,
        memmap_addr + LOONGARCH_EFI_BOOT_MEMMAP_SIZE as u64,
        map_size,
    );
    let mut out = String::new();
    for desc in body.chunks(desc_size) {
        let ty = u32::from_le_bytes(desc[0..4].try_into().unwrap());
        let phys = u64::from_le_bytes(desc[8..16].try_into().unwrap());
        let pages = u64::from_le_bytes(desc[24..32].try_into().unwrap());
        let attr = u64::from_le_bytes(desc[32..40].try_into().unwrap());
        out += &format!(
            "type={ty} phys={phys:#x} pages={pages:#x} attr={attr:#x}\n"
        );
    }
    out += &format!("system_table={system_table_addr:#x}\n");
    out += &format!("device_tree_guid={dt_ptr:#x}\n");
    assert_eq!(out, read_golden("loongarch64-ref_efi_memmap.txt"));
}
