//! Tests for the devicetree drivers of the simple MMIO devices.

use std::sync::{Arc, Mutex};

use machina_core::address::GPA;
use machina_core::machine::NetdevOpts;
use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_hw_core::block::BlockBackend;
use machina_hw_core::bus::{SysBus, SysBusMapping};
use machina_hw_core::chardev::CharFrontend;
use machina_hw_core::dt::{
    DriverRegistry, DtBackends, DtBuild, DtError, NoBackends, PowerHandle,
    PowerRequest,
};
use machina_hw_firmware::keys;
use machina_hw_storage::MemBackend;
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MemoryRegion;

const SIMPLE_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/simple_devs.dts");

const FLASH_DRIVE_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/flash_drive.dts");

const PLIC_BASE: u64 = 0x1000_c000;
const PLIC_PENDING: u64 = 0x1000;
const RTC_BASE: u64 = 0x1000_1000;
const FINISHER_BASE: u64 = 0x1000_2000;
const FW_CFG_BASE: u64 = 0x1000_3000;
const FW_CFG_SELECTOR: u64 = 0x08;
const FLASH_BASE: u64 = 0x1400_0000;
const FLASH_SIZE: u64 = 0x40_0000;
const RTC_TIME_LOW: u64 = 0x00;
const RTC_TIME_HIGH: u64 = 0x04;
const RTC_ALARM_LOW: u64 = 0x08;
const RTC_ALARM_HIGH: u64 = 0x0c;
const RTC_IRQ_ENABLED: u64 = 0x10;

fn compile_fixture(source: &str) -> DeviceTree {
    let input = DtsInput {
        file: std::path::Path::new(source),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile simple fixture");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn registry() -> DriverRegistry {
    let mut registry = DriverRegistry::new();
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
        .add(machina_hw_storage::dt::dt_drivers())
        .expect("register flash driver");
    registry
}

/// Embedder that only records the power requests of the guest.
#[derive(Default)]
struct PowerLog {
    requests: Arc<Mutex<Vec<PowerRequest>>>,
}

impl DtBackends for PowerLog {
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
        Some(Arc::new(move |req| requests.lock().unwrap().push(req)))
    }
}

