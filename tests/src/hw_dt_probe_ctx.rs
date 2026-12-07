//! Tests for the devicetree probe context helpers.

use std::sync::{Arc, Mutex};

use machina_core::machine::NetdevOpts;
use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_dt::NodeId;
use machina_hw_core::block::BlockBackend;
use machina_hw_core::bus::SysBus;
use machina_hw_core::chardev::{CharFrontend, NullChardev};
use machina_hw_core::dt::DtBackends;
use machina_hw_core::dt::DtError;
use machina_hw_core::dt::DtProbeCtx;
use machina_hw_core::dt::IrqDomain;
use machina_hw_core::dt::IrqDomainMap;
use machina_hw_core::dt::NoBackends;
use machina_hw_core::dt::PowerHandle;
use machina_hw_core::dt::PowerRequest;
use machina_hw_core::irq::IrqLine;
use machina_hw_core::irq::OrIrq;
use machina_hw_core::irq::SplitIrq;
use machina_hw_storage::MemBackend;

const PROBE_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/probe.dts");

const BACKENDS_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/backends.dts");

const PROBE_BAD_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/probe_bad.dts");

/// Interrupt domain mapping every cell set to input 0 of an OR gate.
struct TestDomain {
    gate: Arc<OrIrq>,
}

impl IrqDomain for TestDomain {
    fn map(&self, _cells: &[u32]) -> Result<IrqLine, DtError> {
        Ok(IrqLine::new(self.gate.clone(), 0))
    }
}

fn make_domain() -> Arc<TestDomain> {
    let sink = Arc::new(SplitIrq::new(Vec::new()));
    let gate = Arc::new(OrIrq::new(IrqLine::new(sink, 0), 1));
    Arc::new(TestDomain { gate })
}

