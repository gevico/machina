//! Tests for the devicetree probe context helpers.

use std::sync::Arc;

use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_dt::NodeId;
use machina_hw_core::bus::SysBus;
use machina_hw_core::dt::DtError;
use machina_hw_core::dt::DtProbeCtx;
use machina_hw_core::dt::IrqDomain;
use machina_hw_core::dt::IrqDomainMap;
use machina_hw_core::irq::IrqLine;
use machina_hw_core::irq::OrIrq;
use machina_hw_core::irq::SplitIrq;

const PROBE_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/probe.dts");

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
    let ctx =
        DtProbeCtx::new(&tree, dev_node(&tree), &mut sysbus, &mut domains);
    assert_eq!(ctx.path(), "/soc/dev@100");
}

#[test]
fn mmio_returns_translated_reg_entries() {
    let tree = compile_probe();
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let ctx =
        DtProbeCtx::new(&tree, dev_node(&tree), &mut sysbus, &mut domains);
    assert_eq!(ctx.mmio(0).expect("first window"), (0x1000_0100, 0x10));
    assert_eq!(ctx.mmio(1).expect("second window"), (0x1000_0200, 0x20));
    assert_eq!(ctx.mmio_count().expect("count"), 2);
}

#[test]
fn mmio_out_of_range_reports_reg_on_node() {
    let tree = compile_probe();
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let ctx =
        DtProbeCtx::new(&tree, dev_node(&tree), &mut sysbus, &mut domains);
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
    let ctx = DtProbeCtx::new(&tree, node, &mut sysbus, &mut domains);
    assert_eq!(ctx.mmio_count().expect("count"), 0);
}

#[test]
fn missing_property_error_carries_node_path() {
    let tree = compile_probe();
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let ctx =
        DtProbeCtx::new(&tree, dev_node(&tree), &mut sysbus, &mut domains);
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
    let ctx =
        DtProbeCtx::new(&tree, dev_node(&tree), &mut sysbus, &mut domains);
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
    let ctx =
        DtProbeCtx::new(&tree, dev_node(&tree), &mut sysbus, &mut domains);
    assert_eq!(ctx.str("label").expect("label"), "probe-dev");
    assert!(ctx.bool("enabled"));
    assert!(!ctx.bool("absent"));
}

#[test]
fn sysbus_accessor_returns_bus() {
    let tree = compile_probe();
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let mut ctx =
        DtProbeCtx::new(&tree, dev_node(&tree), &mut sysbus, &mut domains);
    assert_eq!(ctx.sysbus().name, "sysbus0");
}

#[test]
fn register_irq_domain_rejects_duplicate() {
    let tree = compile_probe();
    let soc = tree.node_by_path("/soc").expect("soc node");
    let dev = dev_node(&tree);
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let mut ctx = DtProbeCtx::new(&tree, soc, &mut sysbus, &mut domains);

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
    let mut ctx =
        DtProbeCtx::new(&tree, dev_node(&tree), &mut sysbus, &mut domains);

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
    let ctx = DtProbeCtx::new(&tree, node, &mut sysbus, &mut domains);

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
    let ctx = DtProbeCtx::new(&tree, node, &mut sysbus, &mut domains);

    let err = ctx.irq_count().expect_err("dangling phandle must fail");
    assert!(matches!(err, DtError::InvalidProperty { .. }));
    assert!(err.to_string().contains("/badirq@0"));

    let tree = compile_probe();
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let ctx =
        DtProbeCtx::new(&tree, dev_node(&tree), &mut sysbus, &mut domains);
    assert_eq!(ctx.irq_count().expect("no interrupts"), 0);
}
