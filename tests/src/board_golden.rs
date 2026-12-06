use machina_core::address::GPA;
use machina_core::machine::{Machine, MachineOpts};
use machina_core::MObject;
use machina_guest_riscv::riscv::cpu::RiscvCpu;
use machina_hw_loongarch::virt_machine::{LoongArchVirtMachine, VIRT_RAM_BASE};
use machina_hw_riscv::k230::{K230IrqMap, K230Machine};
use machina_hw_riscv::k230_dtb::{
    test_fixture_dtb_with_sdhci_nodes_bootargs_and_reservations, FdtReservation,
};
use machina_hw_riscv::ref_machine::{RefMachine, REF_IRQMAP};
use std::collections::BTreeSet;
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
fn riscv64_ref_memmap() {
    let mut m = RefMachine::new();
    m.init(&default_opts()).expect("init failed");
    let mut entries: Vec<(u64, u64, String, String)> = m
        .sysbus()
        .mappings()
        .iter()
        .map(|map| (map.base.0, map.size, map.owner.clone(), map.name.clone()))
        .collect();
    entries.sort();
    let text = entries
        .iter()
        .map(|(base, size, owner, name)| {
            format!("{base:#018x} {size:#x} {owner} {name}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    check_golden("riscv64-ref_memmap.txt", &(text + "\n"));
}

#[test]
fn riscv64_ref_irq_map() {
    let mut entries: Vec<(&str, u32)> = vec![
        ("rtc", REF_IRQMAP.rtc),
        ("uart0", REF_IRQMAP.uart0),
        ("virtio_base", REF_IRQMAP.virtio_base),
        ("virtio_net", REF_IRQMAP.virtio_net),
    ];
    entries.sort_unstable_by_key(|&(name, _)| name);
    let text = entries
        .iter()
        .map(|(name, source)| format!("{name} plic_source={source}"))
        .collect::<Vec<_>>()
        .join("\n");
    check_golden("riscv64-ref_irq.txt", &(text + "\n"));
}

#[test]
fn riscv64_ref_boot_state_sbi() {
    let mut kernel = tempfile::NamedTempFile::new().unwrap();
    kernel.write_all(&[0x6f, 0x00, 0x00, 0x00]).unwrap();

    let mut m = RefMachine::new();
    let mut opts = default_opts();
    opts.cpu_count = 2;
    opts.kernel = Some(kernel.path().to_path_buf());
    opts.bios_builtin = true;
    m.init(&opts).expect("init failed");
    m.boot().expect("boot failed");
    check_golden("riscv64-ref_boot_sbi.txt", &boot_state_text(&m.cpus_lock()));
}

#[test]
fn riscv64_ref_boot_state_mrom() {
    let mut m = RefMachine::new();
    let mut opts = default_opts();
    opts.cpu_count = 2;
    opts.bios = Some("none".into());
    m.init(&opts).expect("init failed");
    m.boot().expect("boot failed");
    check_golden(
        "riscv64-ref_boot_mrom.txt",
        &boot_state_text(&m.cpus_lock()),
    );
}

fn boot_state_text(cpus: &[Option<RiscvCpu>]) -> String {
    let mut out = String::new();
    for (i, cpu) in cpus.iter().enumerate() {
        let cpu = cpu.as_ref().expect("cpu present");
        for (key, value) in [
            ("pc", cpu.pc as u64),
            ("priv_level", cpu.priv_level as u8 as u64),
            ("a0", cpu.gpr[10]),
            ("a1", cpu.gpr[11]),
            ("pmpcfg0", cpu.csr.pmpcfg[0]),
            ("pmpaddr0", cpu.csr.pmpaddr[0]),
            ("mstatus", cpu.csr.mstatus),
            ("medeleg", cpu.csr.medeleg),
            ("mideleg", cpu.csr.mideleg),
        ] {
            out += &format!("cpu{i} {key}={value:#x}\n");
        }
    }
    out
}

fn k230_opts() -> MachineOpts {
    MachineOpts {
        ram_size: 0x8000_0000,
        cpu_count: 1,
        kernel: None,
        bios: Some("none".into()),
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

fn sdk_input_dtb() -> Vec<u8> {
    test_fixture_dtb_with_sdhci_nodes_bootargs_and_reservations(
        "console=ttyS0,115200 root=/dev/mmcblk0p2 rw",
        &[FdtReservation {
            address: 0x0820_0000,
            size: 0x0010_0000,
        }],
    )
}

#[test]
fn k230_sdk_dtb_fixup() {
    let mut dtb = tempfile::NamedTempFile::new().unwrap();
    dtb.write_all(&sdk_input_dtb()).unwrap();

    let mut machine = K230Machine::new();
    let mut opts = k230_opts();
    opts.dtb = Some(dtb.path().to_path_buf());
    machine.init(&opts).expect("init failed");
    machine.boot().expect("boot failed");

    let blob = machine.dtb_blob().expect("fixed-up dtb present");
    check_golden("k230_sdk_fixup.dts", &dtb_to_dts(blob));
}

#[test]
fn k230_boot_state() {
    let mut dtb = tempfile::NamedTempFile::new().unwrap();
    dtb.write_all(&sdk_input_dtb()).unwrap();

    let mut machine = K230Machine::new();
    let mut opts = k230_opts();
    opts.dtb = Some(dtb.path().to_path_buf());
    machine.init(&opts).expect("init failed");
    machine.boot().expect("boot failed");
    check_golden("k230_boot.txt", &boot_state_text(&machine.cpus_lock()));

    let mut kernel = tempfile::NamedTempFile::new().unwrap();
    kernel.write_all(&[0x6f, 0x00, 0x00, 0x00]).unwrap();
    let mut builtin = K230Machine::new();
    let mut opts = k230_opts();
    opts.kernel = Some(kernel.path().to_path_buf());
    opts.bios = None;
    opts.bios_builtin = true;
    builtin.init(&opts).expect("init failed");
    builtin.boot().expect("boot failed");
    check_golden(
        "k230_boot_builtin.txt",
        &boot_state_text(&builtin.cpus_lock()),
    );
}

#[test]
fn k230_memmap() {
    let mut machine = K230Machine::new();
    machine.init(&k230_opts()).expect("init failed");
    let mut entries: Vec<(u64, u64, String, String)> = machine
        .sysbus()
        .mappings()
        .iter()
        .map(|map| (map.base.0, map.size, map.owner.clone(), map.name.clone()))
        .collect();
    entries.sort();
    let text = entries
        .iter()
        .map(|(base, size, owner, name)| {
            format!("{base:#018x} {size:#x} {owner} {name}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    check_golden("k230_memmap.txt", &(text + "\n"));
}

#[test]
fn k230_irq_map() {
    // Every device IRQ wired to the PLIC by K230Machine::init, as
    // declared by the public K230IrqMap constants. The per-hart CPU
    // sinks (MEI/SEI/MTI/MSI) are not part of this map and are not
    // publicly readable, so they are not snapshotted here.
    let mut entries: Vec<(&str, u32)> = vec![
        ("SD0", K230IrqMap::SD0),
        ("SD1", K230IrqMap::SD1),
        ("UART0", K230IrqMap::UART0),
        ("UART1", K230IrqMap::UART1),
        ("UART2", K230IrqMap::UART2),
        ("UART3", K230IrqMap::UART3),
        ("UART4", K230IrqMap::UART4),
        ("WDT0", K230IrqMap::WDT0),
        ("WDT1", K230IrqMap::WDT1),
    ];
    entries.sort_unstable_by_key(|&(name, _)| name);
    let text = entries
        .iter()
        .map(|(name, source)| format!("{name} plic_source={source}"))
        .collect::<Vec<_>>()
        .join("\n");
    check_golden("k230_irq.txt", &(text + "\n"));
}

// Interrupt delivery paths: device -> PLIC source -> CPU input bit.
// The PLIC context outputs and ACLINT lines are read from the wired
// machine; device-to-PLIC sources come from the machine IRQ maps.
fn irq_paths_text(
    devices: &[(&str, u32)],
    plic: &machina_hw_intc::plic::Plic,
    aclint: &machina_hw_intc::aclint::Aclint,
) -> String {
    let mut lines = Vec::new();
    for hart in 0..aclint.num_harts() {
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
fn riscv64_ref_irq_paths() {
    let mut opts = default_opts();
    opts.cpu_count = 2;
    let mut m = RefMachine::new();
    m.init(&opts).expect("init failed");
    let devices = [
        ("rtc", REF_IRQMAP.rtc),
        ("uart0", REF_IRQMAP.uart0),
        ("virtio_base", REF_IRQMAP.virtio_base),
        ("virtio_net", REF_IRQMAP.virtio_net),
    ];
    let text = irq_paths_text(&devices, m.plic(), m.aclint());
    check_golden("riscv64-ref_irq_paths.txt", &text);
}

#[test]
fn k230_irq_paths() {
    let mut opts = k230_opts();
    opts.cpu_count = 2;
    let mut m = K230Machine::new();
    m.init(&opts).expect("init failed");
    let devices = [
        ("sd0", K230IrqMap::SD0),
        ("sd1", K230IrqMap::SD1),
        ("uart0", K230IrqMap::UART0),
        ("uart1", K230IrqMap::UART1),
        ("uart2", K230IrqMap::UART2),
        ("uart3", K230IrqMap::UART3),
        ("uart4", K230IrqMap::UART4),
        ("wdt0", K230IrqMap::WDT0),
        ("wdt1", K230IrqMap::WDT1),
    ];
    let text = irq_paths_text(&devices, m.plic(), m.aclint());
    check_golden("k230_irq_paths.txt", &text);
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

// loongarch64-ref direct kernel boot places the boot-parameter window
// at the end of guest RAM and writes the FDT at BOOT_FDT_OFFSET (0x2000)
// from the window base; the EFI boot memmap lands at BOOT_MEMMAP_OFFSET
// (0x1_2000). The machine does not keep the blobs, so the golden tests
// read them back from guest RAM (hw/loongarch/src/boot.rs).
const LOONGARCH_BOOT_PARAM_WINDOW_SIZE: u64 = 0x2_0000;
const LOONGARCH_BOOT_FDT_OFFSET: u64 = 0x2000;
const LOONGARCH_BOOT_MEMMAP_OFFSET: u64 = 0x1_2000;
const LOONGARCH_EFI_SYSTEM_TABLE_SIGNATURE: u64 = 0x5453_5953_2049_4249;
const LOONGARCH_EFI_CONFIG_TABLE_SIZE: u64 = 24;
const LOONGARCH_EFI_BOOT_MEMMAP_SIZE: usize = 40;
const LOONGARCH_EFI_MEMORY_DESC_SIZE: usize = 40;
const LOONGARCH_DEVICE_TREE_GUID: [u8; 16] = [
    0xd5, 0x21, 0xb6, 0xb1, 0x9c, 0xf1, 0xa5, 0x41, 0x83, 0x0b, 0xd9, 0x15,
    0x2c, 0x69, 0xaa, 0xe0,
];

fn loongarch_opts() -> MachineOpts {
    MachineOpts {
        ram_size: 64 * 1024 * 1024, // 64 MiB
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

fn boot_loongarch64_ref(opts: &mut MachineOpts) -> LoongArchVirtMachine {
    // Smallest kernel image the loongarch boot tests use: a raw image.
    let mut kernel = tempfile::NamedTempFile::new().unwrap();
    kernel.write_all(&[0x11, 0x22, 0x33, 0x44, 0x55]).unwrap();
    opts.kernel = Some(kernel.path().to_path_buf());

    let mut machine = LoongArchVirtMachine::new();
    machine.init(opts).expect("init loongarch ref");
    machine.boot().expect("boot loongarch ref");
    machine
}

fn read_loongarch64_ref_bytes(
    machine: &LoongArchVirtMachine,
    addr: u64,
    len: usize,
) -> Vec<u8> {
    (0..len)
        .map(|offset| {
            machine
                .address_space()
                .read(GPA::new(addr + offset as u64), 1) as u8
        })
        .collect()
}

/// Boot-parameter addresses are handed to the kernel as physical (low)
/// addresses; reading guest RAM needs the VIRT_RAM_BASE offset back.
fn loongarch64_ref_boot_guest_addr(addr: u64) -> u64 {
    if addr < VIRT_RAM_BASE {
        VIRT_RAM_BASE + addr
    } else {
        addr
    }
}

fn read_loongarch64_ref_fdt(
    machine: &LoongArchVirtMachine,
    ram_size: u64,
) -> Vec<u8> {
    let fdt_addr = VIRT_RAM_BASE + ram_size - LOONGARCH_BOOT_PARAM_WINDOW_SIZE
        + LOONGARCH_BOOT_FDT_OFFSET;
    let header = read_loongarch64_ref_bytes(machine, fdt_addr, 8);
    assert_eq!(
        u32::from_be_bytes(header[..4].try_into().unwrap()),
        0xd00d_feed,
        "FDT magic missing at {fdt_addr:#x}"
    );
    let totalsize =
        u32::from_be_bytes(header[4..].try_into().unwrap()) as usize;
    let mut blob = read_loongarch64_ref_bytes(machine, fdt_addr, totalsize);
    // The FDT carries a random rng-seed in /chosen; zero it so the
    // golden snapshots stay deterministic.
    zero_fdt_prop(&mut blob, b"rng-seed");
    blob
}

/// Zero the data of every FDT property whose name matches `target`.
fn zero_fdt_prop(blob: &mut [u8], target: &[u8]) {
    fn be32(data: &[u8], offset: usize) -> u32 {
        u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap())
    }
    assert_eq!(be32(blob, 0), 0xd00d_feed, "bad FDT magic");
    let off_struct = be32(blob, 8) as usize;
    let off_strings = be32(blob, 12) as usize;

    let mut offset = off_struct;
    loop {
        match be32(blob, offset) {
            0x1 => {
                // FDT_BEGIN_NODE: skip the NUL-terminated node name.
                offset += 4;
                let end = blob[offset..]
                    .iter()
                    .position(|byte| *byte == 0)
                    .expect("unterminated node name")
                    + offset
                    + 1;
                offset = (end + 3) & !3;
            }
            0x2 | 0x4 => offset += 4, // FDT_END_NODE / FDT_NOP
            0x3 => {
                // FDT_PROP: len and nameoff precede the property data.
                let len = be32(blob, offset + 4) as usize;
                let nameoff = be32(blob, offset + 8) as usize;
                let name_end = blob[off_strings + nameoff..]
                    .iter()
                    .position(|byte| *byte == 0)
                    .expect("unterminated property name")
                    + off_strings
                    + nameoff;
                if &blob[off_strings + nameoff..name_end] == target {
                    blob[offset + 12..offset + 12 + len].fill(0);
                }
                offset += 12 + len;
                offset = (offset + 3) & !3;
            }
            0x9 => break, // FDT_END
            other => panic!("unexpected FDT token {other:#x}"),
        }
    }
}

#[test]
fn loongarch64_ref_smp1_dtb() {
    let mut opts = loongarch_opts();
    let machine = boot_loongarch64_ref(&mut opts);
    let blob = read_loongarch64_ref_fdt(&machine, opts.ram_size);
    check_golden("loongarch64-ref_smp1.dts", &dtb_to_dts(&blob));
}

#[test]
fn loongarch64_ref_smp4_dtb() {
    let mut opts = loongarch_opts();
    opts.cpu_count = 4;
    let machine = boot_loongarch64_ref(&mut opts);
    let blob = read_loongarch64_ref_fdt(&machine, opts.ram_size);
    check_golden("loongarch64-ref_smp4.dts", &dtb_to_dts(&blob));
}

#[test]
fn loongarch64_ref_initrd_dtb() {
    let mut initrd = tempfile::NamedTempFile::new().unwrap();
    initrd.write_all(&[0x33, 0x44, 0x55, 0x66]).unwrap();

    let mut opts = loongarch_opts();
    opts.initrd = Some(initrd.path().to_path_buf());
    let machine = boot_loongarch64_ref(&mut opts);
    let blob = read_loongarch64_ref_fdt(&machine, opts.ram_size);
    check_golden("loongarch64-ref_initrd.dts", &dtb_to_dts(&blob));
}

#[test]
fn loongarch64_ref_boot_handoff() {
    let mut opts = loongarch_opts();
    opts.cpu_count = 4;
    let machine = boot_loongarch64_ref(&mut opts);
    let mut out = String::new();
    for cpu_id in 0..opts.cpu_count as usize {
        let cpu = machine.cpu_at(cpu_id);
        let cpu = cpu.lock().unwrap();
        for (key, value) in [
            ("pc", cpu.pc()),
            ("crmd", cpu.crmd()),
            ("gpr4", cpu.read_gpr(4)),
            ("gpr5", cpu.read_gpr(5)),
            ("gpr6", cpu.read_gpr(6)),
        ] {
            out += &format!("cpu{cpu_id} {key}={value:#x}\n");
        }
    }
    check_golden("loongarch64-ref_boot_handoff.txt", &out);
}

#[test]
fn loongarch64_ref_efi_memmap() {
    let mut opts = loongarch_opts();
    let machine = boot_loongarch64_ref(&mut opts);
    let base = VIRT_RAM_BASE + opts.ram_size - LOONGARCH_BOOT_PARAM_WINDOW_SIZE;

    // CPU0 receives the EFI system table address in gpr6.
    let cpu = machine.cpu();
    let system_table_addr = cpu.lock().unwrap().read_gpr(6);
    drop(cpu);

    // Walk the EFI config table for the DEVICE_TREE_GUID entry.
    let system_table = read_loongarch64_ref_bytes(
        &machine,
        loongarch64_ref_boot_guest_addr(system_table_addr),
        120,
    );
    assert_eq!(
        u64::from_le_bytes(system_table[0..8].try_into().unwrap()),
        LOONGARCH_EFI_SYSTEM_TABLE_SIGNATURE,
        "bad EFI system table signature at {system_table_addr:#x}"
    );
    let nr_tables =
        u64::from_le_bytes(system_table[104..112].try_into().unwrap());
    let config_table_addr =
        u64::from_le_bytes(system_table[112..120].try_into().unwrap());
    let mut device_tree_ptr = None;
    for index in 0..nr_tables {
        let entry = loongarch64_ref_boot_guest_addr(
            config_table_addr + index * LOONGARCH_EFI_CONFIG_TABLE_SIZE,
        );
        let data = read_loongarch64_ref_bytes(&machine, entry, 24);
        if data[0..16] == LOONGARCH_DEVICE_TREE_GUID {
            device_tree_ptr =
                Some(u64::from_le_bytes(data[16..24].try_into().unwrap()));
        }
    }
    let device_tree_ptr =
        device_tree_ptr.expect("missing DEVICE_TREE_GUID config table entry");

    // Decode the memory map written at BOOT_MEMMAP_OFFSET in the boot
    // window (hw/loongarch/src/boot.rs build_boot_memmap).
    let memmap_addr = base + LOONGARCH_BOOT_MEMMAP_OFFSET;
    let header = read_loongarch64_ref_bytes(
        &machine,
        memmap_addr,
        LOONGARCH_EFI_BOOT_MEMMAP_SIZE,
    );
    let desc_size =
        u64::from_le_bytes(header[0..8].try_into().unwrap()) as usize;
    let map_size =
        u64::from_le_bytes(header[8..16].try_into().unwrap()) as usize;
    assert_eq!(
        desc_size, LOONGARCH_EFI_MEMORY_DESC_SIZE,
        "unexpected EFI memory descriptor size"
    );
    let body = read_loongarch64_ref_bytes(
        &machine,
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
    out += &format!("device_tree_guid={device_tree_ptr:#x}\n");
    check_golden("loongarch64-ref_efi_memmap.txt", &out);
}

// Walks MOM child links from every root. Returns the sorted,
// de-duplicated object paths reached.
fn walk_mom_paths(
    roots: Vec<String>,
    children_of: impl Fn(&str) -> Vec<String>,
) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut queue = roots;
    while let Some(path) = queue.pop() {
        if seen.insert(path.clone()) {
            queue.extend(children_of(&path));
        }
    }
    seen.into_iter().collect()
}

fn mom_paths_text(paths: &[String]) -> String {
    paths.iter().map(|path| format!("{path}\n")).collect()
}

#[test]
fn riscv64_ref_mom_paths() {
    let mut m = RefMachine::new();
    m.init(&default_opts()).expect("init failed");
    let root = m.machine_state().object();
    let root_path = root.object_path().expect("machine root path").to_string();
    let sysbus_path = m
        .sysbus()
        .object_info()
        .object_path
        .expect("sysbus object path");
    let paths = walk_mom_paths(vec![root_path.clone(), sysbus_path], |path| {
        if path == root_path {
            root.child_paths().to_vec()
        } else {
            m.lookup_object_by_path(path)
                .unwrap_or_else(|| panic!("no MOM entry for {path}"))
                .child_paths
        }
    });
    check_golden("riscv64-ref_mom.txt", &mom_paths_text(&paths));
}

#[test]
fn k230_mom_paths() {
    let mut m = K230Machine::new();
    m.init(&k230_opts()).expect("init failed");
    let mut paths: Vec<String> = m
        .mom_object_infos()
        .into_iter()
        .filter_map(|info| info.object_path)
        .collect();
    paths.sort();
    check_golden("k230_mom.txt", &mom_paths_text(&paths));
}

#[test]
fn loongarch64_ref_mom_paths() {
    let mut m = LoongArchVirtMachine::new();
    m.init(&loongarch_opts()).expect("init failed");
    // LoongArch exposes no MOM lookup, so the walk reads child links
    // from the machine root and the sysbus root only.
    let root = m.machine_state().object();
    let root_path = root.object_path().expect("machine root path").to_string();
    let sysbus = m.sysbus().object_info();
    let sysbus_path = sysbus.object_path.clone().expect("sysbus object path");
    let paths =
        walk_mom_paths(vec![root_path.clone(), sysbus_path.clone()], |path| {
            if path == root_path {
                root.child_paths().to_vec()
            } else if path == sysbus_path {
                sysbus.child_paths.clone()
            } else {
                Vec::new()
            }
        });
    check_golden("loongarch64-ref_mom.txt", &mom_paths_text(&paths));
}
