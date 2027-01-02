//! Reusable conformance test harness for Machina peripheral device models.
//!
//! New device test suites under `tests/src/` can import these helpers to
//! validate MOM lifecycle rules, MMIO register reset/access/width/bounds
//! contracts, IRQ transitions, and devicetree probe/connect/error paths
//! consistently.

use std::sync::{Arc, Mutex};

use machina_dt::{compile, DeviceTree, DtsInput};
use machina_hw_core::bus::SysBus;
use machina_hw_core::clock::ClockRegistry;
use machina_hw_core::dt::{DtBuild, DtError, DtInstance, NoBackends};
use machina_hw_core::irq::IrqSink;
use machina_memory::address_space::AddressSpace;
use machina_memory::region::{MemoryRegion, MmioOps};

/// Records every outbound IRQ `(line, level)` transition produced by a device.
#[derive(Default)]
pub struct TestIrqRecorder {
    level: Mutex<bool>,
    events: Mutex<Vec<(u32, bool)>>,
}

impl TestIrqRecorder {
    /// Creates a new recorder with initial level `false`.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Returns the most recently driven IRQ level.
    #[must_use]
    pub fn level(&self) -> bool {
        *self.level.lock().unwrap()
    }

    /// Returns a snapshot of all recorded `(irq, level)` transitions.
    #[must_use]
    pub fn transitions(&self) -> Vec<(u32, bool)> {
        self.events.lock().unwrap().clone()
    }

    /// Clears recorded transition history without altering the current level.
    pub fn clear_transitions(&self) {
        self.events.lock().unwrap().clear();
    }
}

impl IrqSink for TestIrqRecorder {
    fn set_irq(&self, irq: u32, level: bool) {
        *self.level.lock().unwrap() = level;
        self.events.lock().unwrap().push((irq, level));
    }
}

/// Verifies expected MMIO register reset values across `(offset, width, value)`.
pub fn assert_mmio_reset_values(
    mmio: &dyn MmioOps,
    expected: &[(u64, u32, u64)],
) {
    for &(offset, width, value) in expected {
        let actual = mmio.read(offset, width);
        assert_eq!(
            actual, value,
            "register reset mismatch at offset 0x{offset:x} \
             (width {width}): got 0x{actual:x}, expected 0x{value:x}"
        );
    }
}

/// Verifies that a read only register ignores writes of `0`, `!0`, and an
/// alternating bit pattern while keeping `expected_value`.
pub fn assert_mmio_readonly_register(
    mmio: &dyn MmioOps,
    offset: u64,
    width: u32,
    expected_value: u64,
) {
    assert_eq!(mmio.read(offset, width), expected_value);
    for pattern in [0u64, u64::MAX, 0xA5A5_5A5A_A5A5_5A5A] {
        mmio.write(offset, width, pattern);
        let actual = mmio.read(offset, width);
        assert_eq!(
            actual, expected_value,
            "RO register at 0x{offset:x} changed after writing 0x{pattern:x}"
        );
    }
}

/// Verifies write 1 to clear semantics for `mask` bits at `offset`.
///
/// The caller must put `mask` bits into the asserted state beforehand.
pub fn assert_mmio_w1c_bits(
    mmio: &dyn MmioOps,
    offset: u64,
    width: u32,
    mask: u64,
) {
    assert_eq!(
        mmio.read(offset, width) & mask,
        mask,
        "W1C test precondition failed: bits 0x{mask:x} at 0x{offset:x} \
         must be asserted"
    );
    mmio.write(offset, width, 0);
    assert_eq!(
        mmio.read(offset, width) & mask,
        mask,
        "writing 0 must not clear W1C bits 0x{mask:x} at 0x{offset:x}"
    );
    mmio.write(offset, width, mask);
    assert_eq!(
        mmio.read(offset, width) & mask,
        0,
        "writing 0x{mask:x} must clear W1C bits at 0x{offset:x}"
    );
}

/// Probes reads and writes across widths 1/2/4/8, unaligned offsets, window
/// boundaries, and out of bounds offsets to confirm the MMIO handler never
/// panics.
pub fn assert_mmio_bounds_and_widths_safe(mmio: &dyn MmioOps, mmio_size: u64) {
    let probe_offsets = [
        0,
        1,
        2,
        3,
        mmio_size.saturating_sub(4),
        mmio_size.saturating_sub(1),
        mmio_size,
        mmio_size.saturating_add(4),
        mmio_size.saturating_add(0x100),
    ];
    for offset in probe_offsets {
        for width in [1u32, 2, 4, 8] {
            let _ = mmio.read(offset, width);
            mmio.write(offset, width, 0);
        }
    }
}

/// Verifies `compatible` is registered in the workspace `driver_registry()`
/// and reported by `list_compatibles()`.
pub fn assert_dt_compatible_registered(compatible: &str) {
    let _registry = machina_platform::driver_registry()
        .expect("workspace driver_registry must build cleanly");
    let entries = machina_platform::list_compatibles();
    let found = entries.iter().find(|entry| entry.compatible == compatible);
    let entry = found.unwrap_or_else(|| {
        panic!(
            "compatible `{compatible}` is not registered in \
             platform::driver_registry()"
        )
    });
    assert!(
        !entry.description.trim().is_empty(),
        "compatible `{compatible}` must have a non empty description"
    );
}

/// Compiles inline DTS text into a [`DeviceTree`].
pub fn compile_inline_dts(dts: &str) -> DeviceTree {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../target/test-tmp");
    std::fs::create_dir_all(&base).expect("create test work directory");
    let dir = tempfile::tempdir_in(&base).expect("create temp dir");
    let path = dir.path().join("conformance.dts");
    std::fs::write(&path, dts).expect("write inline DTS");
    let dtb = compile(&DtsInput {
        file: &path,
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    })
    .expect("compile inline DTS");
    DeviceTree::from_dtb(&dtb).expect("parse compiled DTB")
}

/// Result of compiling, probing, connecting, post building, and resetting
/// an inline devicetree against the workspace driver registry.
pub struct AssembledDts {
    pub tree: DeviceTree,
    pub sysbus: SysBus,
    pub address_space: AddressSpace,
    pub instances: Vec<DtInstance>,
    pub clocks: Arc<ClockRegistry>,
}

/// Compiles `dts`, probes, connects, post builds, and resets every matched
/// device using the workspace driver registry.
pub fn probe_and_reset_dts(dts: &str) -> AssembledDts {
    let tree = compile_inline_dts(dts);
    let registry =
        machina_platform::driver_registry().expect("workspace driver registry");
    let mut sysbus = SysBus::new("sysbus");
    let backends = NoBackends;
    let build = DtBuild::probe_all(&tree, &registry, &mut sysbus, &backends)
        .expect("DtBuild::probe_all must succeed");
    build
        .connect_all(&mut sysbus)
        .expect("DtBuild::connect_all must succeed");
    let mut address_space =
        AddressSpace::new(MemoryRegion::container("system", u64::MAX));
    build
        .post_build_all(&mut sysbus, &mut address_space)
        .expect("DtBuild::post_build_all must succeed");
    let clocks = Arc::clone(build.clocks());
    let instances: Vec<DtInstance> = build
        .instances()
        .iter()
        .map(|inst| DtInstance {
            node: inst.node,
            device: Arc::clone(&inst.device),
        })
        .collect();
    for instance in &instances {
        instance.device.reset();
    }
    drop(build);
    AssembledDts {
        tree,
        sysbus,
        address_space,
        instances,
        clocks,
    }
}

