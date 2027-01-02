#![forbid(unsafe_code)]

use std::sync::Arc;

use machina_core::stimulus::{StimulusAction, StimulusQueue};
use machina_core::vtime::DEFAULT_VTIME_FREQ_HZ;
use machina_memory::fault_inject::{
    FaultAction, FaultDirection, FaultInjector, FaultRule,
};
use machina_platform::Machine;
use machina_util::trace;

/// Reset trace state, enable the in memory ring buffer with `ring_cap`
/// entries, and activate per device MMIO tracing for every name in `devices`.
pub fn enable_device_trace_capture(devices: &[&str], ring_cap: usize) {
    trace::clear_events();
    trace::clear_device_trace();
    trace::enable_ring_buffer(ring_cap);
    for dev in devices {
        trace::enable_device_trace(dev);
    }
}

/// Read up to `limit` recent formatted trace lines from the ring buffer.
#[must_use]
pub fn read_trace_events(limit: usize) -> Vec<String> {
    trace::recent_events(limit)
}

/// Clear buffered trace events, device filters, and function entry tracing.
pub fn clear_trace_capture() {
    trace::clear_events();
    trace::clear_device_trace();
    trace::set_func_trace(false);
}

/// Schedule a deterministic UART receive byte payload at virtual `at_tick`
/// (using [`DEFAULT_VTIME_FREQ_HZ`]).
pub fn schedule_uart_rx(
    queue: &StimulusQueue,
    at_tick: u64,
    serial: usize,
    bytes: impl Into<Vec<u8>>,
) -> u64 {
    queue.schedule_at_tick(
        at_tick,
        DEFAULT_VTIME_FREQ_HZ,
        StimulusAction::UartRx {
            serial,
            bytes: bytes.into(),
        },
    )
}

/// Schedule a deterministic external GPIO pin transition at virtual `at_tick`
/// (using [`DEFAULT_VTIME_FREQ_HZ`]).
pub fn schedule_gpio_pin(
    queue: &StimulusQueue,
    at_tick: u64,
    device: impl Into<String>,
    pin: u32,
    level: bool,
) -> u64 {
    queue.schedule_at_tick(
        at_tick,
        DEFAULT_VTIME_FREQ_HZ,
        StimulusAction::GpioPin {
            device: device.into(),
            pin,
            level,
        },
    )
}

/// Return the [`FaultInjector`] attached to `machine`'s guest address space.
#[must_use]
pub fn machine_fault_injector(machine: &Machine) -> Arc<FaultInjector> {
    machine.fault_injector()
}

/// Install a read fault rule forcing reads on `device` at `offset` (or all
/// offsets when `None`) to return `value`.
pub fn inject_read_fault(
    injector: &FaultInjector,
    device: impl Into<String>,
    offset: Option<u64>,
    value: u64,
) -> u64 {
    injector.add_rule(FaultRule {
        id: 0,
        device: device.into(),
        offset,
        offset_end: None,
        direction: FaultDirection::Read,
        action: FaultAction::ForceRead(value),
        skip_hits: 0,
        max_triggers: None,
    })
}

