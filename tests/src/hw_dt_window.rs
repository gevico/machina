//! Tests that drivers reject a `reg` window smaller than their registers.

use machina_core::address::GPA;
use machina_dt::{compile, DeviceTree, DtsInput};
use machina_hw_core::bus::SysBus;
use machina_hw_core::dt::{DriverRegistry, DtBuild, DtError, NoBackends};
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MemoryRegion;

const WINDOW_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/window.dts");

fn compile_window(defines: &[&str]) -> DeviceTree {
    let input = DtsInput {
        file: std::path::Path::new(WINDOW_DTS),
        fragments: &[],
        include_dirs: &[],
        defines,
    };
    let dtb = compile(&input).expect("compile window fixture");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn registry() -> DriverRegistry {
    let mut registry = DriverRegistry::new();
    registry
        .add(machina_hw_char::dt::dt_drivers())
        .expect("register char drivers");
    registry
        .add(machina_hw_intc::dt::dt_drivers())
        .expect("register intc drivers");
    registry
        .add(machina_hw_rtc::dt::dt_drivers())
        .expect("register rtc driver");
    registry
        .add(machina_hw_riscv::dt::dt_drivers())
        .expect("register riscv drivers");
    registry
        .add(machina_hw_firmware::dt::dt_drivers())
        .expect("register fw-cfg driver");
    registry
        .add(machina_hw_virtio::dt::dt_drivers())
        .expect("register virtio driver");
    registry
}

/// Probes the fixture built with `device` and a window of `size`.
fn probe(device: &str, size: u32, extra: &[&str]) -> Result<(), DtError> {
    let size_define = format!("SIZE={size:#x}");
    let mut defines = vec![device, size_define.as_str()];
    defines.extend_from_slice(extra);
    let tree = compile_window(&defines);
    let registry = registry();
    let mut sysbus = SysBus::new("sysbus0");
    DtBuild::probe_all(&tree, &registry, &mut sysbus, &NoBackends).map(|_| ())
}

/// A window one byte short of `min` must name the node and `reg`; a
/// window of exactly `min` must pass the check.
fn assert_window_floor(
    device: &str,
    extra: &[&str],
    node: &str,
    min: u32,
    ok_after: impl Fn(Result<(), DtError>),
) {
    match probe(device, min - 1, extra) {
        Err(DtError::InvalidProperty {
            node: found, prop, ..
        }) => {
            assert_eq!(found, node);
            assert_eq!(prop, "reg");
        }
        other => panic!("{device}: window {} accepted: {other:?}", min - 1),
    }
    ok_after(probe(device, min, extra));
}

fn assert_probes(result: Result<(), DtError>) {
    if let Err(err) = result {
        panic!("a window of the register block size must probe: {err}");
    }
}

/// Builds the fixture with a UART of the given shift and window and
/// hands the address space to `f`.
fn with_uart(shift: u32, size: u32, f: impl FnOnce(&AddressSpace)) {
    let defines = [
        "UART",
        &format!("SIZE={size:#x}"),
        &format!("SHIFT={shift}"),
    ];
    let tree = compile_window(&defines);
    let registry = registry();
    let mut sysbus = SysBus::new("sysbus0");
    let build = DtBuild::probe_all(&tree, &registry, &mut sysbus, &NoBackends)
        .expect("probe");
    build.connect_all(&mut sysbus).expect("connect");
    let root = MemoryRegion::container("root", 0x1_0000_0000);
    let mut aspace = AddressSpace::new(root);
    build
        .post_build_all(&mut sysbus, &mut aspace)
        .expect("post-build");
    f(&aspace);
}

#[test]
fn uart_registers_sit_one_stride_apart() {
    // With reg-shift = 2 register n lives at offset 4 * n; the scratch
    // register is number 7 and the line status register number 5.
    with_uart(2, 0x20, |aspace| {
        let base = 0x1000_1000;
        let scratch = GPA::new(base + 7 * 4);
        aspace.write(scratch, 1, 0x5a);
        assert_eq!(aspace.read(scratch, 1), 0x5a);
        // The transmitter is idle without a backend: THRE and TEMT.
        assert_eq!(aspace.read(GPA::new(base + 5 * 4), 1) & 0x60, 0x60);
        // Offset 7 is not a register of the shifted layout.
        assert_ne!(aspace.read(GPA::new(base + 7), 1), 0x5a);
    });
}

#[test]
fn uart_unsupported_register_shift_is_rejected() {
    let err = probe("UART", 0x100, &["SHIFT=8"]).expect_err("shift 8");
    assert!(matches!(&err, DtError::InvalidProperty { prop, .. }
        if prop == "reg-shift"));
    assert!(err.to_string().contains("/soc/serial@1000"));
}

#[test]
fn uart_window_covers_its_eight_registers() {
    assert_window_floor(
        "UART",
        &["SHIFT=0"],
        "/soc/serial@1000",
        8,
        assert_probes,
    );
}

#[test]
fn uart_window_grows_with_the_register_shift() {
    assert_window_floor(
        "UART",
        &["SHIFT=2"],
        "/soc/serial@1000",
        32,
        assert_probes,
    );
}

#[test]
fn plic_without_contexts_needs_the_pending_bits() {
    // 32 sources: one pending word after the priority block.
    assert_window_floor(
        "PLIC",
        &[],
        "/soc/interrupt-controller@1000",
        0x1004,
        assert_probes,
    );
}

#[test]
fn plic_window_reaches_the_last_context() {
    assert_window_floor(
        "PLIC_CONTEXT",
        &[],
        "/soc/interrupt-controller@1000",
        0x20_2000,
        assert_probes,
    );
}

#[test]
fn clint_window_reaches_mtime() {
    assert_window_floor("CLINT", &[], "/soc/clint@1000", 0xc000, assert_probes);
}

#[test]
fn rtc_window_covers_its_registers() {
    assert_window_floor("RTC", &[], "/soc/rtc@1000", 0x20, assert_probes);
}

#[test]
fn finisher_window_covers_its_register() {
    // At the floor the window passes and probe moves on to the power
    // handle, which the empty embedder does not have.
    assert_window_floor("FINISHER", &[], "/soc/test@1000", 4, |result| {
        assert!(matches!(result, Err(DtError::MissingBackend { .. })));
    });
}

#[test]
fn fw_cfg_window_covers_its_registers() {
    assert_window_floor("FW_CFG", &[], "/soc/fw_cfg@1000", 0x18, assert_probes);
}

#[test]
fn virtio_window_covers_the_transport_registers() {
    // At the floor the window passes and probe moves on to the drive,
    // which the empty embedder does not have.
    assert_window_floor("VIRTIO", &[], "/soc/virtio@1000", 0x100, |result| {
        assert!(matches!(result, Err(DtError::MissingBackend { .. })));
    });
}