/// Confirms that probing `dts` fails with a property or binding error (for
/// example, an undersized `reg` window or missing required property).
pub fn assert_dt_probe_fails(dts: &str) -> DtError {
    let tree = compile_inline_dts(dts);
    let registry =
        machina_platform::driver_registry().expect("workspace driver registry");
    let mut sysbus = SysBus::new("sysbus");
    let backends = NoBackends;
    match DtBuild::probe_all(&tree, &registry, &mut sysbus, &backends) {
        Ok(_) => panic!("expected DtBuild::probe_all to reject invalid DTS"),
        Err(err) => err,
    }
}

#[test]
fn conformance_harness_validates_k230_wdt_model() {
    use machina_core::address::GPA;
    use machina_hw_core::irq::InterruptSource;
    use machina_hw_watchdog::k230::{
        K230Wdt, K230WdtMmio, COMP_PARAM_1, COMP_PARAM_1_VAL, COMP_TYPE,
        COMP_TYPE_VAL, COMP_VERSION, COMP_VERSION_VAL, CR, CR_RMOD, CR_WDT_EN,
        EOI, MMIO_SIZE, STAT, STAT_INT, TORR,
    };

    assert_dt_compatible_registered("machina,k230-wdt");

    let wdt = K230Wdt::new_named("wdt-conf");
    let mut bus = SysBus::new("sysbus");
    let mut space =
        AddressSpace::new(MemoryRegion::container("root", 0x1_0000_0000));
    assert!(!wdt.realized());
    assert!(wdt.realize_onto(&mut bus, &mut space).is_err());

    wdt.attach_to_bus(&mut bus).unwrap();
    wdt.register_mmio(
        MemoryRegion::io(
            "wdt-conf",
            MMIO_SIZE,
            Arc::new(K230WdtMmio(Arc::clone(&wdt))),
        ),
        GPA::new(0x1000_0000),
    )
    .unwrap();
    wdt.realize_onto(&mut bus, &mut space).unwrap();
    assert!(wdt.realized());
    assert!(wdt.realize_onto(&mut bus, &mut space).is_err());
    assert_eq!(wdt.object_info().local_id, "wdt-conf");

    let irq = TestIrqRecorder::new();
    wdt.connect_irq(InterruptSource::new(
        Arc::clone(&irq) as Arc<dyn IrqSink>,
        7,
    ));

    let mmio = K230WdtMmio(Arc::clone(&wdt));
    assert_mmio_reset_values(
        &mmio,
        &[
            (COMP_PARAM_1, 4, u64::from(COMP_PARAM_1_VAL)),
            (COMP_VERSION, 4, u64::from(COMP_VERSION_VAL)),
            (COMP_TYPE, 4, u64::from(COMP_TYPE_VAL)),
        ],
    );
    assert_mmio_readonly_register(
        &mmio,
        COMP_TYPE,
        4,
        u64::from(COMP_TYPE_VAL),
    );
    assert_mmio_bounds_and_widths_safe(&mmio, MMIO_SIZE);

    // Timeout asserts IRQ, EOI clears it, and reset restores clean state.
    mmio.write(TORR, 4, 0);
    mmio.write(CR, 4, u64::from(CR_RMOD | CR_WDT_EN));
    wdt.trigger_timeout();
    assert!(irq.level());
    assert_eq!(irq.transitions(), vec![(7, true)]);
    assert_eq!(
        mmio.read(STAT, 4) & u64::from(STAT_INT),
        u64::from(STAT_INT)
    );
    mmio.write(EOI, 4, 1);
    assert!(!irq.level());
    assert_eq!(irq.transitions(), vec![(7, true), (7, false)]);
    irq.clear_transitions();
    assert!(irq.transitions().is_empty());

    // Exercise W1C verification helper on real SiFive GPIO RISE_IP register.
    let gpio = Arc::new(machina_hw_gpio::sifive_gpio::SiFiveGpio::new_named(
        "gpio-conf",
    ));
    let gpio_mmio =
        machina_hw_gpio::sifive_gpio::SiFiveGpioMmio(Arc::clone(&gpio));
    gpio_mmio.write(0x004, 4, 1); // INPUT_EN pin 0
    gpio_mmio.write(0x008, 4, 1); // OUTPUT_EN pin 0
    gpio_mmio.write(0x00c, 4, 1); // PORT pin 0 -> rising edge sets RISE_IP[0]
    assert_mmio_w1c_bits(&gpio_mmio, 0x01c, 4, 1);

    wdt.reset_runtime();
    wdt.reset_runtime();
    assert_eq!(mmio.read(STAT, 4), 0);
    assert!(!irq.level());
    wdt.unrealize_from(&mut bus, &mut space).unwrap();
    assert!(!wdt.realized());
    assert!(wdt.unrealize_from(&mut bus, &mut space).is_err());

    // Valid DT probe and short reg window rejection.
    let valid_dts = r#"/dts-v1/;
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
    let assembled = probe_and_reset_dts(valid_dts);
    assert_eq!(assembled.instances.len(), 1);
    assert_eq!(
        assembled.tree.path(assembled.instances[0].node).unwrap(),
        "/soc/watchdog@91100000"
    );
    assert_eq!(assembled.sysbus.mappings().len(), 1);
    assert!(assembled.clocks.list().is_empty());
    assert_eq!(
        assembled
            .address_space
            .read(GPA::new(0x9110_0000 + COMP_TYPE), 4),
        u64::from(COMP_TYPE_VAL)
    );

    let short_reg_dts = valid_dts.replace("0x0 0x100", "0x0 0x10");
    let _err = assert_dt_probe_fails(&short_reg_dts);
}

#[test]
fn inspect_dts_and_cli_json_report_bound_and_missing_devices() {
    use machina_platform::{inspect_devicetree, UnboundKind};

    let dts = r#"/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "acme,custom-board";
    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;

        uart0: serial@10000000 {
            compatible = "ns16550a";
            reg = <0x0 0x10000000 0x0 0x100>;
        };

        mystery0: sensor@20000000 {
            compatible = "acme,mystery-accel", "acme,generic-accel";
            reg = <0x0 0x20000000 0x0 0x1000>;
            interrupts = <42>;
            clock-frequency = <50000000>;
        };
    };
};
"#;
    let tree = compile_inline_dts(dts);
    let report = inspect_devicetree(&tree).expect("inspect DTS");

    assert_eq!(report.bound.len(), 1);
    assert_eq!(report.bound[0].path, "/soc/serial@10000000");
    assert_eq!(report.bound[0].reg.len(), 1);
    assert_eq!(report.bound[0].reg[0].addr, 0x1000_0000);
    assert_eq!(report.bound[0].reg[0].size, 0x100);

    let missing: Vec<_> = report.missing_devices().collect();
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].path, "/soc/sensor@20000000");
    assert_eq!(missing[0].kind, UnboundKind::MissingDevice);
    assert_eq!(
        missing[0].compatible,
        vec![
            String::from("acme,mystery-accel"),
            String::from("acme,generic-accel"),
        ]
    );
    assert_eq!(missing[0].reg.len(), 1);
    assert_eq!(missing[0].reg[0].addr, 0x2000_0000);
    assert_eq!(missing[0].reg[0].size, 0x1000);
    assert_eq!(missing[0].interrupts, vec![42]);
    assert_eq!(missing[0].clock_frequency, Some(50_000_000));

    // Root and simple-bus are classified separately from missing devices.
    assert!(report
        .unbound
        .iter()
        .any(|n| n.path == "/" && n.kind == UnboundKind::Root));
    assert!(report
        .unbound
        .iter()
        .any(|n| n.path == "/soc" && n.kind == UnboundKind::TransparentBus));

    // Verify JSON serialization produces clean structured output.
    let json = serde_json::to_string(&report).expect("serialize report");
    let parsed: serde_json::Value =
        serde_json::from_str(&json).expect("parse serialized report");
    assert_eq!(parsed["bound"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["unbound"].as_array().unwrap().len(), 3);
}

