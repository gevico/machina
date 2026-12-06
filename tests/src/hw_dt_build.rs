//! Tests for the devicetree probe, connect and post-build phases.

use std::sync::{Arc, Mutex};

use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_hw_core::bus::SysBus;
use machina_hw_core::dt::DriverRegistry;
use machina_hw_core::dt::DtBinding;
use machina_hw_core::dt::DtBuild;
use machina_hw_core::dt::DtConnectCtx;
use machina_hw_core::dt::DtDevice;
use machina_hw_core::dt::DtDriver;
use machina_hw_core::dt::DtError;
use machina_hw_core::dt::DtInstance;
use machina_hw_core::dt::DtPostBuildCtx;
use machina_hw_core::dt::DtProbeCtx;
use machina_hw_core::dt::IrqDomain;
use machina_hw_core::dt::NoBackends;
use machina_hw_core::irq::IrqLine;
use machina_hw_core::irq::OrIrq;
use machina_hw_core::irq::SplitIrq;
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MemoryRegion;

const BUILD_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/build.dts");
const ORPHAN_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/build_orphan.dts");

type Log = Arc<Mutex<Vec<String>>>;

/// Interrupt domain mapping the first cell onto an OR gate input.
struct CtrlDomain {
    gate: Arc<OrIrq>,
    log: Log,
}

impl IrqDomain for CtrlDomain {
    fn map(&self, cells: &[u32]) -> Result<IrqLine, DtError> {
        self.log.lock().unwrap().push(format!("map:{}", cells[0]));
        Ok(IrqLine::new(self.gate.clone(), cells[0]))
    }
}

static CTRL_BINDING: DtBinding = DtBinding {
    compatible: &["test,build-ctrl"],
    description: "build phase test controller",
    properties: &[],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static DEV_BINDING: DtBinding = DtBinding {
    compatible: &["test,build-dev"],
    description: "build phase test device",
    properties: &[],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct CtrlDriver {
    log: Log,
}

struct NoopDevice;

impl DtDevice for NoopDevice {}

impl DtDriver for CtrlDriver {
    fn binding(&self) -> &'static DtBinding {
        &CTRL_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("probe:{}", ctx.path()));
        let sink = Arc::new(SplitIrq::new(Vec::new()));
        let gate = Arc::new(OrIrq::new(IrqLine::new(sink, 0), 8));
        ctx.register_irq_domain(Arc::new(CtrlDomain {
            gate,
            log: self.log.clone(),
        }))?;
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(NoopDevice),
        })
    }
}

struct DevDriver {
    log: Log,
}

struct Dev {
    log: Log,
}

impl DtDriver for DevDriver {
    fn binding(&self) -> &'static DtBinding {
        &DEV_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("probe:{}", ctx.path()));
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(Dev {
                log: self.log.clone(),
            }),
        })
    }
}

impl DtDevice for Dev {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        ctx.irq(0)?;
        self.log
            .lock()
            .unwrap()
            .push(format!("connect:{}", ctx.path()));
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("post:{}", ctx.path()));
        Ok(())
    }
}

fn make_registry(log: &Log) -> DriverRegistry {
    // Drivers must live for the program; leaking is bounded per test.
    let ctrl: &'static CtrlDriver =
        Box::leak(Box::new(CtrlDriver { log: log.clone() }));
    let dev: &'static DevDriver =
        Box::leak(Box::new(DevDriver { log: log.clone() }));
    let mut registry = DriverRegistry::new();
    registry.add(&[ctrl, dev]).expect("register drivers");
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
    let dtb = compile(&input).expect("compile build fixture");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn position(log: &[String], entry: &str) -> usize {
    log.iter()
        .position(|e| e == entry)
        .unwrap_or_else(|| panic!("missing log entry {entry}: {log:?}"))
}

#[test]
fn phases_run_in_order_and_irqs_resolve() {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let registry = make_registry(&log);
    let tree = compile_fixture(BUILD_DTS);
    let mut sysbus = SysBus::new("sysbus0");

    let build = DtBuild::probe_all(&tree, &registry, &mut sysbus, &NoBackends)
        .expect("probe all nodes");
    assert_eq!(build.instances().len(), 3);
    assert_eq!(build.irq_domains().len(), 1);

    build.connect_all(&mut sysbus).expect("connect all nodes");
    let root = MemoryRegion::container("root", 0x1_0000_0000);
    let mut aspace = AddressSpace::new(root);
    build
        .post_build_all(&mut sysbus, &mut aspace)
        .expect("post-build all nodes");

    let log = log.lock().unwrap().clone();
    let ctrl = position(&log, "probe:/soc/interrupt-controller@100");
    let dev_a = position(&log, "probe:/soc/dev@200");
    let dev_b = position(&log, "probe:/soc/dev@300");
    assert!(ctrl < dev_a && ctrl < dev_b);

    let last_probe = dev_a.max(dev_b).max(ctrl);
    let connects = [
        position(&log, "connect:/soc/dev@200"),
        position(&log, "connect:/soc/dev@300"),
    ];
    let posts = [
        position(&log, "post:/soc/dev@200"),
        position(&log, "post:/soc/dev@300"),
    ];
    assert!(connects.iter().all(|c| *c > last_probe));
    let last_connect = connects[0].max(connects[1]);
    assert!(posts.iter().all(|p| *p > last_connect));

    // Each device resolved its interrupt through the controller domain.
    position(&log, "map:3");
    position(&log, "map:4");
}

#[test]
fn connect_reports_missing_irq_domain_with_both_paths() {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let registry = make_registry(&log);
    let tree = compile_fixture(ORPHAN_DTS);
    let mut sysbus = SysBus::new("sysbus0");

    let build = DtBuild::probe_all(&tree, &registry, &mut sysbus, &NoBackends)
        .expect("probe all nodes");
    let err = build
        .connect_all(&mut sysbus)
        .expect_err("connect must fail without a domain");
    match err {
        DtError::NoIrqDomain { node, controller } => {
            assert_eq!(node, "/soc/dev@400");
            assert_eq!(controller, "/soc/interrupt-controller@100");
        }
        other => panic!("unexpected error: {other}"),
    }
}
