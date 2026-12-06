//! Tests for devicetree driver build planning.

use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_dt::NodeId;
use machina_dt::PropValue;
use machina_hw_core::dt::plan_build;
use machina_hw_core::dt::DriverRegistry;
use machina_hw_core::dt::DtBinding;
use machina_hw_core::dt::DtDriver;
use machina_hw_core::dt::DtError;
use machina_hw_core::dt::DtInstance;
use machina_hw_core::dt::DtProbeCtx;

const PLAN_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/plan.dts");
const PLAN_ABSENT_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/plan_absent.dts");
const PLAN_DEVICE_TYPE_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/device_type.dts");
const PLAN_CYCLE_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/plan_cycle.dts");

macro_rules! plan_driver {
    ($struct:ident, $binding:ident, $compat:expr, $deps:expr) => {
        struct $struct;

        static $binding: DtBinding = DtBinding {
            compatible: &[$compat],
            description: concat!(stringify!($struct), " build plan test"),
            properties: &[],
            phandle_deps: $deps,
            on_bus: None,
            provides_bus: None,
            device_type: None,
        };

        impl DtDriver for $struct {
            fn binding(&self) -> &'static DtBinding {
                &$binding
            }

            fn probe(
                &self,
                _ctx: &mut DtProbeCtx<'_>,
            ) -> Result<DtInstance, DtError> {
                Err(DtError::Device {
                    node: "plan tests never probe".to_string(),
                    reason: "probe is not exercised here".to_string(),
                })
            }
        }
    };
}

plan_driver!(CpuDriver, CPU_BINDING, "riscv", &[]);
plan_driver!(PlicDriver, PLIC_BINDING, "sifive,plic-1.0.0", &[]);
plan_driver!(UartDriver, UART_BINDING, "ns16550a", &[]);
plan_driver!(DepADriver, DEP_A_BINDING, "test,dep-a", &["dep"]);
plan_driver!(DepBDriver, DEP_B_BINDING, "test,dep-b", &["dep"]);
plan_driver!(NewDriver, NEW_BINDING, "vendor,new", &[]);

struct MemoryTypeDriver;

static MEMORY_TYPE_BINDING: DtBinding = DtBinding {
    compatible: &[],
    description: "device_type build plan test",
    properties: &[],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: Some("memory"),
};

impl DtDriver for MemoryTypeDriver {
    fn binding(&self) -> &'static DtBinding {
        &MEMORY_TYPE_BINDING
    }

    fn probe(&self, _ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        Err(DtError::Device {
            node: "plan tests never probe".to_string(),
            reason: "probe is not exercised here".to_string(),
        })
    }
}

fn test_registry() -> DriverRegistry {
    let mut registry = DriverRegistry::new();
    registry
        .add(&[
            &CpuDriver,
            &PlicDriver,
            &UartDriver,
            &DepADriver,
            &DepBDriver,
        ])
        .expect("register test drivers");
    registry
}

fn compile_fixture(source: &str) -> DeviceTree {
    let file = std::path::Path::new(source);
    let input = DtsInput {
        file,
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile plan fixture");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn node_paths(tree: &DeviceTree, nodes: &[NodeId]) -> Vec<String> {
    nodes
        .iter()
        .map(|node| tree.path(*node).expect("node path").to_string())
        .collect()
}

#[test]
fn plan_orders_bound_nodes_by_dependencies() {
    let tree = compile_fixture(PLAN_DTS);
    let plan = plan_build(&tree, &test_registry()).expect("plan builds");

    let order: Vec<String> = plan
        .order
        .iter()
        .map(|(node, _)| tree.path(*node).expect("node path").to_string())
        .collect();
    assert_eq!(order, ["/cpus/cpu@0", "/soc/plic@2000", "/soc/uart@1000"]);

    let compatibles: Vec<&str> = plan
        .order
        .iter()
        .map(|(_, driver)| {
            driver.binding().compatible.first().copied().unwrap_or("")
        })
        .collect();
    assert_eq!(compatibles, ["riscv", "sifive,plic-1.0.0", "ns16550a"]);

    assert_eq!(
        node_paths(&tree, &plan.unbound),
        ["/cpus/cpu@0/interrupt-controller", "/soc"]
    );

    let disabled = tree.node_by_path("/disabled@3000").expect("disabled node");
    assert!(!plan.order.iter().any(|(node, _)| *node == disabled));
    assert!(!plan.unbound.contains(&disabled));
}

#[test]
fn plan_binds_device_type_nodes_instead_of_leaving_them_unbound() {
    let tree = compile_fixture(PLAN_DEVICE_TYPE_DTS);
    let mut registry = DriverRegistry::new();
    registry
        .add(&[&NewDriver, &MemoryTypeDriver])
        .expect("register drivers");
    let plan = plan_build(&tree, &registry).expect("plan builds");

    let order: Vec<String> = node_paths(
        &tree,
        &plan.order.iter().map(|(node, _)| *node).collect::<Vec<_>>(),
    );
    assert_eq!(order, ["/memory@80000000", "/both@5000", "/stranger@6000"]);

    // A node matching by both is built by the compatible driver; one with
    // an unclaimed compatible falls back to the device_type driver.
    let kinds: Vec<Option<&str>> = plan
        .order
        .iter()
        .map(|(_, driver)| driver.binding().device_type)
        .collect();
    assert_eq!(kinds, [Some("memory"), None, Some("memory")]);

    // A device_type node is never listed as unbound, and neither are
    // nodes without a compatible string or a claimed device_type.
    assert!(plan.unbound.is_empty());
}

#[test]
fn plan_leaves_a_compatible_node_unbound_without_a_device_type_driver() {
    let tree = compile_fixture(PLAN_DEVICE_TYPE_DTS);
    let mut registry = DriverRegistry::new();
    registry.add(&[&NewDriver]).expect("register driver");
    let plan = plan_build(&tree, &registry).expect("plan builds");

    assert_eq!(node_paths(&tree, &[plan.order[0].0]), ["/both@5000"]);
    assert_eq!(plan.order.len(), 1);
    assert_eq!(node_paths(&tree, &plan.unbound), ["/stranger@6000"]);
}

#[test]
fn plan_rejects_phandle_dependency_cycle() {
    let tree = compile_fixture(PLAN_CYCLE_DTS);
    let error = plan_build(&tree, &test_registry())
        .expect_err("mutual phandle deps cycle");
    match error {
        DtError::DependencyCycle { nodes } => {
            assert_eq!(nodes, ["/da@100", "/db@200"]);
        }
        other => panic!("expected DependencyCycle, got {other:?}"),
    }
}

#[test]
fn plan_treats_an_absent_phandle_dependency_as_no_dependency() {
    let tree = compile_fixture(PLAN_ABSENT_DTS);
    let plan = plan_build(&tree, &test_registry()).expect("plan builds");
    assert_eq!(plan.order.len(), 1);
}

#[test]
fn plan_reports_dangling_interrupt_controller_with_node_path() {
    let mut tree = compile_fixture(PLAN_DTS);
    let plic = tree.node_by_path("/soc/plic@2000").expect("plic node");
    tree.set_prop(
        plic,
        "interrupts-extended",
        PropValue::U32List(vec![0xdead, 11]),
    )
    .expect("break interrupts-extended");

    let error = plan_build(&tree, &test_registry())
        .expect_err("dangling controller must fail");
    assert!(matches!(error, DtError::InvalidProperty { .. }));
    assert!(error.to_string().contains("/soc/plic@2000"));
}