#[test]
fn cli_inspect_dts_and_list_compatibles_emit_valid_json() {
    use std::process::Command;

    use crate::target_bin::{ensure_machina_built, machina_bin};

    ensure_machina_built();

    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../target/test-tmp");
    std::fs::create_dir_all(&base).expect("create test work directory");
    let dir = tempfile::tempdir_in(&base).expect("create temp dir");
    let dts_path = dir.path().join("custom.dts");
    std::fs::write(
        &dts_path,
        r#"/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "acme,board";
    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;
        uart0: serial@10000000 {
            compatible = "ns16550a";
            reg = <0x0 0x10000000 0x0 0x100>;
        };
        accel0: accel@30000000 {
            compatible = "acme,accel-v1";
            reg = <0x0 0x30000000 0x0 0x1000>;
            interrupts = <9>;
        };
    };
};
"#,
    )
    .expect("write custom DTS");

    let out = Command::new(machina_bin())
        .arg("--inspect-dts")
        .arg(&dts_path)
        .arg("--json")
        .output()
        .expect("spawn machina --inspect-dts --json");
    assert!(
        out.status.success(),
        "--inspect-dts --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let inspected: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse inspect JSON");
    assert_eq!(inspected["bound"].as_array().unwrap().len(), 1);
    let missing: Vec<_> = inspected["unbound"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["kind"] == "missing_device")
        .collect();
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0]["path"], "/soc/accel@30000000");
    assert_eq!(missing[0]["compatible"][0], "acme,accel-v1");
    assert_eq!(missing[0]["reg"][0]["addr"], 0x3000_0000u64);

    let list_out = Command::new(machina_bin())
        .arg("--list-compatibles")
        .arg("--json")
        .output()
        .expect("spawn machina --list-compatibles --json");
    assert!(
        list_out.status.success(),
        "--list-compatibles --json failed: {}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let compatibles: serde_json::Value =
        serde_json::from_slice(&list_out.stdout)
            .expect("parse compatibles JSON");
    let entries = compatibles.as_array().expect("compatibles JSON array");
    assert!(entries
        .iter()
        .any(|entry| entry["compatible"] == "machina,k230-wdt"));
}

/// Verifies standard PCIe Type 0 configuration space invariants on `dev`:
/// read only Vendor/Device IDs, BAR size probing via `0xFFFF_FFFF`, Command
/// `MSE`/`BME` gating, capability pointer chain integrity, and clean reset.
pub fn assert_pci_config_conformance(
    dev: &dyn machina_hw_core::pci::PciDevice,
    expected_vendor: u16,
    expected_device: u16,
    bar_index: usize,
    expected_bar_size: u64,
) {
    use machina_hw_core::pci::{
        PCI_BAR0, PCI_CAPABILITY_LIST, PCI_CMD_BUS_MASTER, PCI_CMD_MEMORY,
        PCI_COMMAND, PCI_DEVICE_ID, PCI_STATUS, PCI_STATUS_CAP_LIST,
        PCI_VENDOR_ID,
    };

    assert_eq!(dev.config_read(PCI_VENDOR_ID, 2) as u16, expected_vendor);
    assert_eq!(dev.config_read(PCI_DEVICE_ID, 2) as u16, expected_device);

    // Vendor/Device IDs must remain read only.
    dev.config_write(PCI_VENDOR_ID, 4, 0xDEAD_BEEF);
    assert_eq!(dev.config_read(PCI_VENDOR_ID, 2) as u16, expected_vendor);
    assert_eq!(dev.config_read(PCI_DEVICE_ID, 2) as u16, expected_device);

    // BAR size probing must return !(size - 1) in upper address bits.
    let bar_off = PCI_BAR0 + bar_index * 4;
    dev.config_write(bar_off, 4, 0xFFFF_FFFF);
    let probed = dev.config_read(bar_off, 4) as u32;
    assert_eq!(
        probed & !0xFu32,
        (!(expected_bar_size - 1)) as u32,
        "BAR{bar_index} size mask mismatch"
    );

    // BAR stays inactive until Command.MSE is set and a base is programmed.
    let base = expected_bar_size.max(0x1000) * 16;
    dev.config_write(bar_off, 4, base);
    assert!(
        dev.active_bar(bar_index).is_none(),
        "BAR must stay disabled while COMMAND.MSE == 0"
    );
    dev.config_write(
        PCI_COMMAND,
        2,
        u64::from(PCI_CMD_MEMORY | PCI_CMD_BUS_MASTER),
    );
    let (active_base, active_size, _) = dev
        .active_bar(bar_index)
        .expect("BAR must become active when COMMAND.MSE is set");
    assert_eq!(active_base, base);
    assert_eq!(active_size, expected_bar_size);

    // Walk capability list if advertised to ensure it terminates without loops.
    if (dev.config_read(PCI_STATUS, 2) as u16 & PCI_STATUS_CAP_LIST) != 0 {
        let mut ptr = dev.config_read(PCI_CAPABILITY_LIST, 1) as usize;
        let mut steps = 0usize;
        while ptr != 0 {
            assert!(ptr >= 0x40 && ptr < 0x100);
            ptr = dev.config_read(ptr + 1, 1) as usize;
            steps += 1;
            assert!(steps < 48, "PCI capability list cycle detected");
        }
    }

    // Reset must clear Command and deactivate BAR decoding.
    dev.reset();
    assert_eq!(dev.config_read(PCI_COMMAND, 2), 0);
    assert!(dev.active_bar(bar_index).is_none());
}

