//! Tests for the devicetree driver of the VirtIO MMIO transport.

use std::sync::Arc;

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
};
use machina_hw_storage::MemBackend;
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MemoryRegion;

const VIRTIO_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/virtio.dts");
const BOTH_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/virtio_both.dts");
const NONE_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/virtio_none.dts");

const VIRTIO_BASE: u64 = 0x1000_2000;
const PLIC_BASE: u64 = 0x1000_c000;
const PLIC_PENDING: u64 = 0x1000;
const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: u64 = 0x10_0000;
const DRIVE_LEN: u64 = 0x2000;
const MARKER: u32 = 0x1111_1111;

const MAGIC: u64 = 0x000;
const VERSION: u64 = 0x004;
const DEVICE_ID: u64 = 0x008;
const QUEUE_SEL: u64 = 0x030;
const QUEUE_NUM: u64 = 0x038;
const QUEUE_READY: u64 = 0x044;
const QUEUE_NOTIFY: u64 = 0x050;
const INTERRUPT_STATUS: u64 = 0x060;
const STATUS: u64 = 0x070;
const QUEUE_DESC_LOW: u64 = 0x080;
const QUEUE_AVAIL_LOW: u64 = 0x090;
const QUEUE_USED_LOW: u64 = 0x0a0;
const CONFIG_CAPACITY: u64 = 0x100;