fn compile_fixture(source: &str) -> DeviceTree {
    let file = std::path::Path::new(source);
    let input = DtsInput {
        file,
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile probe fixture");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn compile_probe() -> DeviceTree {
    compile_fixture(PROBE_DTS)
}

fn dev_node(tree: &DeviceTree) -> NodeId {
    tree.node_by_path("/soc/dev@100")
        .expect("probe device node")
}

#[test]
fn path_returns_node_path() {
    let tree = compile_probe();
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let ctx = DtProbeCtx::new(
        &tree,
        dev_node(&tree),
        &mut sysbus,
        &mut domains,
        &NoBackends,
    );
    assert_eq!(ctx.path(), "/soc/dev@100");
}

#[test]
fn mmio_returns_translated_reg_entries() {
    let tree = compile_probe();
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let ctx = DtProbeCtx::new(
        &tree,
        dev_node(&tree),
        &mut sysbus,
        &mut domains,
        &NoBackends,
    );
    assert_eq!(ctx.mmio(0).expect("first window"), (0x1000_0100, 0x10));
    assert_eq!(ctx.mmio(1).expect("second window"), (0x1000_0200, 0x20));
    assert_eq!(ctx.mmio_count().expect("count"), 2);
}

#[test]
fn mmio_out_of_range_reports_reg_on_node() {
    let tree = compile_probe();
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let ctx = DtProbeCtx::new(
        &tree,
        dev_node(&tree),
        &mut sysbus,
        &mut domains,
        &NoBackends,
    );
    let err = ctx.mmio(2).expect_err("index 2 must fail");
    assert!(matches!(
        err,
        DtError::InvalidProperty { ref prop, .. } if prop == "reg"
    ));
    assert!(err.to_string().contains("/soc/dev@100"));
}

#[test]
fn mmio_count_is_zero_without_reg() {
    let tree = compile_probe();
    let node = tree.node_by_path("/soc/plain@0").expect("plain node");
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let ctx =
        DtProbeCtx::new(&tree, node, &mut sysbus, &mut domains, &NoBackends);
    assert_eq!(ctx.mmio_count().expect("count"), 0);
}

#[test]
fn missing_property_error_carries_node_path() {
    let tree = compile_probe();
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let ctx = DtProbeCtx::new(
        &tree,
        dev_node(&tree),
        &mut sysbus,
        &mut domains,
        &NoBackends,
    );
    let err = ctx.u32("absent").expect_err("missing property must fail");
    assert!(matches!(
        err,
        DtError::MissingProperty { prop: "absent", .. }
    ));
    assert!(err.to_string().contains("/soc/dev@100"));
}

#[test]
fn integer_property_helpers() {
    let tree = compile_probe();
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let ctx = DtProbeCtx::new(
        &tree,
        dev_node(&tree),
        &mut sysbus,
        &mut domains,
        &NoBackends,
    );
    assert_eq!(ctx.u32("width").expect("width"), 0x20);
    assert_eq!(ctx.u32_or("absent", 7).expect("default"), 7);
    assert_eq!(ctx.u64_or("big", 0).expect("big"), 0x1122_3344_5566_7788);
    assert_eq!(ctx.u64_or("absent", 42).expect("default"), 42);
    assert_eq!(ctx.u32_list("fifo-depth").expect("list"), vec![1, 2, 3]);
}

#[test]
fn str_and_bool_property_helpers() {
    let tree = compile_probe();
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let ctx = DtProbeCtx::new(
        &tree,
        dev_node(&tree),
        &mut sysbus,
        &mut domains,
        &NoBackends,
    );
    assert_eq!(ctx.str("label").expect("label"), "probe-dev");
    assert!(ctx.bool("enabled"));
    assert!(!ctx.bool("absent"));
}

#[test]
fn sysbus_accessor_returns_bus() {
    let tree = compile_probe();
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let mut ctx = DtProbeCtx::new(
        &tree,
        dev_node(&tree),
        &mut sysbus,
        &mut domains,
        &NoBackends,
    );
    assert_eq!(ctx.sysbus().name, "sysbus0");
}

#[test]
fn register_irq_domain_rejects_duplicate() {
    let tree = compile_probe();
    let soc = tree.node_by_path("/soc").expect("soc node");
    let dev = dev_node(&tree);
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let mut ctx =
        DtProbeCtx::new(&tree, soc, &mut sysbus, &mut domains, &NoBackends);

    ctx.register_irq_domain(make_domain())
        .expect("first registration");
    ctx.register_irq_domain(make_domain())
        .expect_err("duplicate registration must fail");

    // Drivers serving child controller nodes register one per child.
    ctx.register_irq_domain_for(dev, make_domain())
        .expect("registration for a child node");
    let err = ctx
        .register_irq_domain_for(dev, make_domain())
        .expect_err("duplicate for the child must fail");
    assert!(matches!(err, DtError::Device { .. }));
    assert!(err.to_string().contains("/soc/dev@100"));
    assert_eq!(domains.len(), 2);
}

#[test]
fn register_irq_domain_for_rejects_nodes_outside_the_probed_subtree() {
    let tree = compile_probe();
    let soc = tree.node_by_path("/soc").expect("soc node");
    let plain = tree.node_by_path("/soc/plain@0").expect("plain node");
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let mut ctx = DtProbeCtx::new(
        &tree,
        dev_node(&tree),
        &mut sysbus,
        &mut domains,
        &NoBackends,
    );

    for outside in [soc, plain] {
        let err = ctx
            .register_irq_domain_for(outside, make_domain())
            .expect_err("node outside the probed subtree must fail");
        assert!(matches!(err, DtError::Device { .. }));
        assert!(err.to_string().contains("/soc/dev@100"));
    }
    assert!(domains.is_empty());
}

#[test]
fn mmio_rejects_a_window_wrapping_the_address_space() {
    let tree = compile_fixture(PROBE_BAD_DTS);
    let node = tree.node_by_path("/wrap@0").expect("wrap node");
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let ctx =
        DtProbeCtx::new(&tree, node, &mut sysbus, &mut domains, &NoBackends);

    let err = ctx.mmio(0).expect_err("wrapping window must fail");
    assert!(matches!(
        err,
        DtError::InvalidProperty { ref prop, .. } if prop == "reg"
    ));
    assert!(err.to_string().contains("/wrap@0"));
}

#[test]
fn irq_count_reports_dangling_controller_with_node_path() {
    let tree = compile_fixture(PROBE_BAD_DTS);
    let node = tree.node_by_path("/badirq@0").expect("badirq node");
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let ctx =
        DtProbeCtx::new(&tree, node, &mut sysbus, &mut domains, &NoBackends);

    let err = ctx.irq_count().expect_err("dangling phandle must fail");
    assert!(matches!(err, DtError::InvalidProperty { .. }));
    assert!(err.to_string().contains("/badirq@0"));

    let tree = compile_probe();
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let ctx = DtProbeCtx::new(
        &tree,
        dev_node(&tree),
        &mut sysbus,
        &mut domains,
        &NoBackends,
    );
    assert_eq!(ctx.irq_count().expect("no interrupts"), 0);
}

/// Embedder supplying drive 3, netdev 1, a serial backend and power.
struct HostBackends {
    requests: Arc<Mutex<Vec<PowerRequest>>>,
}

impl DtBackends for HostBackends {
    fn drive(&self, index: u32) -> Option<Arc<dyn BlockBackend>> {
        (index == 3).then(|| {
            Arc::new(MemBackend::new(vec![0x5a; 16], false))
                as Arc<dyn BlockBackend>
        })
    }

    fn netdev(&self, index: u32) -> Option<NetdevOpts> {
        (index == 1).then(|| NetdevOpts {
            id: String::from("net1"),
            ifname: String::from("tap1"),
            mac: None,
        })
    }

    fn chardev(&self, _path: &str) -> Option<CharFrontend> {
        Some(CharFrontend::new(Box::new(NullChardev)))
    }

    fn power(&self) -> Option<PowerHandle> {
        let requests = Arc::clone(&self.requests);
        Some(Arc::new(move |req| requests.lock().unwrap().push(req)))
    }
}

fn host_ctx<'a>(
    tree: &'a DeviceTree,
    path: &str,
    sysbus: &'a mut SysBus,
    domains: &'a mut IrqDomainMap,
    backends: &'a dyn DtBackends,
) -> DtProbeCtx<'a> {
    let node = tree.node_by_path(path).expect("backend fixture node");
    DtProbeCtx::new(tree, node, sysbus, domains, backends)
}