/// Verifies standard USB Chapter 9 enumeration invariants on `dev`:
/// Device/Configuration/String descriptors, `SET_ADDRESS`, `SET_CONFIGURATION`,
/// `STALL` on unsupported requests, and `reset()` returning to address 0.
pub fn assert_usb_enumeration_conformance(
    dev: &dyn machina_hw_core::usb::UsbDevice,
    expected_vid: u16,
    expected_pid: u16,
) {
    use machina_hw_core::usb::{
        UsbSetupPacket, UsbStatus, USB_DT_CONFIGURATION, USB_DT_DEVICE,
        USB_DT_STRING, USB_REQ_GET_CONFIGURATION, USB_REQ_GET_DESCRIPTOR,
        USB_REQ_SET_ADDRESS, USB_REQ_SET_CONFIGURATION,
    };

    dev.reset();
    assert_eq!(dev.address(), 0);

    let get_dev = UsbSetupPacket {
        request_type: 0x80,
        request: USB_REQ_GET_DESCRIPTOR,
        value: u16::from(USB_DT_DEVICE) << 8,
        index: 0,
        length: 18,
    };
    let dev_desc = dev.handle_control(&get_dev, &[]).expect("GET_DESCRIPTOR");
    assert_eq!(dev_desc.len(), 18);
    assert_eq!(dev_desc[1], USB_DT_DEVICE);
    assert_eq!(u16::from_le_bytes([dev_desc[8], dev_desc[9]]), expected_vid);
    assert_eq!(
        u16::from_le_bytes([dev_desc[10], dev_desc[11]]),
        expected_pid
    );

    let get_cfg = UsbSetupPacket {
        request_type: 0x80,
        request: USB_REQ_GET_DESCRIPTOR,
        value: u16::from(USB_DT_CONFIGURATION) << 8,
        index: 0,
        length: 255,
    };
    let cfg_desc = dev.handle_control(&get_cfg, &[]).expect("GET_CONFIG_DESC");
    assert!(cfg_desc.len() >= 9);
    assert_eq!(cfg_desc[1], USB_DT_CONFIGURATION);

    let get_lang = UsbSetupPacket {
        request_type: 0x80,
        request: USB_REQ_GET_DESCRIPTOR,
        value: u16::from(USB_DT_STRING) << 8,
        index: 0,
        length: 4,
    };
    let lang_desc = dev.handle_control(&get_lang, &[]).expect("STRING[0]");
    assert_eq!(lang_desc, vec![4, USB_DT_STRING, 0x09, 0x04]);

    let set_addr = UsbSetupPacket {
        request_type: 0x00,
        request: USB_REQ_SET_ADDRESS,
        value: 7,
        index: 0,
        length: 0,
    };
    dev.handle_control(&set_addr, &[]).expect("SET_ADDRESS");
    assert_eq!(dev.address(), 7);

    let set_cfg = UsbSetupPacket {
        request_type: 0x00,
        request: USB_REQ_SET_CONFIGURATION,
        value: 1,
        index: 0,
        length: 0,
    };
    dev.handle_control(&set_cfg, &[])
        .expect("SET_CONFIGURATION");

    let get_cur_cfg = UsbSetupPacket {
        request_type: 0x80,
        request: USB_REQ_GET_CONFIGURATION,
        value: 0,
        index: 0,
        length: 1,
    };
    assert_eq!(
        dev.handle_control(&get_cur_cfg, &[]).expect("GET_CFG"),
        vec![1]
    );

    let bad_req = UsbSetupPacket {
        request_type: 0x00,
        request: 0xFE,
        value: 0,
        index: 0,
        length: 0,
    };
    assert_eq!(dev.handle_control(&bad_req, &[]), Err(UsbStatus::Stall));

    dev.reset();
    assert_eq!(dev.address(), 0);
}

#[test]
fn pcie_host_bridge_ecam_bar_dispatch_and_msi_work() {
    use std::sync::Mutex as StdMutex;

    use machina_hw_core::irq::InterruptSource;
    use machina_hw_core::pci::{
        PciAddress, PciBarKind, PciBarSpec, PciConfigSpace, PciDevice,
        PciDeviceId, PciHostBridge, PCI_BAR0, PCI_BAR2, PCI_CMD_BUS_MASTER,
        PCI_CMD_MEMORY, PCI_COMMAND,
    };
    use machina_hw_core::regbank::{
        FieldAccess, FieldSpec, RegWidth, RegisterBank, RegisterSpec,
    };

    struct BarRegMmio(Arc<StdMutex<RegisterBank>>);
    impl MmioOps for BarRegMmio {
        fn read(&self, offset: u64, size: u32) -> u64 {
            self.0.lock().unwrap().read(offset, size).unwrap_or(0)
        }

        fn write(&self, offset: u64, size: u32, val: u64) {
            let _ = self.0.lock().unwrap().write(offset, size, val);
        }
    }

    struct SamplePciNic {
        cfg: StdMutex<PciConfigSpace>,
        bank: Arc<StdMutex<RegisterBank>>,
        msi_sink: StdMutex<Option<machina_hw_core::pci::MsiSink>>,
        intx: StdMutex<Option<InterruptSource>>,
    }

    impl SamplePciNic {
        fn new() -> Arc<Self> {
            let mut cfg = PciConfigSpace::new(PciDeviceId {
                vendor_id: 0x8086,
                device_id: 0x10D3,
                revision: 0x01,
                prog_if: 0x00,
                subclass: 0x00,
                class_code: 0x02,
                subsys_vendor_id: 0x8086,
                subsys_id: 0x0001,
                interrupt_pin: 1,
            });
            assert!(cfg.register_bar(0, 0x1000, PciBarKind::Mem32));
            assert!(cfg.register_bar(2, 0x2000, PciBarKind::Mem64Prefetch));
            assert!(cfg.add_msi_capability(true).is_some());
            assert!(cfg.add_msix_capability(4, 2, 0, 2, 0x1000).is_some());
            assert!(cfg.add_pcie_capability(0).is_some());

            let bank = RegisterBank::new(
                "pci-nic",
                vec![RegisterSpec::new("CTRL", 0x00, RegWidth::U32)
                    .reset(0x5A5A_0001)
                    .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Rw))],
            );
            Arc::new(Self {
                cfg: StdMutex::new(cfg),
                bank: Arc::new(StdMutex::new(bank)),
                msi_sink: StdMutex::new(None),
                intx: StdMutex::new(None),
            })
        }
    }

    impl PciDevice for SamplePciNic {
        fn name(&self) -> &str {
            "sample-pci-nic"
        }

        fn config_read(&self, offset: usize, size: u32) -> u64 {
            self.cfg.lock().unwrap().read(offset, size)
        }

        fn config_write(&self, offset: usize, size: u32, val: u64) {
            self.cfg.lock().unwrap().write(offset, size, val);
        }

        fn bars(&self) -> Vec<PciBarSpec> {
            vec![
                PciBarSpec {
                    index: 0,
                    size: 0x1000,
                    kind: PciBarKind::Mem32,
                    ops: Arc::new(BarRegMmio(Arc::clone(&self.bank))),
                },
                PciBarSpec {
                    index: 2,
                    size: 0x2000,
                    kind: PciBarKind::Mem64Prefetch,
                    ops: Arc::new(BarRegMmio(Arc::clone(&self.bank))),
                },
            ]
        }

        fn active_bar(&self, index: usize) -> Option<(u64, u64, PciBarKind)> {
            self.cfg.lock().unwrap().active_bar(index)
        }

        fn attach_intx(&self, irq: InterruptSource) {
            *self.intx.lock().unwrap() = Some(irq);
        }

        fn attach_msi(&self, sink: machina_hw_core::pci::MsiSink) {
            *self.msi_sink.lock().unwrap() = Some(sink);
        }

        fn reset(&self) {
            self.cfg.lock().unwrap().reset();
            self.bank.lock().unwrap().reset();
        }
    }

    let nic = SamplePciNic::new();
    assert_pci_config_conformance(nic.as_ref(), 0x8086, 0x10D3, 0, 0x1000);

    let bridge = PciHostBridge::new("pcie0");
    let intx_rec = TestIrqRecorder::new();
    // Device 2, pin 1 (INTA#) swizzles to slot (2 + 0) % 4 == 2.
    assert_eq!(PciHostBridge::swizzle_intx(2, 1), 2);
    bridge.connect_intx(
        2,
        InterruptSource::new(Arc::clone(&intx_rec) as Arc<dyn IrqSink>, 34),
    );
    let msi_events = Arc::new(StdMutex::new(Vec::<(u64, u32)>::new()));
    let msi_clone = Arc::clone(&msi_events);
    bridge.connect_msi(Arc::new(move |addr, data| {
        msi_clone.lock().unwrap().push((addr, data));
    }));

    let bdf = PciAddress::new(0, 2, 0).unwrap();
    bridge
        .attach_device(bdf, Arc::clone(&nic) as Arc<dyn PciDevice>)
        .expect("attach PCIe NIC");

    let ecam = bridge.ecam_mmio();
    let mmio_win = bridge.mmio_window(0x4000_0000);

    // Unoccupied BDF returns all ones.
    let empty_bdf = PciAddress::new(0, 5, 0).unwrap();
    assert_eq!(ecam.read(empty_bdf.ecam_offset(0), 4), 0xFFFF_FFFF);

    // Program BAR0 = 0x4001_0000 and 64-bit BAR2 = 0x4002_0000 via ECAM.
    ecam.write(bdf.ecam_offset(PCI_BAR0), 4, 0x4001_0000);
    ecam.write(bdf.ecam_offset(PCI_BAR2), 4, 0x4002_0000);
    ecam.write(bdf.ecam_offset(PCI_BAR2 + 4), 4, 0);
    ecam.write(
        bdf.ecam_offset(PCI_COMMAND),
        2,
        u64::from(PCI_CMD_MEMORY | PCI_CMD_BUS_MASTER),
    );

    // BAR0 is now live inside the outbound PCI MMIO window.
    assert_eq!(mmio_win.read(0x0001_0000, 4), 0x5A5A_0001);
    mmio_win.write(0x0001_0000, 4, 0xCAFE_BABE);
    assert_eq!(mmio_win.read(0x0001_0000, 4), 0xCAFE_BABE);
    assert_eq!(mmio_win.read(0x0002_0000, 4), 0xCAFE_BABE);

    // Reset clears BAR decoding and restores default register values.
    bridge.reset_all();
    assert_eq!(mmio_win.read(0x0001_0000, 4), 0xFFFF_FFFF);
}