/// Runs all three build phases on the fixture and hands the machine to `f`.
fn with_machine(f: impl FnOnce(&SysBus, &AddressSpace, &DtBuild<'_>)) {
    with_backends(SIMPLE_DTS, &PowerLog::default(), f);
}

/// Like `with_machine`, for the fixture `source` and the given backends.
fn with_backends(
    source: &str,
    backends: &dyn DtBackends,
    f: impl FnOnce(&SysBus, &AddressSpace, &DtBuild<'_>),
) {
    let tree = compile_fixture(source);
    let registry = registry();
    let mut sysbus = SysBus::new("sysbus0");
    let build = DtBuild::probe_all(&tree, &registry, &mut sysbus, backends)
        .expect("probe");
    build.connect_all(&mut sysbus).expect("connect");
    let root = MemoryRegion::container("root", 0x1_0000_0000);
    let mut aspace = AddressSpace::new(root);
    build
        .post_build_all(&mut sysbus, &mut aspace)
        .expect("post-build");
    f(&sysbus, &aspace, &build);
}

#[test]
fn rtc_is_mapped_at_the_translated_address() {
    with_machine(|sysbus, _aspace, _build| {
        assert!(sysbus.mappings().contains(&SysBusMapping {
            owner: String::from("rtc@1000"),
            name: String::from("rtc@1000"),
            base: GPA::new(RTC_BASE),
            size: 0x1000,
        }));
    });
}

#[test]
fn rtc_time_register_reads_a_monotonic_value() {
    with_machine(|_sysbus, aspace, _build| rtc_time_checks(aspace));
}

fn rtc_time_checks(aspace: &AddressSpace) {
    let time_low = GPA::new(RTC_BASE + RTC_TIME_LOW);
    let time_high = GPA::new(RTC_BASE + RTC_TIME_HIGH);

    let first = aspace.read(time_low, 4) | (aspace.read(time_high, 4) << 32);
    let second = aspace.read(time_low, 4) | (aspace.read(time_high, 4) << 32);
    assert!(second >= first);

    // The guest sets the clock through the same registers.
    aspace.write(time_high, 4, 1);
    aspace.write(time_low, 4, 5);
    let value = aspace.read(time_low, 4) | (aspace.read(time_high, 4) << 32);
    assert_eq!(value, (1 << 32) | 5);
}

#[test]
fn rtc_alarm_interrupt_reaches_plic_source() {
    with_machine(|_sysbus, aspace, _build| rtc_alarm_checks(aspace));
}

fn rtc_alarm_checks(aspace: &AddressSpace) {
    let pending = GPA::new(PLIC_BASE + PLIC_PENDING);
    assert_eq!(aspace.read(pending, 4), 0);

    // The clock starts at zero, so an alarm at zero fires immediately.
    aspace.write(GPA::new(RTC_BASE + RTC_IRQ_ENABLED), 4, 1);
    aspace.write(GPA::new(RTC_BASE + RTC_ALARM_HIGH), 4, 0);
    aspace.write(GPA::new(RTC_BASE + RTC_ALARM_LOW), 4, 0);
    assert_eq!(aspace.read(pending, 4), 1 << 11);
}

#[test]
fn finisher_is_mapped_at_the_translated_address() {
    with_machine(|sysbus, _aspace, _build| {
        assert!(sysbus.mappings().contains(&SysBusMapping {
            owner: String::from("test@2000"),
            name: String::from("test@2000"),
            base: GPA::new(FINISHER_BASE),
            size: 0x1000,
        }));
    });
}

#[test]
fn finisher_writes_request_shutdown_and_reset() {
    let backends = PowerLog::default();
    let requests = Arc::clone(&backends.requests);
    with_backends(SIMPLE_DTS, &backends, |_sysbus, aspace, _build| {
        let base = GPA::new(FINISHER_BASE);
        let last = || requests.lock().unwrap().last().copied();

        // Reads have no side effects.
        assert_eq!(aspace.read(base, 4), 0);
        assert_eq!(last(), None);

        aspace.write(base, 4, 0x002a_5555);
        assert_eq!(last(), Some(PowerRequest::Shutdown));

        aspace.write(base, 4, 0x0000_7777);
        assert_eq!(last(), Some(PowerRequest::Reset));

        aspace.write(base, 4, 0x002b_3333);
        assert_eq!(last(), Some(PowerRequest::Fail(0x2b)));
        assert_eq!(requests.lock().unwrap().len(), 3);
    });
}

#[test]
fn finisher_without_a_power_handle_names_the_node() {
    let tree = compile_fixture(SIMPLE_DTS);
    let mut sysbus = SysBus::new("sysbus0");
    let err = match DtBuild::probe_all(
        &tree,
        &registry(),
        &mut sysbus,
        &NoBackends,
    ) {
        Ok(_) => panic!("a finisher needs the power handle"),
        Err(err) => err,
    };
    assert!(matches!(err, DtError::MissingBackend { .. }));
    assert!(err.to_string().contains("/soc/test@2000"));
}

#[test]
fn fw_cfg_is_mapped_at_the_translated_address() {
    with_machine(|sysbus, _aspace, _build| {
        assert!(sysbus.mappings().contains(&SysBusMapping {
            owner: String::from("fw_cfg@3000"),
            name: String::from("fw_cfg@3000"),
            base: GPA::new(FW_CFG_BASE),
            size: 0x18,
        }));
    });
}

#[test]
fn flash_is_mapped_with_the_size_of_its_window() {
    with_machine(|sysbus, _aspace, _build| {
        assert!(sysbus.mappings().contains(&SysBusMapping {
            owner: String::from("flash@4000000"),
            name: String::from("flash@4000000"),
            base: GPA::new(FLASH_BASE),
            size: FLASH_SIZE,
        }));
    });
}

#[test]
fn flash_ignores_plain_writes_when_unprogrammed() {
    with_machine(|_sysbus, aspace, _build| {
        // Without a program command a data write is not a store: the
        // device stays in read-array mode and the erased backing storage
        // reads back unchanged.
        let word = GPA::new(FLASH_BASE + 0x100);
        assert_eq!(aspace.read(word, 4), 0xffff_ffff);
        aspace.write(word, 4, 0x1234_5678);
        assert_eq!(aspace.read(word, 4), 0xffff_ffff);

        // The last word of the window is reachable as well.
        let last = GPA::new(FLASH_BASE + FLASH_SIZE - 4);
        aspace.write(last, 4, 0);
        assert_eq!(aspace.read(last, 4), 0xffff_ffff);
    });
}

#[test]
fn flash_without_a_drive_reads_as_erased() {
    with_machine(|_sysbus, aspace, _build| {
        for offset in [0, FLASH_SIZE / 2, FLASH_SIZE - 4] {
            let word = GPA::new(FLASH_BASE + offset);
            assert_eq!(aspace.read(word, 4), 0xffff_ffff, "offset {offset:#x}");
        }
    });
}

/// Embedder supplying a single drive whose first, middle and last word
/// carry marker values.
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

fn marked_drive(len: u64) -> Arc<MemBackend> {
    let mut data = vec![0x3c; usize::try_from(len).expect("drive size")];
    let last = data.len() - 4;
    let middle = data.len() / 2;
    data[..4].copy_from_slice(&0x1111_1111u32.to_le_bytes());
    data[middle..middle + 4].copy_from_slice(&0x2222_2222u32.to_le_bytes());
    data[last..].copy_from_slice(&0x3333_3333u32.to_le_bytes());
    Arc::new(MemBackend::new(data, false))
}

#[test]
fn flash_with_a_drive_reads_the_drive_contents() {
    let backends = OneDrive {
        drive: marked_drive(FLASH_SIZE),
    };
    with_backends(FLASH_DRIVE_DTS, &backends, |_sysbus, aspace, _build| {
        let at = |offset| aspace.read(GPA::new(FLASH_BASE + offset), 4);
        assert_eq!(at(0), 0x1111_1111);
        assert_eq!(at(FLASH_SIZE / 2), 0x2222_2222);
        assert_eq!(at(FLASH_SIZE - 4), 0x3333_3333);
        assert_eq!(at(0x100), 0x3c3c_3c3c);
    });
}

#[test]
fn flash_rejects_a_drive_of_the_wrong_size() {
    let backends = OneDrive {
        drive: marked_drive(FLASH_SIZE / 2),
    };
    let tree = compile_fixture(FLASH_DRIVE_DTS);
    let mut sysbus = SysBus::new("sysbus0");
    let err =
        match DtBuild::probe_all(&tree, &registry(), &mut sysbus, &backends) {
            Ok(_) => panic!("mismatched drive size must be rejected"),
            Err(err) => err,
        };
    assert!(matches!(
        err,
        DtError::InvalidProperty { ref prop, .. } if prop == "machina,drive"
    ));
    assert!(err.to_string().contains("/soc/flash@4000000"));
}

#[test]
fn flash_with_an_unsupplied_drive_names_the_node() {
    let tree = compile_fixture(FLASH_DRIVE_DTS);
    let mut sysbus = SysBus::new("sysbus0");
    let err = match DtBuild::probe_all(
        &tree,
        &registry(),
        &mut sysbus,
        &NoBackends,
    ) {
        Ok(_) => panic!("absent drive must be rejected"),
        Err(err) => err,
    };
    assert!(matches!(err, DtError::MissingBackend { .. }));
    assert!(err.to_string().contains("/soc/flash@4000000"));
}

#[test]
fn fw_cfg_signature_reads_qemu() {
    with_machine(|_sysbus, aspace, _build| {
        // Same check as the hand-built reference machine: the signature
        // item reads back "QEMU" through the data register.
        aspace.write(
            GPA::new(FW_CFG_BASE + FW_CFG_SELECTOR),
            2,
            u64::from(keys::SIGNATURE),
        );
        assert_eq!(aspace.read(GPA::new(FW_CFG_BASE), 4), 0x5145_4d55);
    });
}