/// Install a write fault rule dropping writes to `device` at `offset` (or all
/// offsets when `None`).
pub fn inject_drop_write_fault(
    injector: &FaultInjector,
    device: impl Into<String>,
    offset: Option<u64>,
) -> u64 {
    injector.add_rule(FaultRule {
        id: 0,
        device: device.into(),
        offset,
        offset_end: None,
        direction: FaultDirection::Write,
        action: FaultAction::DropWrite,
        skip_hits: 0,
        max_triggers: None,
    })
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use flate2::read::GzDecoder;
    use machina_core::address::GPA;
    use machina_dt::DeviceTree;
    use machina_guest_riscv::riscv::cpu::RiscvCpu;
    use machina_guest_riscv::riscv::csr::{CSR_PMPADDR0, CSR_PMPCFG0};
    use machina_hw_core::fdt::FdtBuilder;
    use machina_hw_storage::FileBackend;
    use machina_platform::{
        build_machine, BiosMode, HwRoot, LoaderSpec, Machine, MachineOptions,
        RuntimeBackends,
    };

    const K230_BOOTROM_BASE: u64 = 0x9120_0000;

    fn build_k230(
        opts: &MachineOptions,
        backends: &RuntimeBackends,
    ) -> Result<Machine, machina_platform::PlatformError> {
        let root = HwRoot::embedded();
        let target = root.resolve_target("k230").expect("k230 target");
        build_machine(&root, &target, opts, backends)
    }

    fn read_mem(machine: &Machine, addr: u64, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| {
                machine.address_space().read(GPA::new(addr + i as u64), 1) as u8
            })
            .collect()
    }

    fn reg_val(machine: &Machine, cpu: usize, reg: u32) -> u64 {
        machine.boot().cpus[cpu]
            .gprs
            .iter()
            .find(|&&(r, _)| r == reg)
            .map_or(0, |&(_, v)| v)
    }

    fn fixture_dtb_with_memory_region(base: u64, size: u64) -> Vec<u8> {
        let mut fdt = FdtBuilder::new();
        fdt.begin_node("");
        fdt.property_u32("#address-cells", 2);
        fdt.property_u32("#size-cells", 2);
        fdt.begin_node("chosen");
        fdt.property_string("bootargs", "");
        fdt.end_node();
        fdt.begin_node(&format!("memory@{base:x}"));
        fdt.property_string("device_type", "memory");
        let mut reg = Vec::with_capacity(16);
        reg.extend_from_slice(&((base >> 32) as u32).to_be_bytes());
        reg.extend_from_slice(&(base as u32).to_be_bytes());
        reg.extend_from_slice(&((size >> 32) as u32).to_be_bytes());
        reg.extend_from_slice(&(size as u32).to_be_bytes());
        fdt.property_bytes("reg", &reg);
        fdt.end_node();
        fdt.end_node();
        fdt.finish()
    }

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn bundled_k230_linux_dir() -> PathBuf {
        repo_root().join("tests/images/k230-linux")
    }

    fn read_prefix(path: &Path, len: usize) -> Vec<u8> {
        let mut file = std::fs::File::open(path).unwrap();
        let mut data = vec![0; len];
        file.read_exact(&mut data).unwrap();
        data
    }

    fn decompress_gzip_to(src: &Path, dst: &Path) -> u64 {
        let input = std::fs::File::open(src).unwrap();
        let mut decoder = GzDecoder::new(input);
        let mut output = std::fs::File::create(dst).unwrap();
        std::io::copy(&mut decoder, &mut output).unwrap()
    }

    fn file_contains(path: &Path, needle: &[u8]) -> bool {
        assert!(!needle.is_empty());
        let mut file = std::fs::File::open(path).unwrap();
        let mut tail = Vec::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let len = file.read(&mut buf).unwrap();
            if len == 0 {
                return false;
            }
            let mut window = Vec::with_capacity(tail.len() + len);
            window.extend_from_slice(&tail);
            window.extend_from_slice(&buf[..len]);
            if window.windows(needle.len()).any(|entry| entry == needle) {
                return true;
            }
            let keep = needle.len().saturating_sub(1).min(window.len());
            tail.clear();
            tail.extend_from_slice(&window[window.len() - keep..]);
        }
    }

    fn align_up_4k(value: u64) -> u64 {
        (value + 0xfff) & !0xfff
    }

    fn minimal_exec_elf(
        entry: u64,
        p_vaddr: u64,
        p_paddr: u64,
        p_filesz: u64,
        p_memsz: u64,
    ) -> Vec<u8> {
        let mut elf = vec![0u8; 64 + 56];
        elf[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        elf[4] = 2;
        elf[5] = 1;
        elf[6] = 1;
        elf[16..18].copy_from_slice(&2u16.to_le_bytes());
        elf[18..20].copy_from_slice(&243u16.to_le_bytes());
        elf[20..24].copy_from_slice(&1u32.to_le_bytes());
        elf[24..32].copy_from_slice(&entry.to_le_bytes());
        elf[32..40].copy_from_slice(&64u64.to_le_bytes());
        elf[52..54].copy_from_slice(&64u16.to_le_bytes());
        elf[54..56].copy_from_slice(&56u16.to_le_bytes());
        elf[56..58].copy_from_slice(&1u16.to_le_bytes());

        let ph = 64usize;
        elf[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes());
        let p_offset: u64 = 120;
        elf[ph + 8..ph + 16].copy_from_slice(&p_offset.to_le_bytes());
        elf[ph + 16..ph + 24].copy_from_slice(&p_vaddr.to_le_bytes());
        elf[ph + 24..ph + 32].copy_from_slice(&p_paddr.to_le_bytes());
        elf[ph + 32..ph + 40].copy_from_slice(&p_filesz.to_le_bytes());
        elf[ph + 40..ph + 48].copy_from_slice(&p_memsz.to_le_bytes());
        elf.extend(std::iter::repeat_n(0x13u8, p_filesz as usize));
        elf
    }

    #[test]
    fn loader_spec_parses_device_loader_syntax() {
        let spec = LoaderSpec::parse_device_arg(
            "loader,file=/nonexistent/fw.uImage,addr=0x0c100000,force-raw=on",
        )
        .unwrap()
        .unwrap();
        assert_eq!(spec.file.to_str(), Some("/nonexistent/fw.uImage"));
        assert_eq!(spec.addr, Some(0x0c10_0000));
        assert!(spec.force_raw);
    }

    #[test]
    fn loader_spec_rejects_missing_file() {
        let err =
            LoaderSpec::parse_device_arg("loader,addr=0x1000,force-raw=on")
                .unwrap_err()
                .to_string();
        assert!(err.contains("file="), "{err}");
    }

    #[test]
    fn k230_direct_boot_rejects_initrd_without_dtb() {
        let dir = tempfile::tempdir().unwrap();
        let initrd = dir.path().join("rootfs.cpio.gz");
        std::fs::write(&initrd, b"initrd").unwrap();

        let mut opts = MachineOptions::default();
        opts.bios = BiosMode::None;
        opts.initrd = Some(initrd);
        let err = build_k230(&opts, &RuntimeBackends::new())
            .unwrap_err()
            .to_string();
        assert!(err.contains("-initrd requires -dtb"), "{err}");
    }

    #[test]
    fn k230_bundled_linux_artifacts_boot_with_builtin_sbi() {
        let dir = bundled_k230_linux_dir();
        let image = dir.join("Image");
        let dtb = dir.join("k230.dtb");
        let initrd = dir.join("rootfs.cpio.gz");

        assert!(image.is_file(), "missing {}", image.display());
        assert!(dtb.is_file(), "missing {}", dtb.display());
        assert!(initrd.is_file(), "missing {}", initrd.display());

        let dtb_blob = std::fs::read(&dtb).unwrap();
        let parsed = DeviceTree::from_dtb(&dtb_blob).unwrap();
        let mem_node = parsed
            .children(parsed.root())
            .unwrap()
            .iter()
            .copied()
            .find(|&n| {
                parsed
                    .name(n)
                    .is_ok_and(|name| name.split('@').next() == Some("memory"))
            })
            .expect("memory node in k230.dtb");
        let linux_mem = parsed.reg(mem_node).unwrap()[0];
        let kernel_size = std::fs::metadata(&image).unwrap().len();
        let initrd_base = align_up_4k(
            linux_mem
                .addr
                .checked_add((linux_mem.size / 2).min(512 * 1024 * 1024))
                .unwrap()
                .max(linux_mem.addr + kernel_size),
        );

        let mut opts = MachineOptions::default();
        opts.kernel = Some(image.clone());
        opts.dtb = Some(dtb);
        opts.initrd = Some(initrd.clone());
        opts.bios = BiosMode::Builtin;
        opts.cmdline =
            Some("console=ttyS0,115200 earlycon=sbi cma=0 norandmaps".into());

        let machine = build_k230(&opts, &RuntimeBackends::new()).unwrap();
        assert_eq!(machine.boot().cpus[0].entry, linux_mem.addr);
        assert_eq!(reg_val(&machine, 0, 10), 0);
        let fdt_addr = reg_val(&machine, 0, 11);
        assert_ne!(fdt_addr, 0);

        assert_eq!(
            read_mem(&machine, linux_mem.addr, 4),
            read_prefix(&image, 4)
        );
        assert_eq!(read_mem(&machine, initrd_base, 4), read_prefix(&initrd, 4));
        assert_eq!(
            read_mem(&machine, fdt_addr, 4),
            vec![0xd0, 0x0d, 0xfe, 0xed]
        );
    }

    #[test]
    fn k230_bundled_uboot_sd_artifacts_initialize_sdk_boot_path() {
        let dir = bundled_k230_linux_dir();
        let uboot = dir.join("u-boot");
        let sd_gz = dir.join("sysimage-sdcard.img.gz");

        assert!(uboot.is_file(), "missing {}", uboot.display());
        assert!(sd_gz.is_file(), "missing {}", sd_gz.display());

        let temp = tempfile::tempdir().unwrap();
        let sd = temp.path().join("sysimage-sdcard.img");
        let raw_len = decompress_gzip_to(&sd_gz, &sd);
        assert!(raw_len >= 512 * 1024 * 1024);
        assert!(
            file_contains(&sd, b"bootcmd=k230_boot auto auto_boot;"),
            "K230 SD image must carry the SDK autoboot command"
        );

        let mut opts = MachineOptions::default();
        opts.bios = BiosMode::File(uboot);
        let mut backends = RuntimeBackends::new();
        backends
            .drives
            .push(Arc::new(FileBackend::open(&sd, false).unwrap()));

        let machine = build_k230(&opts, &backends).unwrap();
        assert_eq!(machine.boot().cpus[0].entry, K230_BOOTROM_BASE);
    }

    #[test]
    fn k230_linux_handoff_keeps_locked_sdk_pmp_windows() {
        let mut cpu = RiscvCpu::new();
        cpu.csr_write(CSR_PMPADDR0, 0x2448_4dff);
        cpu.csr_write(CSR_PMPADDR0 + 1, 0x2448_51ff);
        cpu.csr_write(CSR_PMPCFG0, 0x9999);
        cpu.csr_write(CSR_PMPADDR0, 0x003f_ffff_ffff_ffff);

        assert_eq!(cpu.csr_read(CSR_PMPADDR0), 0x2448_4dff);
        assert_eq!(cpu.csr_read(CSR_PMPADDR0 + 1), 0x2448_51ff);
        assert_eq!(cpu.csr_read(CSR_PMPCFG0) & 0xffff, 0x9999);
    }

    #[test]
    fn k230_builtin_boot_places_dtb_below_initrd_when_top_overlaps() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("Image");
        let initrd = dir.path().join("rootfs.cpio.gz");
        let dtb = dir.path().join("k230.dtb");
        let mem_base = 0;
        let mem_size = 0x4_0000;
        let initrd_start = 0x2_0000;
        let initrd_tail = [0xaa, 0xbb, 0xcc, 0xdd];
        let mut initrd_blob = vec![0x5a; mem_size as usize / 2];

        initrd_blob[mem_size as usize / 2 - 4..].copy_from_slice(&initrd_tail);
        std::fs::write(&image, [0x13, 0x00, 0x00, 0x00]).unwrap();
        std::fs::write(&initrd, &initrd_blob).unwrap();
        std::fs::write(
            &dtb,
            fixture_dtb_with_memory_region(mem_base, mem_size),
        )
        .unwrap();

        let mut opts = MachineOptions::default();
        opts.kernel = Some(image);
        opts.dtb = Some(dtb);
        opts.initrd = Some(initrd);
        opts.bios = BiosMode::Builtin;

        let machine = build_k230(&opts, &RuntimeBackends::new()).unwrap();
        let fdt_addr = reg_val(&machine, 0, 11);

        assert!(fdt_addr < initrd_start);
        assert_eq!(
            read_mem(&machine, fdt_addr, 4),
            vec![0xd0, 0x0d, 0xfe, 0xed]
        );
        assert_eq!(read_mem(&machine, mem_size - 4, 4), initrd_tail);
    }

    #[test]
    fn k230_builtin_boot_uses_elf_low_load_addr_for_initrd_layout() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("Image");
        let initrd = dir.path().join("rootfs.cpio.gz");
        let dtb = dir.path().join("k230.dtb");
        let mem_base = 0;
        let mem_size = 0x4_0000;
        let initrd_base = 0x3_2000;
        let initrd_blob = [0xaa, 0xbb, 0xcc, 0xdd];

        std::fs::write(
            &image,
            minimal_exec_elf(0x3_0000, 0x1000, 0x1000, 4, 0x3_0004),
        )
        .unwrap();
        std::fs::write(&initrd, initrd_blob).unwrap();
        std::fs::write(
            &dtb,
            fixture_dtb_with_memory_region(mem_base, mem_size),
        )
        .unwrap();

        let mut opts = MachineOptions::default();
        opts.kernel = Some(image);
        opts.dtb = Some(dtb);
        opts.initrd = Some(initrd);
        opts.bios = BiosMode::Builtin;

        let machine = build_k230(&opts, &RuntimeBackends::new()).unwrap();
        assert_eq!(
            read_mem(&machine, initrd_base, initrd_blob.len()),
            initrd_blob
        );
    }

    #[test]
    fn k230_loader_boot_places_sdk_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let fw = dir.path().join("fw.uImage");
        let image = dir.path().join("Image");
        let initrd = dir.path().join("rootfs.cpio.gz");
        let dtb = dir.path().join("k230.dtb");
        std::fs::write(&fw, [0x11, 0x22, 0x33, 0x44]).unwrap();
        std::fs::write(&image, [0x55, 0x66, 0x77, 0x88]).unwrap();
        std::fs::write(&initrd, [0xaa, 0xbb, 0xcc, 0xdd]).unwrap();
        std::fs::write(&dtb, [0xde, 0xad, 0xbe, 0xef]).unwrap();

        let mut opts = MachineOptions::default();
        opts.bios = BiosMode::None;
        opts.loaders = vec![
            LoaderSpec {
                file: fw,
                addr: Some(0x0c10_0000),
                cpu_num: None,
                force_raw: true,
            },
            LoaderSpec {
                file: image,
                addr: Some(0x0820_0000),
                cpu_num: None,
                force_raw: true,
            },
            LoaderSpec {
                file: initrd,
                addr: Some(0x0a10_0000),
                cpu_num: None,
                force_raw: true,
            },
            LoaderSpec {
                file: dtb,
                addr: Some(0x0a00_0000),
                cpu_num: None,
                force_raw: true,
            },
        ];

        let machine = build_k230(&opts, &RuntimeBackends::new()).unwrap();
        assert_eq!(
            read_mem(&machine, 0x0c10_0000, 4),
            vec![0x11, 0x22, 0x33, 0x44]
        );
        assert_eq!(
            read_mem(&machine, 0x0820_0000, 4),
            vec![0x55, 0x66, 0x77, 0x88]
        );
        assert_eq!(
            read_mem(&machine, 0x0a10_0000, 4),
            vec![0xaa, 0xbb, 0xcc, 0xdd]
        );
        assert_eq!(
            read_mem(&machine, 0x0a00_0000, 4),
            vec![0xde, 0xad, 0xbe, 0xef]
        );
    }

    #[test]
    fn k230_loader_boot_rejects_overflowing_payload_range() {
        let dir = tempfile::tempdir().unwrap();
        let fw = dir.path().join("fw.uImage");
        std::fs::write(&fw, [0x11, 0x22, 0x33, 0x44]).unwrap();

        let mut opts = MachineOptions::default();
        opts.bios = BiosMode::None;
        opts.loaders = vec![LoaderSpec {
            file: fw,
            addr: Some(u64::MAX - 1),
            cpu_num: None,
            force_raw: true,
        }];
        let err = build_k230(&opts, &RuntimeBackends::new())
            .unwrap_err()
            .to_string();
        assert!(err.contains("overflow") || err.contains("outside"), "{err}");
    }

    fn qemu_system_riscv64() -> Option<String> {
        machina_oracle::qemu::find_qemu("riscv64")
    }

    #[test]
    fn qemu_k230_wdt_register_mask_slice_matches_machina() {
        use machina_hw_watchdog::k230::{
            K230Wdt, K230WdtMmio, CR, PROT_LEVEL, TORR,
        };
        use machina_memory::region::MmioOps;
        use machina_oracle::qemu::QemuProbe;

        let Some(qemu) = qemu_system_riscv64() else {
            eprintln!("skip: qemu-system-riscv64 not found");
            return;
        };

        let extra = vec![
            "-accel".to_string(),
            "qtest".to_string(),
            "-bios".to_string(),
            "none".to_string(),
        ];
        let mut probe = match QemuProbe::spawn(&qemu, "k230", &extra) {
            Ok(probe) => probe,
            Err(err) => {
                eprintln!("skip: cannot start QEMU k230 qtest slice: {err}");
                return;
            }
        };

        let base = 0x9110_6000;
        probe.send_write(base + CR, 4, u64::MAX).unwrap();
        probe.send_read(base + CR, 4).unwrap();
        probe.send_write(base + TORR, 4, u64::MAX).unwrap();
        probe.send_read(base + TORR, 4).unwrap();
        probe.send_write(base + PROT_LEVEL, 4, u64::MAX).unwrap();
        probe.send_read(base + PROT_LEVEL, 4).unwrap();

        let qemu_values = match probe.finish() {
            Ok(values) if values.len() == 3 => values,
            Ok(values) => {
                eprintln!(
                    "skip: unexpected QEMU k230 qtest response count: {}",
                    values.len()
                );
                return;
            }
            Err(err) => {
                eprintln!("skip: QEMU k230 qtest slice unavailable: {err}");
                return;
            }
        };

        let wdt = K230Wdt::new_named("k230-wdt0");
        let mmio = K230WdtMmio(wdt);
        mmio.write(CR, 4, u64::MAX);
        let machina_cr = mmio.read(CR, 4);
        mmio.write(TORR, 4, u64::MAX);
        let machina_torr = mmio.read(TORR, 4);
        mmio.write(PROT_LEVEL, 4, u64::MAX);
        let machina_prot = mmio.read(PROT_LEVEL, 4);

        assert_eq!(qemu_values, vec![machina_cr, machina_torr, machina_prot]);
    }

    #[test]
    fn k230_sdk_boot_artifacts_are_discovered_for_opt_in_smoke() {
        let Some(sdk) =
            std::env::var_os("MACHINA_K230_SDK").map(std::path::PathBuf::from)
        else {
            eprintln!("skip: MACHINA_K230_SDK not set");
            return;
        };

        assert!(sdk.join("images/little-core/Image").is_file());
        assert!(sdk.join("images/little-core/k230.dtb").is_file());
        assert!(sdk.join("images/little-core/rootfs.cpio.gz").is_file());
        assert!(sdk.join("images/little-core/fw_jump.bin").is_file());
        assert!(sdk.join("little/uboot/u-boot").is_file());
    }
}
