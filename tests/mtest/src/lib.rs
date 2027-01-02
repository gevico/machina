#![forbid(unsafe_code)]

pub mod session;
pub use session::MTestSession;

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

    // ── Firmware-free QTest equivalent MTest suite ──────────────────────

    #[test]
    fn mtest_k230_wdt_virtual_clock_step_without_firmware() {
        use machina_hw_watchdog::k230::{
            COMP_TYPE, COMP_TYPE_VAL, CR, CR_RMOD, CR_WDT_EN, EOI, STAT,
            STAT_INT, TORR,
        };

        let dts = r#"/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;
    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;

        clk_wdt: clock-wdt {
            compatible = "fixed-clock";
            #clock-cells = <0>;
            clock-frequency = <1000000>;
        };

        wdt0: watchdog@91100000 {
            compatible = "machina,k230-wdt";
            reg = <0x0 0x91100000 0x0 0x100>;
            clocks = <&clk_wdt>;
        };
    };
};
"#;
        let m = crate::MTestSession::from_dts(dts).expect("assemble mtest");
        let base = 0x9110_0000u64;

        // Read hardware identification register directly without firmware.
        assert_eq!(m.readl(base + COMP_TYPE), COMP_TYPE_VAL);

        // Arm K230 watchdog (TORR=0 -> 65536 ticks @ 1 MHz = 65.536 ms).
        m.writel(base + TORR, 0);
        m.writel(base + CR, CR_RMOD | CR_WDT_EN);
        assert_eq!(m.readl(base + STAT) & STAT_INT, 0);

        // Halfway through virtual period: still not expired.
        m.clock_step_ns(30_000_000);
        assert_eq!(m.readl(base + STAT) & STAT_INT, 0);

        // Step past deadline: hardware watchdog expires deterministically.
        m.clock_step_ns(40_000_000);
        assert_eq!(m.readl(base + STAT) & STAT_INT, STAT_INT);

        // Clear interrupt via EOI and verify reset restores clean state.
        m.writel(base + EOI, 1);
        assert_eq!(m.readl(base + STAT) & STAT_INT, 0);
        m.reset_all();
        assert_eq!(m.readl(base + CR), 0);
    }

    #[test]
    fn mtest_pcie_ecam_enumeration_mdio_phy_and_nic_dma_without_firmware() {
        use machina_hw_core::net::{
            BMSR_ANEGCOMPLETE, BMSR_LSTATUS, MII_BMSR, MII_PHYSID1, MII_PHYSID2,
        };
        use machina_hw_core::pci::{PciAddress, PCI_DEVICE_ID, PCI_VENDOR_ID};
        use machina_hw_pci::nic::{
            CTRL_TX_EN, IRQ_TX_DONE, MDIC_DATA_MASK, MDIC_OP_READ,
            MDIC_PHY_SHIFT, MDIC_READY, MDIC_REG_SHIFT, PCI_NIC_BAR0_SIZE,
            PCI_NIC_DEVICE_ID, PCI_NIC_VENDOR_ID, REG_CTRL, REG_IER, REG_ISR,
            REG_MAC_HI, REG_MAC_LO, REG_MDIC, REG_STATUS, REG_TX_ADDR_HI,
            REG_TX_ADDR_LO, REG_TX_CMD, REG_TX_LEN, STATUS_LINK_UP,
            STATUS_TX_DONE,
        };

        let dts = r#"/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;

    memory@80000000 {
        device_type = "memory";
        reg = <0x0 0x80000000 0x0 0x00100000>;
    };

    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;

        pcie0: pcie@30000000 {
            compatible = "pci-host-ecam-generic";
            device_type = "pci";
            reg = <0x0 0x30000000 0x0 0x00100000
                   0x0 0x40000000 0x0 0x00100000>;
            #address-cells = <3>;
            #size-cells = <2>;

            nic0: ethernet@1,0 {
                compatible = "machina,pci-nic";
                reg = <0 1 0>;
                local-mac-address = "52:54:00:aa:bb:cc";
            };
        };
    };
};
"#;
        let m = crate::MTestSession::from_dts(dts).expect("assemble PCI mtest");
        let ecam = 0x3000_0000u64;
        let bdf = PciAddress::new(0, 1, 0).unwrap();
        let empty = PciAddress::new(0, 2, 0).unwrap();

        // Firmware-free ECAM scan: empty slot reads 0xFFFF, NIC matches ID.
        assert_eq!(m.pci_config_read(ecam, empty, PCI_VENDOR_ID, 2), 0xFFFF);
        assert_eq!(
            m.pci_config_read(ecam, bdf, PCI_VENDOR_ID, 2) as u16,
            PCI_NIC_VENDOR_ID
        );
        assert_eq!(
            m.pci_config_read(ecam, bdf, PCI_DEVICE_ID, 2) as u16,
            PCI_NIC_DEVICE_ID
        );

        // Probe BAR0 size and map into PCI outbound MMIO window.
        assert_eq!(m.pci_probe_bar32(ecam, bdf, 0), PCI_NIC_BAR0_SIZE);
        let bar0 = 0x4001_0000u64;
        m.pci_map_bar32_and_enable(ecam, bdf, 0, bar0 as u32);

        // Verify MAC registers and live carrier link via BAR0.
        assert_eq!(m.readl(bar0 + REG_MAC_LO), 0xAA00_5452);
        assert_eq!(m.readl(bar0 + REG_MAC_HI), 0x0000_CCBB);
        assert_eq!(m.readl(bar0 + REG_STATUS) & STATUS_LINK_UP, STATUS_LINK_UP);

        // Probe Clause 22 MDIO PHY via NIC's MDIC register.
        let mdio_read = |reg: u8| {
            let cmd = MDIC_OP_READ
                | (1u32 << MDIC_PHY_SHIFT)
                | (u32::from(reg) << MDIC_REG_SHIFT);
            m.writel(bar0 + REG_MDIC, cmd);
            let res = m.readl(bar0 + REG_MDIC);
            assert_ne!(res & MDIC_READY, 0);
            (res & MDIC_DATA_MASK) as u16
        };
        assert_eq!(mdio_read(MII_PHYSID1), 0x001C);
        assert_eq!(mdio_read(MII_PHYSID2), 0xC916);
        assert_eq!(
            mdio_read(MII_BMSR) & (BMSR_LSTATUS | BMSR_ANEGCOMPLETE),
            BMSR_LSTATUS | BMSR_ANEGCOMPLETE
        );

        // Write raw Ethernet frame into guest RAM and kick DMA TX via BAR0.
        let tx_gpa = 0x8000_2000u64;
        let frame =
            b"\xff\xff\xff\xff\xff\xff\x52\x54\x00\xaa\xbb\xcc\x08\x00MTEST-TX";
        assert!(m.memwrite(tx_gpa, frame));
        m.writel(bar0 + REG_IER, IRQ_TX_DONE);
        m.writel(bar0 + REG_CTRL, CTRL_TX_EN);
        m.writel(bar0 + REG_TX_ADDR_LO, tx_gpa as u32);
        m.writel(bar0 + REG_TX_ADDR_HI, (tx_gpa >> 32) as u32);
        m.writel(bar0 + REG_TX_LEN, frame.len() as u32);
        m.writel(bar0 + REG_TX_CMD, 1);

        assert_ne!(m.readl(bar0 + REG_STATUS) & STATUS_TX_DONE, 0);
        assert_eq!(m.readl(bar0 + REG_ISR) & IRQ_TX_DONE, IRQ_TX_DONE);

        // W1C clears ISR; machine reset unmaps BAR0 cleanly.
        m.writel(bar0 + REG_ISR, IRQ_TX_DONE);
        assert_eq!(m.readl(bar0 + REG_ISR), 0);
        m.reset_all();
        assert_eq!(m.readl(bar0 + REG_STATUS), 0xFFFF_FFFF);
    }

    #[test]
    fn mtest_usb_host_enumeration_and_bt_hci_without_firmware() {
        use machina_hw_core::usb::{
            UsbSetupPacket, USB_DT_DEVICE, USB_REQ_GET_DESCRIPTOR,
            USB_REQ_SET_ADDRESS, USB_REQ_SET_CONFIGURATION,
        };
        use machina_hw_core::wireless::{
            HCI_EVT_CMD_COMPLETE, HCI_OP_READ_BD_ADDR, HCI_OP_RESET,
        };
        use machina_hw_usb::bt_hci::{USB_BT_PID, USB_BT_VID};
        use machina_hw_usb::host::{
            CMD_CONTROL, CMD_DATA, EP_CTRL_DIR_IN, EP_CTRL_TYPE_SHIFT,
            PORT_CONNECTED, PORT_ENABLED, REG_BUF_ADDR_HI, REG_BUF_ADDR_LO,
            REG_BUF_LEN, REG_CAP_PORTS, REG_CMD, REG_DEV_ADDR, REG_EP_CTRL,
            REG_PORT_SEL, REG_PORT_STATUS, REG_SETUP_HI, REG_SETUP_LO,
            REG_STATUS, REG_VERSION, REG_XFER_LEN, STATUS_ACK,
            USB_HOST_VERSION,
        };

        let dts = r#"/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;

    memory@80000000 {
        device_type = "memory";
        reg = <0x0 0x80000000 0x0 0x00100000>;
    };

    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;

        usb0: usb@50000000 {
            compatible = "machina,usb-host";
            reg = <0x0 0x50000000 0x0 0x100>;
            machina,num-ports = <4>;
            #address-cells = <1>;
            #size-cells = <0>;

            bt0: bluetooth@0 {
                compatible = "machina,usb-bt-hci";
                reg = <0>;
                local-bd-address = "aa:bb:cc:dd:ee:01";
            };
        };
    };
};
"#;
        let m = crate::MTestSession::from_dts(dts).expect("assemble USB mtest");
        let base = 0x5000_0000u64;
        let dma_buf = 0x8000_4000u64;

        assert_eq!(m.readl(base + REG_VERSION), USB_HOST_VERSION);
        assert_eq!(m.readl(base + REG_CAP_PORTS), 4);
        m.writel(base + REG_PORT_SEL, 0);
        let pst = m.readl(base + REG_PORT_STATUS);
        assert_eq!(
            pst & (PORT_CONNECTED | PORT_ENABLED),
            PORT_CONNECTED | PORT_ENABLED
        );

        let submit_ctrl = |addr: u8, setup: UsbSetupPacket, len: u32| {
            let raw = setup.to_bytes();
            m.writel(base + REG_DEV_ADDR, u32::from(addr));
            m.writel(
                base + REG_SETUP_LO,
                u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
            );
            m.writel(
                base + REG_SETUP_HI,
                u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]),
            );
            m.writel(base + REG_BUF_ADDR_LO, dma_buf as u32);
            m.writel(base + REG_BUF_ADDR_HI, (dma_buf >> 32) as u32);
            m.writel(base + REG_BUF_LEN, len);
            m.writel(base + REG_CMD, CMD_CONTROL);
            assert_eq!(m.readl(base + REG_STATUS), STATUS_ACK);
        };

        // 1. USB GET_DESCRIPTOR(DEVICE) -> DMA into guest RAM.
        submit_ctrl(
            0,
            UsbSetupPacket {
                request_type: 0x80,
                request: USB_REQ_GET_DESCRIPTOR,
                value: u16::from(USB_DT_DEVICE) << 8,
                index: 0,
                length: 18,
            },
            18,
        );
        assert_eq!(m.readl(base + REG_XFER_LEN), 18);
        let desc = m.memread(dma_buf, 18);
        assert_eq!(u16::from_le_bytes([desc[8], desc[9]]), USB_BT_VID);
        assert_eq!(u16::from_le_bytes([desc[10], desc[11]]), USB_BT_PID);

        // 2. USB SET_ADDRESS(5) + SET_CONFIGURATION(1).
        submit_ctrl(
            0,
            UsbSetupPacket {
                request_type: 0x00,
                request: USB_REQ_SET_ADDRESS,
                value: 5,
                index: 0,
                length: 0,
            },
            0,
        );
        submit_ctrl(
            5,
            UsbSetupPacket {
                request_type: 0x00,
                request: USB_REQ_SET_CONFIGURATION,
                value: 1,
                index: 0,
                length: 0,
            },
            0,
        );

        // 3. Send HCI_Reset + HCI_Read_BD_ADDR via USB Class Control OUT.
        for opcode in [HCI_OP_RESET, HCI_OP_READ_BD_ADDR] {
            let cmd = [(opcode & 0xFF) as u8, (opcode >> 8) as u8, 0];
            assert!(m.memwrite(dma_buf, &cmd));
            submit_ctrl(
                5,
                UsbSetupPacket {
                    request_type: 0x20,
                    request: 0,
                    value: 0,
                    index: 0,
                    length: 3,
                },
                3,
            );
        }

        // 4. Poll Interrupt EP1 IN to read HCI Command Complete events.
        let ep1_intr_in = 1u32 | EP_CTRL_DIR_IN | (3u32 << EP_CTRL_TYPE_SHIFT);
        m.writel(base + REG_DEV_ADDR, 5);
        m.writel(base + REG_EP_CTRL, ep1_intr_in);
        m.writel(base + REG_BUF_ADDR_LO, dma_buf as u32);
        m.writel(base + REG_BUF_ADDR_HI, (dma_buf >> 32) as u32);
        m.writel(base + REG_BUF_LEN, 64);

        // First event: HCI_Reset Command Complete.
        m.writel(base + REG_CMD, CMD_DATA);
        assert_eq!(m.readl(base + REG_STATUS), STATUS_ACK);
        let ev1 = m.memread(dma_buf, m.readl(base + REG_XFER_LEN) as usize);
        assert_eq!(ev1[0], HCI_EVT_CMD_COMPLETE);
        assert_eq!(ev1[5], 0x00);

        // Second event: HCI_Read_BD_ADDR Command Complete with AA:BB:CC:DD:EE:01.
        m.writel(base + REG_CMD, CMD_DATA);
        assert_eq!(m.readl(base + REG_STATUS), STATUS_ACK);
        let ev2 = m.memread(dma_buf, m.readl(base + REG_XFER_LEN) as usize);
        assert_eq!(ev2[0], HCI_EVT_CMD_COMPLETE);
        assert_eq!(&ev2[6..12], &[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01]);
    }

    #[test]
    fn mtest_fault_injection_and_device_trace_without_firmware() {
        use machina_hw_watchdog::k230::{COMP_TYPE, COMP_TYPE_VAL};

        let dts = r#"/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;
    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;
        wdt0: watchdog@91100000 {
            compatible = "machina,k230-wdt";
            reg = <0x0 0x91100000 0x0 0x100>;
        };
    };
};
"#;
        let m = crate::MTestSession::from_dts(dts).expect("assemble mtest");
        let base = 0x9110_0000u64;
        assert_eq!(m.readl(base + COMP_TYPE), COMP_TYPE_VAL);

        let inj = m.fault_injector();
        let id = crate::inject_read_fault(
            &inj,
            "watchdog@91100000",
            Some(COMP_TYPE),
            0xDEAD_BEEF,
        );
        assert_eq!(m.readl(base + COMP_TYPE), 0xDEAD_BEEF);
        assert!(inj.remove_rule(id));
        assert_eq!(m.readl(base + COMP_TYPE), COMP_TYPE_VAL);

        crate::enable_device_trace_capture(&["watchdog@91100000"], 64);
        let _ = m.readl(base + COMP_TYPE);
        let events = crate::read_trace_events(16);
        assert!(
            events.iter().any(|e| e.contains("watchdog@91100000")),
            "expected trace event for watchdog@91100000; got {events:?}"
        );
        crate::clear_trace_capture();
    }

    #[test]
    fn mtest_bochs_vga_pci_modeset_vram_and_surface_render_without_firmware() {
        use machina_hw_core::pci::{PciAddress, PCI_DEVICE_ID, PCI_VENDOR_ID};
        use machina_hw_display::dt::BochsVgaDt;
        use machina_hw_display::vga::{
            BOCHS_DISPI_MMIO_BASE, BOCHS_VGA_DEVICE_ID, BOCHS_VGA_VENDOR_ID,
            VBE_DISPI_ENABLED, VBE_DISPI_ID5, VBE_DISPI_INDEX_BPP,
            VBE_DISPI_INDEX_ENABLE, VBE_DISPI_INDEX_ID, VBE_DISPI_INDEX_XRES,
            VBE_DISPI_INDEX_YRES, VBE_DISPI_LFB_ENABLED, VGA_MMIO_BAR_SIZE,
        };
        use machina_ui::HeadlessDisplaySink;

        let dts = r#"/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;
    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;

        pcie0: pcie@30000000 {
            compatible = "pci-host-ecam-generic";
            device_type = "pci";
            reg = <0x0 0x30000000 0x0 0x00100000
                   0x0 0x40000000 0x0 0x01000000>;
            #address-cells = <3>;
            #size-cells = <2>;

            vga0: display@2,0 {
                compatible = "bochs,display";
                reg = <0 2 0>;
                machina,vram-bytes = <0x100000>;
            };
        };
    };
};
"#;
        let m = crate::MTestSession::from_dts(dts).expect("assemble VGA mtest");
        let sink = HeadlessDisplaySink::new();
        let vga_dt = m
            .instances()
            .iter()
            .find_map(|i| {
                (&*i.device as &dyn std::any::Any).downcast_ref::<BochsVgaDt>()
            })
            .expect("find BochsVgaDt instance");
        vga_dt.device().add_sink(Arc::clone(&sink) as _);

        let ecam = 0x3000_0000u64;
        let bdf = PciAddress::new(0, 2, 0).unwrap();
        assert_eq!(
            m.pci_config_read(ecam, bdf, PCI_VENDOR_ID, 2) as u16,
            BOCHS_VGA_VENDOR_ID
        );
        assert_eq!(
            m.pci_config_read(ecam, bdf, PCI_DEVICE_ID, 2) as u16,
            BOCHS_VGA_DEVICE_ID
        );
        assert_eq!(m.pci_probe_bar32(ecam, bdf, 0), 0x0010_0000);
        assert_eq!(m.pci_probe_bar32(ecam, bdf, 2), VGA_MMIO_BAR_SIZE);

        let vram_base = 0x4010_0000u64;
        let mmio_base = 0x4001_0000u64;
        m.pci_config_write(ecam, bdf, 0x10, 4, vram_base);
        m.pci_map_bar32_and_enable(ecam, bdf, 2, mmio_base as u32);

        // Verify Bochs VBE DISPI ID (0xB0C5) and modeset 64x48x32bpp.
        let dispi =
            |idx: usize| mmio_base + BOCHS_DISPI_MMIO_BASE + (idx as u64) * 2;
        assert_eq!(m.readw(dispi(VBE_DISPI_INDEX_ID)), VBE_DISPI_ID5);
        m.writew(dispi(VBE_DISPI_INDEX_XRES), 64);
        m.writew(dispi(VBE_DISPI_INDEX_YRES), 48);
        m.writew(dispi(VBE_DISPI_INDEX_BPP), 32);
        m.writew(
            dispi(VBE_DISPI_INDEX_ENABLE),
            VBE_DISPI_ENABLED | VBE_DISPI_LFB_ENABLED,
        );

        // Write pure red (0x00FF0000) at (0,0) and blue (0x000000FF) at (1,0).
        m.writel(vram_base, 0x00FF_0000);
        m.writel(vram_base + 4, 0x0000_00FF);

        let surf = sink.latest_surface();
        assert_eq!((surf.width(), surf.height()), (64, 48));
        assert_eq!(surf.pixel_at(0, 0), Some(0x00FF_0000));
        assert_eq!(surf.pixel_at(1, 0), Some(0x0000_00FF));
        assert!(sink.update_count() >= 3);
        let ppm = sink.export_ppm();
        assert!(ppm.starts_with(b"P6\n64 48\n255\n"));
    }

    #[test]
    fn mtest_virtio_blk_pci_and_gpu_pci_dma_without_firmware() {
        use machina_hw_core::pci::{
            PciAddress, PCI_CAPABILITY_LIST, PCI_DEVICE_ID, PCI_VENDOR_ID,
        };
        use machina_hw_display::dt::VirtioGpuPciDt;
        use machina_hw_display::virtio_gpu::{
            VIRTIO_GPU_CMD_GET_DISPLAY_INFO,
            VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING,
            VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, VIRTIO_GPU_CMD_RESOURCE_FLUSH,
            VIRTIO_GPU_CMD_SET_SCANOUT, VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D,
            VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM, VIRTIO_GPU_RESP_OK_DISPLAY_INFO,
            VIRTIO_GPU_RESP_OK_NODATA,
        };
        use machina_hw_virtio::pci::{
            COMMON_Q_AVAILLO, COMMON_Q_DESCLO, COMMON_Q_ENABLE,
            COMMON_Q_SELECT, COMMON_Q_SIZE, COMMON_Q_USEDLO, COMMON_STATUS,
            PCI_CAP_ID_VNDR, VIRTIO_PCI_BAR_INDEX, VIRTIO_PCI_BAR_SIZE,
            VIRTIO_PCI_COMMON_OFF, VIRTIO_PCI_DEVICE_BASE,
            VIRTIO_PCI_DEVICE_OFF, VIRTIO_PCI_ISR_OFF, VIRTIO_PCI_NOTIFY_OFF,
            VIRTIO_PCI_VENDOR_ID,
        };
        use machina_ui::HeadlessDisplaySink;

        let dts = r#"/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;

    memory@80000000 {
        device_type = "memory";
        reg = <0x0 0x80000000 0x0 0x00400000>;
    };

    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;

        pcie0: pcie@30000000 {
            compatible = "pci-host-ecam-generic";
            device_type = "pci";
            reg = <0x0 0x30000000 0x0 0x00100000
                   0x0 0x40000000 0x0 0x00400000>;
            #address-cells = <3>;
            #size-cells = <2>;

            blk0: block@1,0 {
                compatible = "virtio,pci-blk";
                reg = <0 1 0>;
                machina,size-bytes = <0x10000>;
            };

            gpu0: gpu@3,0 {
                compatible = "virtio,pci-gpu";
                reg = <0 3 0>;
                machina,width = <32>;
                machina,height = <24>;
            };
        };
    };
};
"#;
        let m = crate::MTestSession::from_dts(dts)
            .expect("assemble VirtIO-PCI mtest");
        let ecam = 0x3000_0000u64;

        // 1. Verify VirtIO-Blk-PCI enumeration, capability list, and DMA I/O.
        let blk_bdf = PciAddress::new(0, 1, 0).unwrap();
        assert_eq!(
            m.pci_config_read(ecam, blk_bdf, PCI_VENDOR_ID, 2) as u16,
            VIRTIO_PCI_VENDOR_ID
        );
        assert_eq!(
            m.pci_config_read(ecam, blk_bdf, PCI_DEVICE_ID, 2) as u16,
            VIRTIO_PCI_DEVICE_BASE + 2
        );
        let cap0 =
            m.pci_config_read(ecam, blk_bdf, PCI_CAPABILITY_LIST, 1) as usize;
        assert_eq!(
            m.pci_config_read(ecam, blk_bdf, cap0, 1) as u8,
            PCI_CAP_ID_VNDR
        );
        assert_eq!(
            m.pci_probe_bar32(ecam, blk_bdf, VIRTIO_PCI_BAR_INDEX),
            VIRTIO_PCI_BAR_SIZE
        );
        let blk_bar = 0x4001_0000u64;
        m.pci_map_bar32_and_enable(
            ecam,
            blk_bdf,
            VIRTIO_PCI_BAR_INDEX,
            blk_bar as u32,
        );
        // Capacity in 512-byte sectors at DEVICE_CFG + 0 (65536 / 512 == 128).
        assert_eq!(m.readq(blk_bar + VIRTIO_PCI_DEVICE_OFF), 128);

        // Configure VirtQueue 0 on virtio-blk-pci and write + read sector 0.
        let desc_gpa = 0x8001_0000u64;
        let avail_gpa = 0x8001_1000u64;
        let used_gpa = 0x8001_2000u64;
        let req_gpa = 0x8001_3000u64;
        let data_gpa = 0x8001_4000u64;
        let status_gpa = 0x8001_5000u64;

        let setup_vq0 = |bar: u64, d: u64, a: u64, u: u64| {
            m.writeb(bar + VIRTIO_PCI_COMMON_OFF + COMMON_STATUS, 0x0F);
            m.writew(bar + VIRTIO_PCI_COMMON_OFF + COMMON_Q_SELECT, 0);
            m.writew(bar + VIRTIO_PCI_COMMON_OFF + COMMON_Q_SIZE, 16);
            m.writel(bar + VIRTIO_PCI_COMMON_OFF + COMMON_Q_DESCLO, d as u32);
            m.writel(bar + VIRTIO_PCI_COMMON_OFF + COMMON_Q_AVAILLO, a as u32);
            m.writel(bar + VIRTIO_PCI_COMMON_OFF + COMMON_Q_USEDLO, u as u32);
            m.writew(bar + VIRTIO_PCI_COMMON_OFF + COMMON_Q_ENABLE, 1);
        };
        let write_desc = |base: u64,
                          idx: u64,
                          addr: u64,
                          len: u32,
                          flags: u16,
                          next: u16| {
            let off = base + idx * 16;
            m.writeq(off, addr);
            m.writel(off + 8, len);
            m.writew(off + 12, flags);
            m.writew(off + 14, next);
        };
        setup_vq0(blk_bar, desc_gpa, avail_gpa, used_gpa);

        // Write sector 0 with "VIRTIO-PCI-BLK!!".
        let mut blk_req = [0u8; 16];
        blk_req[0..4].copy_from_slice(&1u32.to_le_bytes()); // VIRTIO_BLK_T_OUT
        assert!(m.memwrite(req_gpa, &blk_req));
        let mut sector_out = [0u8; 512];
        sector_out[..16].copy_from_slice(b"VIRTIO-PCI-BLK!!");
        assert!(m.memwrite(data_gpa, &sector_out));
        assert!(m.memwrite(status_gpa, &[0xFF]));
        write_desc(desc_gpa, 0, req_gpa, 16, 1, 1);
        write_desc(desc_gpa, 1, data_gpa, 512, 1, 2);
        write_desc(desc_gpa, 2, status_gpa, 1, 2, 0);
        m.writew(avail_gpa + 4, 0);
        m.writew(avail_gpa + 2, 1);
        m.writel(blk_bar + VIRTIO_PCI_NOTIFY_OFF, 0);
        assert_eq!(m.readb(status_gpa), 0);
        assert_ne!(m.readb(blk_bar + VIRTIO_PCI_ISR_OFF) & 1, 0);

        // Read back sector 0 into a clean buffer.
        blk_req[0..4].copy_from_slice(&0u32.to_le_bytes()); // VIRTIO_BLK_T_IN
        assert!(m.memwrite(req_gpa, &blk_req));
        assert!(m.memwrite(data_gpa, &[0u8; 512]));
        write_desc(desc_gpa, 1, data_gpa, 512, 3, 2); // NEXT | WRITE
        m.writew(avail_gpa + 6, 0);
        m.writew(avail_gpa + 2, 2);
        m.writel(blk_bar + VIRTIO_PCI_NOTIFY_OFF, 0);
        assert_eq!(m.readb(status_gpa), 0);
        assert_eq!(&m.memread(data_gpa, 16), b"VIRTIO-PCI-BLK!!");

        // 2. Verify VirtIO-GPU-PCI 2D scanout + backing DMA + flush.
        let gpu_bdf = PciAddress::new(0, 3, 0).unwrap();
        assert_eq!(
            m.pci_config_read(ecam, gpu_bdf, PCI_DEVICE_ID, 2) as u16,
            VIRTIO_PCI_DEVICE_BASE + 16
        );
        let gpu_bar = 0x4002_0000u64;
        m.pci_map_bar32_and_enable(
            ecam,
            gpu_bdf,
            VIRTIO_PCI_BAR_INDEX,
            gpu_bar as u32,
        );
        let sink = HeadlessDisplaySink::new();
        let gpu_dt = m
            .instances()
            .iter()
            .find_map(|i| {
                (&*i.device as &dyn std::any::Any)
                    .downcast_ref::<VirtioGpuPciDt>()
            })
            .expect("find VirtioGpuPciDt");
        gpu_dt.display().add_sink(Arc::clone(&sink) as _);

        let g_desc = 0x8002_0000u64;
        let g_avail = 0x8002_1000u64;
        let g_used = 0x8002_2000u64;
        let g_cmd = 0x8002_3000u64;
        let g_resp = 0x8002_4000u64;
        let g_fb = 0x8003_0000u64;
        setup_vq0(gpu_bar, g_desc, g_avail, g_used);

        let mut avail_idx = 0u16;
        let mut run_gpu_cmd = |cmd: &[u8], resp_len: u32| -> Vec<u8> {
            assert!(m.memwrite(g_cmd, cmd));
            assert!(m.memwrite(g_resp, &vec![0u8; resp_len as usize]));
            write_desc(g_desc, 0, g_cmd, cmd.len() as u32, 1, 1);
            write_desc(g_desc, 1, g_resp, resp_len, 2, 0);
            m.writew(g_avail + 4 + u64::from(avail_idx % 16) * 2, 0);
            avail_idx = avail_idx.wrapping_add(1);
            m.writew(g_avail + 2, avail_idx);
            m.writel(gpu_bar + VIRTIO_PCI_NOTIFY_OFF, 0);
            m.memread(g_resp, resp_len as usize)
        };

        let make_hdr = |ty: u32| {
            let mut h = vec![0u8; 24];
            h[0..4].copy_from_slice(&ty.to_le_bytes());
            h
        };

        // GET_DISPLAY_INFO -> 32x24 enabled scanout 0.
        let disp_resp =
            run_gpu_cmd(&make_hdr(VIRTIO_GPU_CMD_GET_DISPLAY_INFO), 408);
        assert_eq!(
            u32::from_le_bytes([
                disp_resp[0],
                disp_resp[1],
                disp_resp[2],
                disp_resp[3]
            ]),
            VIRTIO_GPU_RESP_OK_DISPLAY_INFO
        );
        assert_eq!(
            u32::from_le_bytes([
                disp_resp[32],
                disp_resp[33],
                disp_resp[34],
                disp_resp[35]
            ]),
            32
        );

        // RESOURCE_CREATE_2D (id=1, 32x24 BGRX8888).
        let mut c_create = make_hdr(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D);
        c_create.extend_from_slice(&1u32.to_le_bytes());
        c_create
            .extend_from_slice(&VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM.to_le_bytes());
        c_create.extend_from_slice(&32u32.to_le_bytes());
        c_create.extend_from_slice(&24u32.to_le_bytes());
        let r = run_gpu_cmd(&c_create, 24);
        assert_eq!(
            u32::from_le_bytes([r[0], r[1], r[2], r[3]]),
            VIRTIO_GPU_RESP_OK_NODATA
        );

        // Fill guest backing memory with pure green (0x0000FF00) at pixel (0,0).
        let mut fb = vec![0u8; 32 * 24 * 4];
        fb[0..4].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        assert!(m.memwrite(g_fb, &fb));

        // RESOURCE_ATTACH_BACKING.
        let mut c_att = make_hdr(VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING);
        c_att.extend_from_slice(&1u32.to_le_bytes());
        c_att.extend_from_slice(&1u32.to_le_bytes()); // nr_entries
        c_att.extend_from_slice(&g_fb.to_le_bytes());
        c_att.extend_from_slice(&(fb.len() as u32).to_le_bytes());
        c_att.extend_from_slice(&0u32.to_le_bytes());
        let r = run_gpu_cmd(&c_att, 24);
        assert_eq!(
            u32::from_le_bytes([r[0], r[1], r[2], r[3]]),
            VIRTIO_GPU_RESP_OK_NODATA
        );

        // SET_SCANOUT (scanout 0 -> res 1).
        let mut c_scan = make_hdr(VIRTIO_GPU_CMD_SET_SCANOUT);
        c_scan.extend_from_slice(&0u32.to_le_bytes());
        c_scan.extend_from_slice(&0u32.to_le_bytes());
        c_scan.extend_from_slice(&32u32.to_le_bytes());
        c_scan.extend_from_slice(&24u32.to_le_bytes());
        c_scan.extend_from_slice(&0u32.to_le_bytes()); // scanout_id
        c_scan.extend_from_slice(&1u32.to_le_bytes()); // resource_id
        let r = run_gpu_cmd(&c_scan, 24);
        assert_eq!(
            u32::from_le_bytes([r[0], r[1], r[2], r[3]]),
            VIRTIO_GPU_RESP_OK_NODATA
        );

        // TRANSFER_TO_HOST_2D + RESOURCE_FLUSH.
        let mut c_xfer = make_hdr(VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D);
        c_xfer.extend_from_slice(&0u32.to_le_bytes());
        c_xfer.extend_from_slice(&0u32.to_le_bytes());
        c_xfer.extend_from_slice(&32u32.to_le_bytes());
        c_xfer.extend_from_slice(&24u32.to_le_bytes());
        c_xfer.extend_from_slice(&0u64.to_le_bytes());
        c_xfer.extend_from_slice(&1u32.to_le_bytes());
        c_xfer.extend_from_slice(&0u32.to_le_bytes());
        let r = run_gpu_cmd(&c_xfer, 24);
        assert_eq!(
            u32::from_le_bytes([r[0], r[1], r[2], r[3]]),
            VIRTIO_GPU_RESP_OK_NODATA
        );

        let mut c_flush = make_hdr(VIRTIO_GPU_CMD_RESOURCE_FLUSH);
        c_flush.extend_from_slice(&0u32.to_le_bytes());
        c_flush.extend_from_slice(&0u32.to_le_bytes());
        c_flush.extend_from_slice(&32u32.to_le_bytes());
        c_flush.extend_from_slice(&24u32.to_le_bytes());
        c_flush.extend_from_slice(&1u32.to_le_bytes());
        c_flush.extend_from_slice(&0u32.to_le_bytes());
        let r = run_gpu_cmd(&c_flush, 24);
        assert_eq!(
            u32::from_le_bytes([r[0], r[1], r[2], r[3]]),
            VIRTIO_GPU_RESP_OK_NODATA
        );

        let surf = sink.latest_surface();
        assert_eq!((surf.width(), surf.height()), (32, 24));
        assert_eq!(surf.pixel_at(0, 0), Some(0x0000_FF00));
    }

    #[test]
    fn mtest_gicv3_and_arm_generic_timer_without_firmware() {
        use machina_hw_intc::dt::GicV3Dt;
        use machina_hw_intc::gicv3::GIC_SPURIOUS_INTID;
        use machina_hw_timer::arm_generic::TIMER_CTL_ENABLE;
        use machina_hw_timer::dt::ArmGenericTimerDt;

        let dts = r#"/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;

    cpus {
        #address-cells = <1>;
        #size-cells = <0>;
        cpu0: cpu@0 {
            device_type = "cpu";
            compatible = "arm,cortex-a72";
            reg = <0>;
            enable-method = "psci";
        };
    };

    psci {
        compatible = "arm,psci-0.2";
        method = "hvc";
    };

    intc: intc@8000000 {
        compatible = "arm,gic-v3";
        interrupt-controller;
        #interrupt-cells = <3>;
        reg = <0x0 0x08000000 0x0 0x00010000
               0x0 0x080a0000 0x0 0x00020000>;
    };

    timer {
        compatible = "arm,armv8-timer";
        interrupt-parent = <&intc>;
        interrupts = <1 13 0x4
                      1 14 0x4
                      1 11 0x4
                      1 10 0x4>;
        clock-frequency = <1000000>;
    };
};
"#;
        let m = crate::MTestSession::from_dts(dts)
            .expect("assemble ARM64 GICv3 + Generic Timer mtest");
        let gicd = 0x0800_0000u64;
        let gicr = 0x080A_0000u64;

        // Verify GICv3 PIDR2 architecture revision == 3 (0x30).
        assert_eq!(m.readl(gicd + 0xFFE8), 0x30);
        assert_eq!(m.readl(gicr + 0xFFE8), 0x30);

        // Wake Redistributor 0 and enable Group 1 on GICD.
        m.writel(gicr + 0x0014, 0);
        assert_eq!(m.readl(gicr + 0x0014), 0);
        m.writel(gicd + 0x0000, 0x32); // ARE_NS | EnableGrp1NS

        // Enable PPI 30 (EL1 phys timer) + SGI 5 on GICR SGI_base (+0x10000).
        m.writel(gicr + 0x10100, (1 << 30) | (1 << 5));
        // Enable SPI 33 on GICD_ISENABLER1 (+0x104, bit 1).
        m.writel(gicd + 0x0104, 1 << 1);

        let gic = m
            .instances()
            .iter()
            .find_map(|i| {
                (&*i.device as &dyn std::any::Any)
                    .downcast_ref::<GicV3Dt>()
                    .map(|d| d.device().clone())
            })
            .expect("GicV3Dt probed");
        let timer = m
            .instances()
            .iter()
            .find_map(|i| {
                (&*i.device as &dyn std::any::Any)
                    .downcast_ref::<ArmGenericTimerDt>()
                    .map(|d| d.device().clone())
            })
            .expect("ArmGenericTimerDt probed");

        // Arm EL1 Physical Timer for 10,000 ticks @ 1 MHz = 10 ms.
        timer.write_tval(false, 10_000);
        timer.write_ctl(false, TIMER_CTL_ENABLE);
        assert_eq!(gic.ack_irq(0), GIC_SPURIOUS_INTID);

        // Step halfway (5 ms): not yet expired.
        m.clock_step_ns(5_000_000);
        assert_eq!(gic.ack_irq(0), GIC_SPURIOUS_INTID);

        // Step past 10 ms deadline -> PPI 30 fires in GICv3!
        m.clock_step_ns(6_000_000);
        assert_eq!(gic.ack_irq(0), 30);
        timer.write_ctl(false, 0); // disarm timer
        gic.eoi_irq(0, 30);
        assert_eq!(gic.ack_irq(0), GIC_SPURIOUS_INTID);

        // Test SGI 5 delivery and SPI 33 assertion without firmware.
        gic.send_sgi(0, (5u64 << 24) | 1);
        assert_eq!(gic.ack_irq(0), 5);
        gic.eoi_irq(0, 5);

        gic.set_spi(33, true);
        assert_eq!(gic.ack_irq(0), 33);
        gic.set_spi(33, false);
        gic.eoi_irq(0, 33);
        assert_eq!(gic.ack_irq(0), GIC_SPURIOUS_INTID);
    }
}
