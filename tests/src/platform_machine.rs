//! Tests for assembling a machine from a board name.

use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use machina_core::address::GPA;
use machina_core::machine::NetdevOpts;
use machina_hw_core::block::BlockBackend;
use machina_hw_core::chardev::CharFrontend;
use machina_hw_core::dt::{
    DtBackends, DtError, NoBackends, PowerHandle, PowerRequest,
};
use machina_hw_misc::dt::MemoryDt;
use machina_hw_riscv::dt::RiscvHartDt;
use machina_platform::{
    build_machine, dump_dts, BootState, CliFixups, CpuBootState, CpuPower,
    HwRoot, Machine, MachineOptions, PlatformError, SerialSpec,
};

const PLATFORM: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../catalog");
const MEMMAP: &str = include_str!("../fixtures/boards/riscv64-ref_memmap.txt");
const IRQ: &str = include_str!("../fixtures/boards/riscv64-ref_irq.txt");

const RAM_BASE: u64 = 0x8000_0000;
const UART_BASE: u64 = 0x1000_0000;
const UART_THR: u64 = UART_BASE;
const UART_LSR: u64 = UART_BASE + 5;
const UART_SCR: u64 = UART_BASE + 7;
/// Transmit holding register empty and transmitter empty.
const LSR_IDLE: u64 = 0x60;
const CLINT_BASE: u64 = 0x200_0000;
const MIP_MSIP: u64 = 1 << 3;

/// Writes a minimal RISC-V ET_EXEC ELF whose one segment holds a single
/// instruction at `addr`, and returns its path.
fn write_elf(dir: &Path, addr: u64) -> PathBuf {
    const PHDR_OFFSET: u64 = 64;
    const PAYLOAD_OFFSET: u64 = 0x1000;
    let mut elf = Vec::new();
    elf.extend_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1, 0]);
    elf.extend_from_slice(&[0; 8]);
    elf.extend_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    elf.extend_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    elf.extend_from_slice(&1u32.to_le_bytes());
    elf.extend_from_slice(&addr.to_le_bytes()); // e_entry
    elf.extend_from_slice(&PHDR_OFFSET.to_le_bytes());
    elf.extend_from_slice(&0u64.to_le_bytes()); // e_shoff
    elf.extend_from_slice(&0u32.to_le_bytes()); // e_flags
    elf.extend_from_slice(&64u16.to_le_bytes()); // e_ehsize
    elf.extend_from_slice(&56u16.to_le_bytes()); // e_phentsize
    elf.extend_from_slice(&1u16.to_le_bytes()); // e_phnum
    elf.extend_from_slice(&64u16.to_le_bytes()); // e_shentsize
    elf.extend_from_slice(&[0; 4]); // e_shnum, e_shstrndx
    assert_eq!(elf.len() as u64, PHDR_OFFSET);
    elf.extend_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    elf.extend_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
    elf.extend_from_slice(&PAYLOAD_OFFSET.to_le_bytes());
    elf.extend_from_slice(&addr.to_le_bytes()); // p_vaddr
    elf.extend_from_slice(&addr.to_le_bytes()); // p_paddr
    elf.extend_from_slice(&4u64.to_le_bytes()); // p_filesz
    elf.extend_from_slice(&4u64.to_le_bytes()); // p_memsz
    elf.extend_from_slice(&PAYLOAD_OFFSET.to_le_bytes()); // p_align
    elf.resize(PAYLOAD_OFFSET as usize, 0);
    elf.extend_from_slice(&0x0000_006fu32.to_le_bytes()); // j .
    let path = dir.join("kernel.elf");
    std::fs::write(&path, elf).expect("write elf");
    path
}

/// Host resources of an embedder that has no drive, netdev or console and
/// only records the power requests the guest makes.
#[derive(Default)]
struct PowerOnly {
    requests: Arc<Mutex<Vec<PowerRequest>>>,
}

impl DtBackends for PowerOnly {
    fn drive(&self, _index: u32) -> Option<Arc<dyn BlockBackend>> {
        None
    }

    fn netdev(&self, _index: u32) -> Option<NetdevOpts> {
        None
    }

    fn chardev(&self, _path: &str) -> Option<CharFrontend> {
        None
    }

    fn power(&self) -> Option<PowerHandle> {
        let requests = Arc::clone(&self.requests);
        Some(Arc::new(move |request| {
            requests.lock().expect("requests").push(request);
        }))
    }
}

fn open_root() -> HwRoot {
    HwRoot::open(PLATFORM).expect("open catalog")
}