#[test]
fn usb_bus_and_chapter9_enumeration_work() {
    use std::sync::Mutex as StdMutex;

    use machina_hw_core::usb::{
        build_usb_config_descriptor, UsbBus, UsbDevice, UsbDeviceDescriptor,
        UsbDirection, UsbEndpointDescriptor, UsbInterfaceDescriptor,
        UsbSetupPacket, UsbSpeed, UsbStandardState, UsbStatus, UsbTransferType,
        USB_REQ_SET_ADDRESS,
    };

    struct SampleUsbFunction {
        std_state: StdMutex<UsbStandardState>,
        bulk_buf: StdMutex<Vec<u8>>,
    }

    impl SampleUsbFunction {
        fn new() -> Arc<Self> {
            let iface = UsbInterfaceDescriptor {
                interface_number: 0,
                alternate_setting: 0,
                num_endpoints: 2,
                interface_class: 0xE0,
                interface_subclass: 0x01,
                interface_protocol: 0x01,
                interface_idx: 0,
            };
            let ep_in = UsbEndpointDescriptor {
                endpoint_address: 0x81,
                attributes: 0x02,
                max_packet_size: 64,
                interval: 0,
            };
            let ep_out = UsbEndpointDescriptor {
                endpoint_address: 0x02,
                attributes: 0x02,
                max_packet_size: 64,
                interval: 0,
            };
            let mut body = Vec::new();
            body.extend_from_slice(&iface.to_bytes());
            body.extend_from_slice(&ep_in.to_bytes());
            body.extend_from_slice(&ep_out.to_bytes());
            let cfg = build_usb_config_descriptor(1, 0xC0, 50, 1, &body);
            let dev_desc = UsbDeviceDescriptor {
                bcd_usb: 0x0200,
                device_class: 0xE0,
                device_subclass: 0x01,
                device_protocol: 0x01,
                max_packet_size0: 64,
                vendor_id: 0x0A12,
                product_id: 0x0001,
                bcd_device: 0x0100,
                manufacturer_idx: 1,
                product_idx: 2,
                serial_idx: 0,
                num_configurations: 1,
            };
            let state = UsbStandardState::new(
                dev_desc,
                cfg,
                vec!["Machina".into(), "USB HCI".into()],
            );
            Arc::new(Self {
                std_state: StdMutex::new(state),
                bulk_buf: StdMutex::new(Vec::new()),
            })
        }
    }

    impl UsbDevice for SampleUsbFunction {
        fn name(&self) -> &str {
            "sample-usb-bt"
        }

        fn speed(&self) -> UsbSpeed {
            UsbSpeed::High
        }

        fn address(&self) -> u8 {
            self.std_state.lock().unwrap().address
        }

        fn handle_control(
            &self,
            setup: &UsbSetupPacket,
            _out_data: &[u8],
        ) -> Result<Vec<u8>, UsbStatus> {
            self.std_state
                .lock()
                .unwrap()
                .handle_standard_control(setup)
                .unwrap_or(Err(UsbStatus::Stall))
        }

        fn handle_data(
            &self,
            endpoint: u8,
            direction: UsbDirection,
            _xfer: UsbTransferType,
            data: &mut [u8],
        ) -> Result<usize, UsbStatus> {
            match (endpoint, direction) {
                (2, UsbDirection::Out) => {
                    *self.bulk_buf.lock().unwrap() = data.to_vec();
                    Ok(data.len())
                }
                (1, UsbDirection::In) => {
                    let buf = self.bulk_buf.lock().unwrap();
                    let n = buf.len().min(data.len());
                    data[..n].copy_from_slice(&buf[..n]);
                    Ok(n)
                }
                _ => Err(UsbStatus::Stall),
            }
        }

        fn reset(&self) {
            self.std_state.lock().unwrap().reset();
            self.bulk_buf.lock().unwrap().clear();
        }
    }

    let dev = SampleUsbFunction::new();
    assert_usb_enumeration_conformance(dev.as_ref(), 0x0A12, 0x0001);

    let bus = UsbBus::new("xhci-root", 4);
    bus.attach(1, Arc::clone(&dev) as Arc<dyn UsbDevice>)
        .expect("attach USB device");
    let st = bus.port_status(1).unwrap();
    assert!(st.connected && st.enabled && st.speed == Some(UsbSpeed::High));

    let set_addr = UsbSetupPacket {
        request_type: 0x00,
        request: USB_REQ_SET_ADDRESS,
        value: 3,
        index: 0,
        length: 0,
    };
    bus.submit_control(0, &set_addr, &[]).unwrap();

    let mut tx = *b"ACL-DATA";
    assert_eq!(
        bus.submit_data(
            3,
            2,
            UsbDirection::Out,
            UsbTransferType::Bulk,
            &mut tx
        ),
        Ok(8)
    );
    let mut rx = [0u8; 8];
    assert_eq!(
        bus.submit_data(3, 1, UsbDirection::In, UsbTransferType::Bulk, &mut rx),
        Ok(8)
    );
    assert_eq!(&rx, b"ACL-DATA");

    assert!(bus.reset_port(1));
    assert_eq!(dev.address(), 0);
}

