//! Tests for the devicetree driver of the 16550 UART.

use std::sync::{Arc, Mutex};

use machina_core::address::GPA;
use machina_core::machine::NetdevOpts;
use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_hw_core::block::BlockBackend;
use machina_hw_core::bus::{SysBus, SysBusMapping};
use machina_hw_core::chardev::{CharFrontend, Chardev};
use machina_hw_core::dt::{
    DriverRegistry, DtBackends, DtBuild, DtError, NoBackends, PowerHandle,
};
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MemoryRegion;

const UART_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/uart.dts");
const NOREG_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/uart_noreg.dts");

fn compile_fixture(source: &str) -> DeviceTree {
    let input = DtsInput {
        file: std::path::Path::new(source),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile uart fixture");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn registry() -> DriverRegistry {
    let mut registry = DriverRegistry::new();
    registry
        .add(machina_hw_char::dt::dt_drivers())
        .expect("register uart driver");
    registry
}

#[test]
fn uart_is_mapped_at_the_translated_address() {
    let tree = compile_fixture(UART_DTS);
    let registry = registry();
    let mut sysbus = SysBus::new("sysbus0");

    let build = DtBuild::probe_all(&tree, &registry, &mut sysbus, &NoBackends)
        .expect("probe uart");
    assert_eq!(build.instances().len(), 1);
    build.connect_all(&mut sysbus).expect("connect uart");
    let root = MemoryRegion::container("root", 0x1_0000_0000);
    let mut aspace = AddressSpace::new(root);
    build
        .post_build_all(&mut sysbus, &mut aspace)
        .expect("post-build uart");

    assert_eq!(
        sysbus.mappings(),
        vec![SysBusMapping {
            owner: String::from("serial@1000"),
            name: String::from("serial@1000"),
            base: GPA::new(0x1000_1000),
            size: 0x100,
        }]
    );
}

#[test]
fn uart_without_reg_fails_validation() {
    let tree = compile_fixture(NOREG_DTS);
    let registry = registry();
    let mut sysbus = SysBus::new("sysbus0");

    let err =
        match DtBuild::probe_all(&tree, &registry, &mut sysbus, &NoBackends) {
            Ok(_) => panic!("probe must fail without reg"),
            Err(err) => err,
        };
    assert!(matches!(err, DtError::MissingProperty { prop: "reg", .. }));
    assert!(err.to_string().contains("/soc/serial@2000"));
}

/// Backend that records every byte the UART transmits.
struct CaptureChardev {
    sent: Arc<Mutex<Vec<u8>>>,
}

impl Chardev for CaptureChardev {
    fn read(&mut self) -> Option<u8> {
        None
    }

    fn write(&mut self, data: u8) {
        self.sent.lock().unwrap().push(data);
    }

    fn can_read(&self) -> bool {
        false
    }
}

/// Embedder handing out one serial backend, once.
struct OneSerial {
    frontend: Mutex<Option<CharFrontend>>,
    paths: Mutex<Vec<String>>,
}

impl DtBackends for OneSerial {
    fn drive(&self, _index: u32) -> Option<Arc<dyn BlockBackend>> {
        None
    }

    fn netdev(&self, _index: u32) -> Option<NetdevOpts> {
        None
    }

    fn chardev(&self, path: &str) -> Option<CharFrontend> {
        self.paths.lock().unwrap().push(path.to_string());
        self.frontend.lock().unwrap().take()
    }

    fn power(&self) -> Option<PowerHandle> {
        None
    }
}

#[test]
fn uart_with_a_backend_transmits_to_it() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let backends = OneSerial {
        frontend: Mutex::new(Some(CharFrontend::new(Box::new(
            CaptureChardev {
                sent: Arc::clone(&sent),
            },
        )))),
        paths: Mutex::new(Vec::new()),
    };
    let tree = compile_fixture(UART_DTS);
    let registry = registry();
    let mut sysbus = SysBus::new("sysbus0");

    let build = DtBuild::probe_all(&tree, &registry, &mut sysbus, &backends)
        .expect("probe uart");
    build.connect_all(&mut sysbus).expect("connect uart");
    let root = MemoryRegion::container("root", 0x1_0000_0000);
    let mut aspace = AddressSpace::new(root);
    build
        .post_build_all(&mut sysbus, &mut aspace)
        .expect("post-build uart");

    let thr = GPA::new(0x1000_1000);
    for byte in *b"hi" {
        aspace.write(thr, 1, u64::from(byte));
    }
    assert_eq!(*sent.lock().unwrap(), b"hi");
    assert_eq!(
        *backends.paths.lock().unwrap(),
        vec![String::from("/soc/serial@1000")]
    );
}

#[test]
fn uart_without_a_backend_probes_and_realizes() {
    let tree = compile_fixture(UART_DTS);
    let registry = registry();
    let mut sysbus = SysBus::new("sysbus0");

    let build = DtBuild::probe_all(&tree, &registry, &mut sysbus, &NoBackends)
        .expect("probe uart without a backend");
    build.connect_all(&mut sysbus).expect("connect uart");
    let root = MemoryRegion::container("root", 0x1_0000_0000);
    let mut aspace = AddressSpace::new(root);
    build
        .post_build_all(&mut sysbus, &mut aspace)
        .expect("realize uart without a backend");

    // Transmitting with nothing attached must not fault and the
    // transmitter reads as idle afterwards (LSR THRE and TEMT).
    aspace.write(GPA::new(0x1000_1000), 1, u64::from(b'x'));
    assert_eq!(aspace.read(GPA::new(0x1000_1005), 1) & 0x60, 0x60);
}