#[test]
fn backend_accessors_return_what_the_embedder_supplies() {
    let tree = compile_fixture(BACKENDS_DTS);
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let backends = HostBackends {
        requests: Arc::clone(&requests),
    };
    let ctx =
        host_ctx(&tree, "/soc/host@100", &mut sysbus, &mut domains, &backends);

    let drive = ctx.drive().expect("drive").expect("drive named");
    let mut byte = [0u8; 1];
    drive.read_exact(0, &mut byte).expect("read drive");
    assert_eq!(byte, [0x5a]);
    let netdev = ctx.netdev().expect("netdev").expect("netdev named");
    assert_eq!(netdev.ifname, "tap1");
    ctx.chardev().expect("chardev");
    ctx.power().expect("power")(PowerRequest::Reset);
    assert_eq!(*requests.lock().unwrap(), [PowerRequest::Reset]);
}

#[test]
fn backend_accessors_report_absent_properties_as_none() {
    let tree = compile_fixture(BACKENDS_DTS);
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let backends = HostBackends {
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let ctx =
        host_ctx(&tree, "/soc/bare@200", &mut sysbus, &mut domains, &backends);

    assert!(ctx.drive().expect("no property is fine").is_none());
    assert!(ctx.netdev().expect("no property is fine").is_none());
}

#[test]
fn missing_backends_name_the_requesting_node() {
    let tree = compile_fixture(BACKENDS_DTS);
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let ctx = host_ctx(
        &tree,
        "/soc/host@100",
        &mut sysbus,
        &mut domains,
        &NoBackends,
    );

    let errors = [
        ctx.drive().err().expect("drive"),
        ctx.netdev().err().expect("netdev"),
        ctx.chardev().err().expect("chardev"),
        ctx.power().err().expect("power"),
    ];
    for err in errors {
        assert!(matches!(err, DtError::MissingBackend { .. }));
        assert!(err.to_string().contains("/soc/host@100"));
    }
}