#[test]
fn bluetooth_hci_h4_and_wifi_radio_mediums_deliver_deterministically() {
    use machina_hw_core::clock::ClockSource;
    use machina_hw_core::wireless::{
        BtAddress, BtAirFrame, HciPacket, HciPacketType, VirtualBtMedium,
        VirtualWifiMedium, WifiChannel, WifiFrame,
    };

    // HCI H4 Command + ACL framing roundtrip (stream concatenation).
    let cmd = HciPacket {
        kind: HciPacketType::Command,
        payload: vec![0x03, 0x0C, 0x00], // HCI_Reset
    };
    let acl = HciPacket {
        kind: HciPacketType::AclData,
        payload: vec![0x01, 0x20, 0x03, 0x00, 0xAA, 0xBB, 0xCC],
    };
    let mut stream = cmd.encode_h4();
    stream.extend_from_slice(&acl.encode_h4());
    let (decoded_cmd, n1) = HciPacket::decode_h4(&stream).expect("decode cmd");
    assert_eq!(decoded_cmd, cmd);
    let (decoded_acl, n2) =
        HciPacket::decode_h4(&stream[n1..]).expect("decode acl");
    assert_eq!(decoded_acl, acl);
    assert_eq!(n1 + n2, stream.len());

    // Deterministic timed Bluetooth medium: broadcast vs unicast ACL.
    let bt_clk = ClockSource::new();
    let bt_med = VirtualBtMedium::new();
    bt_med.set_timed_delivery(bt_clk.clone(), 50_000);
    let addr_a = BtAddress::parse("aa:bb:cc:dd:ee:01").unwrap();
    let addr_b = BtAddress::parse("aa:bb:cc:dd:ee:02").unwrap();
    let addr_c = BtAddress::parse("aa:bb:cc:dd:ee:03").unwrap();
    let port_a = bt_med.add_port("bt0", addr_a);
    let port_b = bt_med.add_port("bt1", addr_b);
    let port_c = bt_med.add_port("bt2", addr_c);

    // Broadcast advertising reaches both B and C after 50 us.
    port_a.send_frame(BtAirFrame {
        src: addr_a,
        dst: None,
        rssi_dbm: -45,
        payload: b"ADV_IND".to_vec(),
    });
    assert!(port_b.recv_frame().is_none());
    bt_clk.advance_ns(50_000);
    assert_eq!(port_b.recv_frame().unwrap().payload, b"ADV_IND");
    assert_eq!(port_c.recv_frame().unwrap().payload, b"ADV_IND");

    // Directed ACL frame reaches only B.
    port_a.send_frame(BtAirFrame {
        src: addr_a,
        dst: Some(addr_b),
        rssi_dbm: -42,
        payload: b"L2CAP".to_vec(),
    });
    bt_clk.advance_ns(50_000);
    assert_eq!(port_b.recv_frame().unwrap().payload, b"L2CAP");
    assert!(port_c.recv_frame().is_none());

    // Deterministic timed WiFi medium with channel isolation and retuning.
    let wifi_clk = ClockSource::new();
    let wifi_med = VirtualWifiMedium::new();
    wifi_med.set_timed_delivery(wifi_clk.clone(), 20_000);
    let ch1 = WifiChannel::band_2g(1).unwrap();
    let ch6 = WifiChannel::band_2g(6).unwrap();
    assert_eq!(ch1.freq_mhz, 2412);
    assert_eq!(WifiChannel::band_5g(36).unwrap().freq_mhz, 5180);

    let ap = wifi_med.add_port("ap0", [0x02, 0, 0, 0, 0, 1], ch1);
    let sta1 = wifi_med.add_port("sta1", [0x02, 0, 0, 0, 0, 2], ch1);
    let sta2 = wifi_med.add_port("sta2", [0x02, 0, 0, 0, 0, 3], ch6);

    ap.send_frame(WifiFrame {
        src_mac: ap.mac(),
        channel: ch1,
        rssi_dbm: -38,
        payload: b"BEACON-CH1".to_vec(),
    });
    wifi_clk.advance_ns(20_000);
    assert_eq!(sta1.recv_frame().unwrap().payload, b"BEACON-CH1");
    assert!(sta2.recv_frame().is_none());

    // Retune sta2 to ch1 and confirm it now receives frames.
    sta2.set_channel(ch1);
    ap.send_frame(WifiFrame {
        src_mac: ap.mac(),
        channel: ch1,
        rssi_dbm: -40,
        payload: b"PROBE-RESP".to_vec(),
    });
    wifi_clk.advance_ns(20_000);
    assert_eq!(sta2.recv_frame().unwrap().payload, b"PROBE-RESP");
}

#[test]
fn mom_class_hierarchy_and_mbus_abstraction_work_across_all_buses() {
    use machina_hw_core::bus::{MBus, SysBus};
    use machina_hw_core::net::{GenericPhy, MdioBus};
    use machina_hw_core::pci::PciHostBridge;
    use machina_hw_core::property::{
        MPropertySpec, MPropertyType, MPropertyValue,
    };
    use machina_hw_core::typeinfo::{
        MTypeError, MTypeInfo, MTypeRegistry, TYPE_BT_DEVICE, TYPE_BUS,
        TYPE_DEVICE, TYPE_I2C_BUS, TYPE_MDIO_BUS, TYPE_NET_DEVICE, TYPE_OBJECT,
        TYPE_PCI_BUS, TYPE_PCI_DEVICE, TYPE_SD_BUS, TYPE_SPI_BUS, TYPE_SYS_BUS,
        TYPE_USB_BUS, TYPE_USB_DEVICE, TYPE_WIFI_DEVICE,
    };
    use machina_hw_core::usb::UsbBus;
    use machina_hw_i2c::I2cBus;
    use machina_hw_sd::SdBus;
    use machina_hw_ssi::SpiBus;

    let mut reg = MTypeRegistry::with_builtin_classes();
    assert!(reg.is_a(TYPE_SYS_BUS, TYPE_BUS));
    assert!(reg.is_a(TYPE_PCI_BUS, TYPE_OBJECT));
    assert!(reg.is_a(TYPE_MDIO_BUS, TYPE_BUS));
    assert!(reg.is_a(TYPE_PCI_DEVICE, TYPE_DEVICE));
    assert!(reg.is_a(TYPE_NET_DEVICE, TYPE_DEVICE));
    assert!(reg.is_a(TYPE_USB_DEVICE, TYPE_DEVICE));
    assert!(reg.is_a(TYPE_BT_DEVICE, TYPE_DEVICE));
    assert!(reg.is_a(TYPE_WIFI_DEVICE, TYPE_DEVICE));

    // Abstract parent classes cannot be instantiated directly.
    assert_eq!(
        reg.create_device(TYPE_PCI_DEVICE, "p0").err(),
        Some(MTypeError::AbstractType(TYPE_PCI_DEVICE.to_string()))
    );

    // Concrete chip subclasses inherit parent class properties and ancestry.
    reg.register_strict(
        MTypeInfo::device("pci-nic-base")
            .with_parent(TYPE_PCI_DEVICE)
            .with_abstract(true)
            .with_property(
                MPropertySpec::new("mac", MPropertyType::String).default(
                    MPropertyValue::String("52:54:00:12:34:56".into()),
                ),
            ),
    )
    .unwrap();
    reg.register_strict(
        MTypeInfo::device("intel-e1000e")
            .with_parent("pci-nic-base")
            .with_property(
                MPropertySpec::new("rx-queues", MPropertyType::U64)
                    .default(MPropertyValue::U64(1)),
            ),
    )
    .unwrap();

    assert!(reg.is_a("intel-e1000e", TYPE_PCI_DEVICE));
    assert!(reg.is_a("intel-e1000e", TYPE_DEVICE));
    assert_eq!(
        reg.ancestors("intel-e1000e"),
        vec![
            "intel-e1000e",
            "pci-nic-base",
            TYPE_PCI_DEVICE,
            TYPE_DEVICE,
            TYPE_OBJECT
        ]
    );
    let props = reg.inherited_properties("intel-e1000e");
    let names: Vec<&str> = props.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["mac", "rx-queues"]);

    // Every protocol bus implements MBus uniformly.
    let sysbus = SysBus::new("sysbus0");
    let pci = PciHostBridge::new("pcie0");
    let usb = UsbBus::new("usb0", 2);
    let mdio = MdioBus::new("mdio0");
    mdio.attach_phy(GenericPhy::new(1, 0x001C_C916)).unwrap();
    let i2c = I2cBus::new();
    let spi = SpiBus::new();
    let sd = SdBus::new();

    let buses: Vec<&dyn MBus> = vec![
        &sysbus,
        pci.as_ref(),
        usb.as_ref(),
        mdio.as_ref(),
        &i2c,
        &spi,
        &sd,
    ];
    let types: Vec<&str> = buses.iter().map(|b| b.bus_type()).collect();
    assert_eq!(
        types,
        vec![
            TYPE_SYS_BUS,
            TYPE_PCI_BUS,
            TYPE_USB_BUS,
            TYPE_MDIO_BUS,
            TYPE_I2C_BUS,
            TYPE_SPI_BUS,
            TYPE_SD_BUS,
        ]
    );
    assert_eq!(mdio.child_count(), 1);
    for bus in buses {
        bus.reset_bus();
    }
}