fn compile_fixture(source: &str) -> DeviceTree {
    let input = DtsInput {
        file: std::path::Path::new(source),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile virtio fixture");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn registry() -> DriverRegistry {
    let mut registry = DriverRegistry::new();
    registry
        .add(machina_hw_intc::dt::dt_drivers())
        .expect("register intc drivers");
    registry
        .add(machina_hw_virtio::dt::dt_drivers())
        .expect("register virtio driver");
    registry
}

/// Embedder supplying drive 0, whose first word carries a marker.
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

fn marked_drive() -> OneDrive {
    let mut data = vec![0u8; usize::try_from(DRIVE_LEN).expect("drive size")];
    data[..4].copy_from_slice(&MARKER.to_le_bytes());
    OneDrive {
        drive: Arc::new(MemBackend::new(data, false)),
    }
}

fn machine_space(with_ram: bool) -> AddressSpace {
    let mut root = MemoryRegion::container("root", 0x1_0000_0000);
    if with_ram {
        let (ram, _block) = MemoryRegion::ram("ram", RAM_SIZE);
        root.add_subregion(ram, GPA::new(RAM_BASE));
    }
    AddressSpace::new(root)
}

fn with_machine(f: impl FnOnce(&SysBus, &AddressSpace)) {
    let backends = marked_drive();
    let tree = compile_fixture(VIRTIO_DTS);
    let registry = registry();
    let mut sysbus = SysBus::new("sysbus0");
    let build = DtBuild::probe_all(&tree, &registry, &mut sysbus, &backends)
        .expect("probe");
    build.connect_all(&mut sysbus).expect("connect");
    let mut aspace = machine_space(true);
    build
        .post_build_all(&mut sysbus, &mut aspace)
        .expect("post-build");
    f(&sysbus, &aspace);
}

fn reg_read(aspace: &AddressSpace, offset: u64) -> u64 {
    aspace.read(GPA::new(VIRTIO_BASE + offset), 4)
}

fn reg_write(aspace: &AddressSpace, offset: u64, val: u64) {
    aspace.write(GPA::new(VIRTIO_BASE + offset), 4, val);
}

#[test]
fn virtio_is_mapped_at_the_translated_address() {
    with_machine(|sysbus, _aspace| {
        assert!(sysbus.mappings().contains(&SysBusMapping {
            owner: String::from("virtio@2000"),
            name: String::from("virtio@2000"),
            base: GPA::new(VIRTIO_BASE),
            size: 0x1000,
        }));
    });
}

#[test]
fn virtio_block_identifies_itself() {
    with_machine(|_sysbus, aspace| {
        assert_eq!(reg_read(aspace, MAGIC), 0x7472_6976);
        assert_eq!(reg_read(aspace, VERSION), 2);
        assert_eq!(reg_read(aspace, DEVICE_ID), 2);
        assert_eq!(reg_read(aspace, CONFIG_CAPACITY), DRIVE_LEN / 512);
    });
}

#[test]
fn virtio_block_reads_the_drive_and_raises_its_interrupt() {
    with_machine(|_sysbus, aspace| {
        let desc = RAM_BASE;
        let avail = RAM_BASE + 0x100;
        let used = RAM_BASE + 0x200;
        let header = RAM_BASE + 0x300;
        let data = RAM_BASE + 0x400;
        let status = RAM_BASE + 0x800;
        let write = |addr: u64, size: u32, val: u64| {
            aspace.write(GPA::new(addr), size, val);
        };

        // Request header: type IN, sector 0.
        write(header, 4, 0);
        write(header + 8, 8, 0);
        // Chain: header -> data (device-writable) -> status.
        write(desc, 8, header);
        write(desc + 8, 4, 16);
        write(desc + 12, 2, 1);
        write(desc + 14, 2, 1);
        write(desc + 16, 8, data);
        write(desc + 24, 4, 512);
        write(desc + 28, 2, 1 | 2);
        write(desc + 30, 2, 2);
        write(desc + 32, 8, status);
        write(desc + 40, 4, 1);
        write(desc + 44, 2, 2);
        // One available entry pointing at descriptor 0.
        write(avail + 2, 2, 1);
        write(avail + 4, 2, 0);
        write(status, 1, 0xff);

        reg_write(aspace, STATUS, 0x3);
        reg_write(aspace, STATUS, 0xb);
        reg_write(aspace, QUEUE_SEL, 0);
        reg_write(aspace, QUEUE_NUM, 4);
        reg_write(aspace, QUEUE_DESC_LOW, desc);
        reg_write(aspace, QUEUE_AVAIL_LOW, avail);
        reg_write(aspace, QUEUE_USED_LOW, used);
        reg_write(aspace, QUEUE_READY, 1);
        reg_write(aspace, STATUS, 0xf);

        let pending = GPA::new(PLIC_BASE + PLIC_PENDING);
        assert_eq!(aspace.read(pending, 4), 0);
        reg_write(aspace, QUEUE_NOTIFY, 0);

        let word = u32::try_from(aspace.read(GPA::new(data), 4)).unwrap();
        assert_eq!(word, MARKER);
        assert_eq!(aspace.read(GPA::new(status), 1), 0);
        assert_eq!(aspace.read(GPA::new(used + 2), 2), 1);
        assert_eq!(reg_read(aspace, INTERRUPT_STATUS), 1);
        assert_eq!(aspace.read(pending, 4), 1 << 1);
    });
}

fn probe_error(source: &str) -> DtError {
    let tree = compile_fixture(source);
    let registry = registry();
    let mut sysbus = SysBus::new("sysbus0");
    match DtBuild::probe_all(&tree, &registry, &mut sysbus, &NoBackends) {
        Ok(_) => panic!("probe must fail"),
        Err(err) => err,
    }
}

#[test]
fn node_with_both_backends_fails_naming_the_node() {
    let err = probe_error(BOTH_DTS);
    assert!(matches!(err, DtError::Device { .. }));
    assert!(err.to_string().contains("/soc/virtio@2000"));
}

#[test]
fn node_without_a_backend_fails_naming_the_node() {
    let err = probe_error(NONE_DTS);
    assert!(matches!(err, DtError::Device { .. }));
    assert!(err.to_string().contains("/soc/virtio@3000"));
}

#[test]
fn node_with_an_unsupplied_drive_fails_naming_the_node() {
    let err = probe_error(VIRTIO_DTS);
    assert!(matches!(err, DtError::MissingBackend { .. }));
    assert!(err.to_string().contains("/soc/virtio@2000"));
}

#[test]
fn post_build_without_ram_fails_naming_the_node() {
    let backends = marked_drive();
    let tree = compile_fixture(VIRTIO_DTS);
    let registry = registry();
    let mut sysbus = SysBus::new("sysbus0");
    let build = DtBuild::probe_all(&tree, &registry, &mut sysbus, &backends)
        .expect("probe");
    build.connect_all(&mut sysbus).expect("connect");
    let mut aspace = machine_space(false);
    let err = build
        .post_build_all(&mut sysbus, &mut aspace)
        .expect_err("a transport needs RAM to share");
    assert!(err.to_string().contains("/soc/virtio@2000"));
}