/// The `-smp harts` fixup. The board describes eight harts and `-smp`
/// picks how many stay enabled; without it one hart stays enabled.
fn smp_fixups(harts: u32) -> CliFixups {
    CliFixups {
        smp: Some(harts),
        ..CliFixups::default()
    }
}

fn options(kernel: &Path) -> MachineOptions {
    MachineOptions {
        kernel: Some(kernel.to_path_buf()),
        ..MachineOptions::default()
    }
}

fn build_with(options: &MachineOptions) -> Result<Machine, PlatformError> {
    let root = open_root();
    let target = root.resolve_target("riscv64-ref").expect("target");
    build_machine(&root, &target, options, &PowerOnly::default())
}

/// Builds the default riscv64-ref machine around a kernel in `dir`.
fn default_machine(dir: &Path) -> Machine {
    let kernel = write_elf(dir, RAM_BASE);
    build_with(&options(&kernel)).expect("build machine")
}

/// The options of a two-hart machine: `-smp 2` on the stock board.
fn smp2_options(kernel: &Path) -> MachineOptions {
    MachineOptions {
        fixups: smp_fixups(2),
        ..options(kernel)
    }
}

fn parse_hex(text: &str) -> u64 {
    u64::from_str_radix(text.trim_start_matches("0x"), 16).expect("hex")
}

/// The `(base, size, owner, region)` lines of the memory map snapshot.
fn snapshot_windows() -> Vec<(u64, u64, String, String)> {
    MEMMAP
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

/// The `(device, plic source)` lines of the interrupt snapshot.
fn snapshot_sources() -> Vec<(String, u32)> {
    IRQ.lines()
        .map(|line| {
            let (name, source) =
                line.split_once(" plic_source=").expect("line");
            (name.to_string(), source.parse().expect("source"))
        })
        .collect()
}

fn machine_windows(machine: &Machine) -> Vec<(u64, u64, String, String)> {
    let mut found: Vec<_> = machine
        .sysbus()
        .mappings()
        .iter()
        .map(|m| (m.base.0, m.size, m.owner.clone(), m.name.clone()))
        .collect();
    found.sort();
    found
}

fn hart_mip(machine: &Machine, hart_id: u32) -> Arc<AtomicU64> {
    machine
        .instances()
        .iter()
        .find_map(|instance| {
            let device: &dyn Any = &*instance.device;
            device
                .downcast_ref::<RiscvHartDt>()
                .filter(|hart| hart.hart_id() == hart_id)
                .map(|hart| Arc::clone(hart.mip()))
        })
        .expect("hart device")
}

fn harts(machine: &Machine) -> usize {
    machine
        .instances()
        .iter()
        .filter(|instance| {
            let device: &dyn Any = &*instance.device;
            device.is::<RiscvHartDt>()
        })
        .count()
}

#[test]
fn every_snapshot_window_is_present_at_the_same_base_and_size() {
    let dir = tempfile::tempdir().expect("tempdir");
    let machine = default_machine(dir.path());
    let found = machine_windows(&machine);
    for (base, size, owner, _) in snapshot_windows() {
        assert!(
            found.iter().any(|w| w.0 == base && w.1 == size),
            "snapshot window of {owner} at {base:#x}+{size:#x} is missing \
             from {found:?}"
        );
    }
}

#[test]
fn the_machine_has_no_window_the_snapshot_lacks() {
    let dir = tempfile::tempdir().expect("tempdir");
    let machine = default_machine(dir.path());
    let snapshot = snapshot_windows();
    let found = machine_windows(&machine);
    assert_eq!(found.len(), snapshot.len(), "{found:?}");
    for window in &found {
        assert!(
            snapshot.iter().any(|s| s.0 == window.0 && s.1 == window.1),
            "window {window:?} is not in the snapshot"
        );
    }
}

#[test]
fn window_names_come_from_the_nodes_not_from_the_snapshot() {
    // The snapshot names devices after the QEMU models (`sifive-test0`,
    // `goldfish-rtc0`, `aclint0`, ...); the devicetree machine names every
    // window after its node, so only base and size are comparable.
    let dir = tempfile::tempdir().expect("tempdir");
    let machine = default_machine(dir.path());
    let found = machine_windows(&machine);
    let names: Vec<&str> = found.iter().map(|w| w.2.as_str()).collect();
    assert_eq!(
        names,
        [
            "test@100000",
            "rtc@101000",
            "clint@2000000",
            "plic@c000000",
            "serial@10000000",
            "fw_cfg@10100000",
            "flash@20000000",
        ]
    );
    for window in &found {
        assert_eq!(window.2, window.3, "owner and region name");
    }
    for (_, _, owner, _) in snapshot_windows() {
        assert!(!names.contains(&owner.as_str()), "{owner}");
    }
}

#[test]
fn plic_sources_of_the_wired_devices_match_the_snapshot() {
    let dir = tempfile::tempdir().expect("tempdir");
    let machine = default_machine(dir.path());
    let tree = machine.tree();
    let plic = tree.node_by_path("/soc/plic@c000000").expect("plic");
    for (device, source) in snapshot_sources() {
        let path = match device.as_str() {
            "uart0" => "/soc/serial@10000000",
            "rtc" => "/soc/rtc@101000",
            // The virtio windows exist only with -drive and -netdev.
            _ => continue,
        };
        let node = tree.node_by_path(path).expect("device node");
        let specs = tree.interrupts(node).expect("interrupts");
        assert_eq!(specs.len(), 1, "{path}");
        assert_eq!(specs[0].controller, plic, "{path}");
        assert_eq!(specs[0].cells, [source], "{device} source");
        let domain = machine.irq_domains().get(&plic).expect("plic domain");
        domain.map(&specs[0].cells).expect("plic maps the source");
    }
}

#[test]
fn virtio_sources_of_the_snapshot_have_no_device_without_backends() {
    // The snapshot lists virtio_base=1 and virtio_net=12; the board has no
    // virtio node of its own, so neither source is wired by default.
    let dir = tempfile::tempdir().expect("tempdir");
    let machine = default_machine(dir.path());
    for (device, source) in snapshot_sources() {
        if !device.starts_with("virtio") {
            continue;
        }
        let wired = machine.instances().iter().any(|instance| {
            let specs = machine.tree().interrupts(instance.node).expect("irq");
            specs.iter().any(|s| s.cells == [source])
        });
        assert!(!wired, "{device} source {source} is wired");
    }
}

#[test]
fn the_uart_window_responds_through_the_address_space() {
    let dir = tempfile::tempdir().expect("tempdir");
    let machine = default_machine(dir.path());
    let space = machine.address_space();
    assert!(space.is_mapped(GPA::new(UART_BASE), 1));
    assert_eq!(space.read(GPA::new(UART_LSR), 1), LSR_IDLE);
    space.write(GPA::new(UART_SCR), 1, 0xa5);
    assert_eq!(space.read(GPA::new(UART_SCR), 1), 0xa5);
    assert!(!space.is_mapped(GPA::new(UART_BASE + 0x100), 1));
}

#[test]
fn a_serial_option_reaches_the_uart_backend() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = dir.path().join("console.log");
    let kernel = write_elf(dir.path(), RAM_BASE);
    let mut opts = options(&kernel);
    opts.serials = vec![SerialSpec::File(log.clone())];
    let machine = build_with(&opts).expect("build machine");
    assert_eq!(
        machine.serials().assignments(),
        [(
            String::from("/soc/serial@10000000"),
            SerialSpec::File(log.clone())
        )]
    );
    machine
        .address_space()
        .write(GPA::new(UART_THR), 1, u64::from(b'A'));
    drop(machine);
    assert_eq!(std::fs::read(&log).expect("console log"), b"A");
}