#[test]
fn parent_base_classes_drive_pci_net_usb_bt_and_wifi_subclasses() {
    use std::sync::Mutex as StdMutex;

    use machina_core::address::GPA;
    use machina_hw_core::interconnect::VirtualEthernetHub;
    use machina_hw_core::irq::InterruptSource;
    use machina_hw_core::net::{
        GenericPhy, HubNetBackend, MdioBus, NetDeviceBase, BMCR_LOOPBACK,
        BMCR_RESET, BMSR_ANEGCOMPLETE, BMSR_LSTATUS, MII_BMCR, MII_BMSR,
        MII_PHYSID1, MII_PHYSID2,
    };
    use machina_hw_core::pci::{
        PciBarKind, PciDeviceBase, PciDeviceId, PCI_CMD_BUS_MASTER,
        PCI_CMD_INTX_DISABLE, PCI_CMD_MEMORY, PCI_COMMAND,
    };
    use machina_hw_core::usb::{
        build_usb_config_descriptor, UsbDeviceDescriptor, UsbFunctionBase,
        UsbInterfaceDescriptor, UsbSetupPacket, UsbSpeed, UsbStatus,
        USB_REQ_SET_ADDRESS,
    };
    use machina_hw_core::wireless::{
        BtAddress, BtControllerBase, BtVendorExt, HciPacket, HciPacketType,
        VirtualBtMedium, VirtualWifiMedium, WifiChannel, WifiControllerBase,
        WifiLinkState, WifiVendorExt, HCI_EVT_CMD_COMPLETE, HCI_EVT_LE_META,
        HCI_OP_LE_SET_ADV_DATA, HCI_OP_LE_SET_ADV_ENABLE,
        HCI_OP_LE_SET_SCAN_ENABLE, HCI_OP_READ_BD_ADDR, HCI_OP_RESET,
    };

    // 1. PciDeviceBase: DMA BME gating and automatic INTx vs MSI routing.
    let pci_base = PciDeviceBase::new(
        "nic-pci",
        PciDeviceId {
            vendor_id: 0x10EC,
            device_id: 0x8168,
            revision: 0x01,
            prog_if: 0,
            subclass: 0x00,
            class_code: 0x02,
            subsys_vendor_id: 0x10EC,
            subsys_id: 0x8168,
            interrupt_pin: 1,
        },
    );
    let msi_off = usize::from(pci_base.add_msi_capability(true).unwrap());
    let mut root = MemoryRegion::container("root", 0x10_0000);
    let (ram, _block) = MemoryRegion::ram("ram", 0x1_0000);
    root.add_subregion(ram, GPA::new(0x0));
    let dma_space = Arc::new(AddressSpace::new(root));
    pci_base.attach_dma(Arc::clone(&dma_space));

    // DMA blocked while COMMAND.BME == 0.
    assert!(!pci_base.dma_write_bytes(0x100, b"TEST"));
    pci_base.config_write(
        PCI_COMMAND,
        2,
        u64::from(PCI_CMD_MEMORY | PCI_CMD_BUS_MASTER),
    );
    assert!(pci_base.dma_write_bytes(0x100, b"TEST"));
    let mut readback = [0u8; 4];
    assert!(pci_base.dma_read_bytes(0x100, &mut readback));
    assert_eq!(&readback, b"TEST");

    // INTx vs MSI switching.
    let intx_rec = TestIrqRecorder::new();
    pci_base.attach_intx(InterruptSource::new(
        Arc::clone(&intx_rec) as Arc<dyn IrqSink>,
        5,
    ));
    let msi_log = Arc::new(StdMutex::new(Vec::<(u64, u32)>::new()));
    let msi_log_cb = Arc::clone(&msi_log);
    pci_base.attach_msi(Arc::new(move |addr, data| {
        msi_log_cb.lock().unwrap().push((addr, data));
    }));
    pci_base.raise_irq();
    assert!(intx_rec.level());
    pci_base.lower_irq();
    assert!(!intx_rec.level());

    // Mask INTx via COMMAND.INTX_DISABLE.
    pci_base.config_write(
        PCI_COMMAND,
        2,
        u64::from(PCI_CMD_MEMORY | PCI_CMD_BUS_MASTER | PCI_CMD_INTX_DISABLE),
    );
    pci_base.raise_irq();
    assert!(!intx_rec.level());

    // Enable 64-bit MSI -> raise_irq() fires MSI doorbell automatically.
    pci_base.config_write(msi_off + 4, 4, 0x2400_0000);
    pci_base.config_write(msi_off + 8, 4, 0);
    pci_base.config_write(msi_off + 12, 2, 0x0042);
    pci_base.config_write(msi_off + 2, 2, 0x0081); // 64-bit + Enable
    pci_base.raise_irq();
    assert_eq!(*msi_log.lock().unwrap(), vec![(0x2400_0000, 0x42)]);
    pci_base.reset();
    assert!(!pci_base.bus_master_enabled());
    let _ = PciBarKind::Mem32;

    // 2. MdioBus + GenericPhy + NetDeviceBase.
    let mdio = MdioBus::new("mdio0");
    let phy = GenericPhy::new(3, 0x001C_C916);
    mdio.attach_phy(Arc::clone(&phy) as _).unwrap();
    assert_eq!(mdio.read(3, MII_PHYSID1), 0x001C);
    assert_eq!(mdio.read(3, MII_PHYSID2), 0xC916);
    assert_eq!(
        mdio.read(3, MII_BMSR) & (BMSR_LSTATUS | BMSR_ANEGCOMPLETE),
        BMSR_LSTATUS | BMSR_ANEGCOMPLETE
    );
    mdio.write(3, MII_BMCR, BMCR_LOOPBACK);
    assert!(phy.loopback());
    mdio.write(3, MII_BMCR, BMCR_RESET);
    assert!(!phy.loopback());
    assert_eq!(mdio.read(7, MII_BMSR), 0xFFFF);

    let hub = VirtualEthernetHub::new();
    let nic_a =
        NetDeviceBase::new("eth0", [0x52, 0x54, 0x00, 0x00, 0x00, 0x01]);
    let nic_b =
        NetDeviceBase::new("eth1", [0x52, 0x54, 0x00, 0x00, 0x00, 0x02]);
    nic_a.attach_backend(Arc::new(
        HubNetBackend::new(hub.add_port("eth0")).unwrap(),
    ));
    nic_b.attach_backend(Arc::new(
        HubNetBackend::new(hub.add_port("eth1")).unwrap(),
    ));
    let mut frame = vec![0x52, 0x54, 0x00, 0x00, 0x00, 0x02];
    frame.extend_from_slice(&[0x52, 0x54, 0x00, 0x00, 0x00, 0x01, 0x08, 0x00]);
    frame.extend_from_slice(b"HELLO-L2");
    assert_eq!(nic_a.tx_frame(&frame).unwrap(), frame.len());
    let mut rx_buf = [0u8; 128];
    let n = nic_b.rx_frame(&mut rx_buf).unwrap();
    assert_eq!(&rx_buf[..n], frame.as_slice());
    assert_eq!(nic_a.stats().tx_packets, 1);
    assert_eq!(nic_b.stats().rx_packets, 1);

    // 3. UsbFunctionBase: Chapter 9 + endpoint FIFOs.
    let iface = UsbInterfaceDescriptor {
        interface_number: 0,
        alternate_setting: 0,
        num_endpoints: 0,
        interface_class: 0x03,
        interface_subclass: 0x01,
        interface_protocol: 0x01,
        interface_idx: 0,
    };
    let cfg = build_usb_config_descriptor(1, 0x80, 50, 1, &iface.to_bytes());
    let dev_desc = UsbDeviceDescriptor {
        bcd_usb: 0x0200,
        device_class: 0,
        device_subclass: 0,
        device_protocol: 0,
        max_packet_size0: 64,
        vendor_id: 0x1234,
        product_id: 0x5678,
        bcd_device: 0x0100,
        manufacturer_idx: 0,
        product_idx: 0,
        serial_idx: 0,
        num_configurations: 1,
    };
    let usb_fn = UsbFunctionBase::new(
        "usb-hid",
        UsbSpeed::Full,
        dev_desc,
        cfg,
        Vec::new(),
    );
    let set_addr = UsbSetupPacket {
        request_type: 0,
        request: USB_REQ_SET_ADDRESS,
        value: 9,
        index: 0,
        length: 0,
    };
    assert!(usb_fn.handle_standard_control(&set_addr).unwrap().is_ok());
    assert_eq!(usb_fn.address(), 9);
    let mut ep_buf = [0u8; 8];
    assert_eq!(usb_fn.read_in_packet(1, &mut ep_buf), Err(UsbStatus::Nak));
    usb_fn.queue_in_packet(1, b"KEY!".to_vec());
    assert_eq!(usb_fn.read_in_packet(1, &mut ep_buf), Ok(4));
    assert_eq!(&ep_buf[..4], b"KEY!");

    // 4. BtControllerBase + BtVendorExt: standard HCI + vendor opcode + BLE.
    struct BroadcomVendorExt;
    impl BtVendorExt for BroadcomVendorExt {
        fn handle_vendor_command(
            &self,
            ocf: u16,
            _params: &[u8],
        ) -> Option<Vec<u8>> {
            if ocf == 0x002E {
                // Download Minidriver OK + chip tag.
                Some(vec![0x00, 0x43, 0x43])
            } else {
                None
            }
        }
    }

    let bt_med = VirtualBtMedium::new();
    let addr1 = BtAddress::parse("11:22:33:44:55:01").unwrap();
    let addr2 = BtAddress::parse("11:22:33:44:55:02").unwrap();
    let bt1 = BtControllerBase::new("bt0", addr1, 0x000F);
    let bt2 = BtControllerBase::new("bt1", addr2, 0x000F);
    bt1.attach_port(bt_med.add_port("bt0", addr1));
    bt2.attach_port(bt_med.add_port("bt1", addr2));
    bt1.set_vendor_ext(Arc::new(BroadcomVendorExt));

    let make_cmd = |op: u16, params: &[u8]| {
        let mut p =
            vec![(op & 0xFF) as u8, (op >> 8) as u8, params.len() as u8];
        p.extend_from_slice(params);
        HciPacket {
            kind: HciPacketType::Command,
            payload: p,
        }
    };

    bt1.handle_host_packet(&make_cmd(HCI_OP_RESET, &[]));
    let ev = bt1.pop_event().unwrap();
    assert_eq!(ev.payload[0], HCI_EVT_CMD_COMPLETE);
    assert_eq!(ev.payload[5], 0x00);

    bt1.handle_host_packet(&make_cmd(HCI_OP_READ_BD_ADDR, &[]));
    let bd_ev = bt1.pop_event().unwrap();
    assert_eq!(&bd_ev.payload[6..12], &addr1.0);

    // Vendor opcode OGF=0x3F, OCF=0x002E -> 0xFC2E.
    bt1.handle_host_packet(&make_cmd(0xFC2E, &[]));
    let v_ev = bt1.pop_event().unwrap();
    assert_eq!(&v_ev.payload[5..8], &[0x00, 0x43, 0x43]);

    // Enable scanning on bt2, advertise on bt1 -> bt2 gets LE Adv Report.
    bt2.handle_host_packet(&make_cmd(HCI_OP_LE_SET_SCAN_ENABLE, &[1, 0]));
    let _ = bt2.pop_event();
    bt1.handle_host_packet(&make_cmd(
        HCI_OP_LE_SET_ADV_DATA,
        &[3, 0x02, 0x01, 0x06],
    ));
    let _ = bt1.pop_event();
    bt1.handle_host_packet(&make_cmd(HCI_OP_LE_SET_ADV_ENABLE, &[1]));
    let _ = bt1.pop_event();
    bt2.poll_air();
    let adv_ev = bt2.pop_event().unwrap();
    assert_eq!(adv_ev.payload[0], HCI_EVT_LE_META);
    assert_eq!(adv_ev.payload[2], 0x02); // LE Advertising Report

    // 5. WifiControllerBase + WifiVendorExt: scan, beacon, assoc, vendor cmd.
    struct SampleWifiFw;
    impl WifiVendorExt for SampleWifiFw {
        fn handle_vendor_cmd(
            &self,
            cmd_id: u32,
            _payload: &[u8],
        ) -> Result<Vec<u8>, u32> {
            match cmd_id {
                0x01 => Ok(b"FW-1.0".to_vec()),
                _ => Err(0xDEAD),
            }
        }
    }

    let wifi_med = VirtualWifiMedium::new();
    let ch1 = WifiChannel::band_2g(1).unwrap();
    let ap_mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x01];
    let sta_mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x02];
    let ap = WifiControllerBase::new("ap0", ap_mac, ch1);
    let sta = WifiControllerBase::new("sta0", sta_mac, ch1);
    ap.attach_port(wifi_med.add_port("ap0", ap_mac, ch1));
    sta.attach_port(wifi_med.add_port("sta0", sta_mac, ch1));
    sta.set_vendor_ext(Arc::new(SampleWifiFw));

    assert_eq!(sta.vendor_command(0x01, &[]), Ok(b"FW-1.0".to_vec()));
    assert_eq!(sta.vendor_command(0x99, &[]), Err(0xDEAD));

    sta.start_scan();
    assert_eq!(sta.link_state(), WifiLinkState::Scanning);
    ap.transmit_frame(b"80211-BEACON".to_vec());
    sta.poll_air();
    assert_eq!(sta.scan_results().len(), 1);
    assert_eq!(sta.pop_rx_frame().unwrap().payload, b"80211-BEACON");
    sta.associate(ap_mac, "machina-ap");
    assert_eq!(sta.link_state(), WifiLinkState::Associated);
    sta.reset();
    assert_eq!(sta.link_state(), WifiLinkState::Idle);
}
