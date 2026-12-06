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

fn compile_probe() -> DeviceTree {
    let file = std::path::Path::new(PROBE_DTS);
    let input = DtsInput {
        file,
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile fixtures/dt/probe.dts");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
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
    assert_eq!(ctx.mmio_count(), 2);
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
    assert_eq!(ctx.mmio_count(), 0);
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
    let mut sysbus = SysBus::new("sysbus0");
    let mut domains = IrqDomainMap::new();
    let mut ctx =
        DtProbeCtx::new(&tree, dev_node(&tree), &mut sysbus, &mut domains);

    ctx.register_irq_domain(make_domain())
        .expect("first registration");
    ctx.register_irq_domain(make_domain())
        .expect_err("duplicate registration must fail");

    // Drivers serving child controller nodes register for other nodes.
    ctx.register_irq_domain_for(soc, make_domain())
        .expect("registration for another node");
    let err = ctx
        .register_irq_domain_for(soc, make_domain())
        .expect_err("duplicate for soc must fail");
    assert!(matches!(err, DtError::Device { .. }));
    assert!(err.to_string().contains("/soc"));
    assert_eq!(domains.len(), 2);
}