#[test]
fn ram_accepts_a_write_and_read_at_the_base_of_the_memory_node() {
    let dir = tempfile::tempdir().expect("tempdir");
    let machine = default_machine(dir.path());
    let tree = machine.tree();
    let node = tree.node_by_path("/memory@80000000").expect("memory node");
    let reg = tree.mmio_ranges(node).expect("reg");
    assert_eq!(reg.len(), 1);
    let (base, size) = (reg[0].addr, reg[0].size);
    assert_eq!(base, RAM_BASE);

    let space = machine.address_space();
    let last = GPA::new(base + size - 4);
    // The loaded kernel sits at the base, so probe above it first.
    let probe = GPA::new(base + 0x1000);
    space.write_u32(probe, 0xdead_beef);
    assert_eq!(space.read_u32(probe), 0xdead_beef);
    space.write_u32(last, 0x1234_5678);
    assert_eq!(space.read_u32(last), 0x1234_5678);
    assert!(space.is_mapped(GPA::new(base), 4));
    assert!(!space.is_mapped(GPA::new(base - 4), 4));
    assert!(!space.is_mapped(GPA::new(base + size), 4));
}

#[test]
fn the_elf_boot_protocol_loads_the_kernel_and_starts_the_boot_cpu() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kernel = write_elf(dir.path(), RAM_BASE);
    let elf_overlay = dir.path().join("elf_boot.overlay");
    std::fs::write(
        &elf_overlay,
        "/ {\n    chosen {\n        \
         machina,boot-protocol = \"elf\";\n    };\n};\n",
    )
    .expect("write elf overlay");
    let mut opts = options(&kernel);
    opts.overlays.push(elf_overlay);
    let machine = build_with(&opts).expect("build elf machine");
    assert_eq!(
        machine.address_space().read_u32(GPA::new(RAM_BASE)),
        0x0000_006f
    );
    assert_eq!(
        machine.boot(),
        &BootState {
            cpus: vec![CpuBootState::on(RAM_BASE)],
            guest_dtb: None,
            dtb_addr: None,
        }
    );
}

#[test]
fn the_default_machine_has_one_enabled_cpu() {
    let dir = tempfile::tempdir().expect("tempdir");
    let machine = default_machine(dir.path());
    assert_eq!(machine.board(), "riscv64-ref");
    assert_eq!(machine.cpus().len(), 1);
    assert_eq!(harts(&machine), 1);
}

#[test]
fn smp_two_creates_and_enables_two_cpus() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kernel = write_elf(dir.path(), RAM_BASE);
    let machine = build_with(&smp2_options(&kernel)).expect("build machine");
    assert_eq!(machine.cpus().len(), 2);
    assert_eq!(harts(&machine), 2);
    let paths: Vec<&str> =
        machine.cpus().iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, ["/cpus/cpu@0", "/cpus/cpu@1"]);
    for cpu in machine.cpus() {
        assert!(machine.tree().is_enabled(cpu.node), "{}", cpu.path);
    }
    assert_eq!(machine.boot().cpus.len(), 2);
    assert_eq!(machine.boot().cpus[0].power, CpuPower::On);
    assert_eq!(machine.boot().cpus[1], CpuBootState::off());
}

#[test]
fn smp_two_wires_the_clint_software_interrupt_of_each_hart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kernel = write_elf(dir.path(), RAM_BASE);
    let machine = build_with(&smp2_options(&kernel)).expect("build machine");
    let (mip0, mip1) = (hart_mip(&machine, 0), hart_mip(&machine, 1));
    let space = machine.address_space();
    // The board lists the timer entry before the software entry of every
    // hart; MSIP must still raise the software bit.
    space.write(GPA::new(CLINT_BASE + 4), 4, 1);
    assert_eq!(mip1.load(Ordering::SeqCst), MIP_MSIP);
    assert_eq!(mip0.load(Ordering::SeqCst), 0);
}

#[test]
fn smp_above_the_eight_harts_of_the_board_is_an_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kernel = write_elf(dir.path(), RAM_BASE);
    let mut opts = options(&kernel);
    opts.fixups.smp = Some(9);
    let err = build_with(&opts).unwrap_err();
    assert!(
        matches!(
            err,
            PlatformError::SmpTooLarge {
                requested: 9,
                available: 8
            }
        ),
        "{err}"
    );
}

#[test]
fn smp_eight_creates_and_enables_every_hart_of_the_board() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kernel = write_elf(dir.path(), RAM_BASE);
    let mut opts = options(&kernel);
    opts.fixups.smp = Some(8);
    let machine = build_with(&opts).expect("build machine");
    assert_eq!(machine.cpus().len(), 8);
    assert_eq!(harts(&machine), 8);
}

#[test]
fn a_driver_failure_names_the_board_and_the_node() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kernel = write_elf(dir.path(), RAM_BASE);
    let root = open_root();
    let target = root.resolve_target("riscv64-ref").expect("target");
    let err = build_machine(&root, &target, &options(&kernel), &NoBackends)
        .unwrap_err();
    match &err {
        PlatformError::Driver {
            board,
            phase,
            source: DtError::MissingBackend { node, resource },
        } => {
            assert_eq!(board, "riscv64-ref");
            assert_eq!(*phase, "probe");
            assert_eq!(node, "/soc/test@100000");
            assert_eq!(resource, "power");
        }
        other => panic!("unexpected error {other:?}"),
    }
    let text = err.to_string();
    assert!(text.contains("riscv64-ref"), "{text}");
    assert!(text.contains("/soc/test@100000"), "{text}");
}

#[test]
fn a_machine_without_a_kernel_reports_the_missing_kernel() {
    let dir = tempfile::tempdir().expect("tempdir");
    let elf_overlay = dir.path().join("elf_boot.overlay");
    std::fs::write(
        &elf_overlay,
        "/ {\n    chosen {\n        \
         machina,boot-protocol = \"elf\";\n    };\n};\n",
    )
    .expect("write elf overlay");
    let opts = MachineOptions {
        overlays: vec![elf_overlay],
        ..MachineOptions::default()
    };
    let err = build_with(&opts).unwrap_err();
    assert!(
        matches!(err, PlatformError::BootKernelMissing { protocol: "elf" }),
        "{err}"
    );
}

#[test]
fn dump_dts_prints_the_board_without_starting_it() {
    let root = open_root();
    let target = root.resolve_target("riscv64-ref").expect("target");
    let text =
        dump_dts(&root, &target, &MachineOptions::default()).expect("dump dts");
    assert!(text.contains("machina,riscv64-ref"), "{text}");
    assert!(text.contains("ns16550a"), "{text}");
    assert!(text.contains("memory@80000000"), "{text}");

    let dir = tempfile::tempdir().expect("tempdir");
    let machine = default_machine(dir.path());
    assert_eq!(machine.dts().expect("machine dts"), text);
}

#[test]
fn dump_dts_applies_the_fixups() {
    let root = open_root();
    let target = root.resolve_target("riscv64-ref").expect("target");
    let dir = tempfile::tempdir().expect("tempdir");
    let kernel = write_elf(dir.path(), RAM_BASE);
    let plain = dump_dts(&root, &target, &options(&kernel)).expect("plain dts");
    let two =
        dump_dts(&root, &target, &smp2_options(&kernel)).expect("smp2 dts");
    // Every hart stays in the dump; -smp disables the ones past N, and the
    // two optional virtio_mmio slots stay disabled without -drive/-netdev.
    let disabled = |text: &str| text.matches("status = \"disabled\"").count();
    assert_eq!(disabled(&plain), 9, "{plain}");
    assert_eq!(disabled(&two), 8, "{two}");
}

#[test]
fn device_lookup_resolves_a_path_and_a_label() {
    let dir = tempfile::tempdir().expect("tempdir");
    let machine = default_machine(dir.path());
    let by_path = machine
        .device::<RiscvHartDt>("/cpus/cpu@0")
        .expect("hart by path");
    assert_eq!(by_path.hart_id(), 0);
    let by_label = machine
        .device::<RiscvHartDt>("cpu0")
        .expect("hart by label");
    assert_eq!(by_label.hart_id(), 0);
    // Both references name the same probed instance.
    assert!(Arc::ptr_eq(&by_path, &by_label));
}

#[test]
fn device_lookup_returns_none_for_missing_nodes_and_types() {
    let dir = tempfile::tempdir().expect("tempdir");
    let machine = default_machine(dir.path());
    // No node at the path and no node with the label.
    assert!(machine.device::<RiscvHartDt>("/cpus/cpu@8").is_none());
    assert!(machine.device::<RiscvHartDt>("cpu8").is_none());
    // The /soc bus node exists but has no probed instance.
    assert!(machine.device::<RiscvHartDt>("/soc").is_none());
    // The memory node is probed as a different concrete type.
    assert!(machine.device::<RiscvHartDt>("/memory@80000000").is_none());
    assert!(machine.device::<MemoryDt>("/cpus/cpu@0").is_none());
    // ... but it resolves as its own type.
    assert!(machine.device::<MemoryDt>("/memory@80000000").is_some());
}

#[test]
fn object_infos_prefer_dts_labels_over_node_names() {
    let dir = tempfile::tempdir().expect("tempdir");
    let machine = default_machine(dir.path());
    let infos = machine.object_infos();
    // The cpu node carries the DTS label cpu0, so its local id is the
    // label rather than the node name.
    assert!(
        infos.iter().any(|info| info.local_id == "cpu0"),
        "{infos:?}"
    );
    assert!(
        !infos.iter().any(|info| info.local_id == "cpu@0"),
        "{infos:?}"
    );
    // The memory node has no label; its node name is the local id.
    assert!(
        infos.iter().any(|info| info.local_id == "memory@80000000"),
        "{infos:?}"
    );
    // One entry per instance that reports MOM metadata.
    let reported = machine
        .instances()
        .iter()
        .filter(|instance| instance.device.object_info().is_some())
        .count();
    assert_eq!(infos.len(), reported);
}

#[test]
fn object_infos_keep_the_build_order_of_the_instances() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kernel = write_elf(dir.path(), RAM_BASE);
    let machine = build_with(&smp2_options(&kernel)).expect("build machine");
    let infos = machine.object_infos();
    let local_ids: Vec<&str> =
        infos.iter().map(|info| info.local_id.as_str()).collect();
    let cpu0 = local_ids.iter().position(|id| *id == "cpu0");
    let cpu1 = local_ids.iter().position(|id| *id == "cpu1");
    assert!(
        cpu0.expect("cpu0 entry") < cpu1.expect("cpu1 entry"),
        "{local_ids:?}"
    );
}
