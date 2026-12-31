//! Tests for the devicetree driver registry and binding validation.

use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_dt::PropValue;
use machina_hw_core::dt::validate;
use machina_hw_core::dt::DriverRegistry;
use machina_hw_core::dt::DtBinding;
use machina_hw_core::dt::DtDriver;
use machina_hw_core::dt::DtError;
use machina_hw_core::dt::DtInstance;
use machina_hw_core::dt::DtProbeCtx;
use machina_hw_core::dt::DtPropKind;
use machina_hw_core::dt::DtPropSpec;

const REGISTRY_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/registry.dts");

const DEVICE_TYPE_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/device_type.dts");

struct NewDriver;
struct OldDriver;

static NEW_BINDING: DtBinding = DtBinding {
    compatible: &["vendor,new"],
    description: "most specific test driver",
    properties: &[],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static OLD_BINDING: DtBinding = DtBinding {
    compatible: &["vendor,old"],
    description: "fallback test driver",
    properties: &[],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static CHECK_BINDING: DtBinding = DtBinding {
    compatible: &["vendor,check"],
    description: "binding used by the validation tests",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "register block",
        },
        DtPropSpec {
            name: "width",
            kind: DtPropKind::U32,
            required: false,
            description: "data width",
        },
        DtPropSpec {
            name: "clock",
            kind: DtPropKind::Phandle,
            required: false,
            description: "clock source phandle",
        },
        DtPropSpec {
            name: "names",
            kind: DtPropKind::Strs,
            required: false,
            description: "channel names",
        },
        DtPropSpec {
            name: "flag",
            kind: DtPropKind::Bool,
            required: false,
            description: "enable flag",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

impl DtDriver for NewDriver {
    fn binding(&self) -> &'static DtBinding {
        &NEW_BINDING
    }

    fn probe(&self, _ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        Err(DtError::Device {
            node: "registry tests never probe".to_string(),
            reason: "probe is not exercised here".to_string(),
        })
    }
}

impl DtDriver for OldDriver {
    fn binding(&self) -> &'static DtBinding {
        &OLD_BINDING
    }

    fn probe(&self, _ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        Err(DtError::Device {
            node: "registry tests never probe".to_string(),
            reason: "probe is not exercised here".to_string(),
        })
    }
}

static TYPE_BINDING: DtBinding = DtBinding {
    compatible: &[],
    description: "driver matched by device_type alone",
    properties: &[],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: Some("memory"),
};

static TYPE_DUP_BINDING: DtBinding = DtBinding {
    compatible: &["vendor,other"],
    description: "second claimant of the same device_type",
    properties: &[],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: Some("memory"),
};

struct TypeDriver;
struct TypeDupDriver;

impl DtDriver for TypeDriver {
    fn binding(&self) -> &'static DtBinding {
        &TYPE_BINDING
    }

    fn probe(&self, _ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        Err(DtError::Device {
            node: "registry tests never probe".to_string(),
            reason: "probe is not exercised here".to_string(),
        })
    }
}

impl DtDriver for TypeDupDriver {
    fn binding(&self) -> &'static DtBinding {
        &TYPE_DUP_BINDING
    }

    fn probe(&self, _ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        Err(DtError::Device {
            node: "registry tests never probe".to_string(),
            reason: "probe is not exercised here".to_string(),
        })
    }
}

fn compile_device_type() -> DeviceTree {
    let file = std::path::Path::new(DEVICE_TYPE_DTS);
    let input = DtsInput {
        file,
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile fixtures/dt/device_type.dts");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn compile_registry() -> DeviceTree {
    let file = std::path::Path::new(REGISTRY_DTS);
    let input = DtsInput {
        file,
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile fixtures/dt/registry.dts");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

#[test]
fn find_picks_driver_for_first_claimed_compatible() {
    let tree = compile_registry();
    let node = tree
        .node_by_path("/device@1000")
        .expect("node with both compatibles");

    let mut only_old = DriverRegistry::new();
    only_old.add(&[&OldDriver]).expect("add old driver");
    let found = only_old.find(&tree, node).expect("old driver");
    assert_eq!(found.binding().compatible, ["vendor,old"]);

    // The node lists "vendor,new" first, so it wins over "vendor,old"
    // even though the old driver was registered first.
    let mut both = DriverRegistry::new();
    both.add(&[&OldDriver, &NewDriver])
        .expect("add both drivers");
    let found = both.find(&tree, node).expect("driver");
    assert_eq!(found.binding().compatible, ["vendor,new"]);
}

#[test]
fn find_returns_none_for_unclaimed_compatible() {
    let tree = compile_registry();
    let node = tree.node_by_path("/device@2000").expect("unclaimed node");

    let mut registry = DriverRegistry::new();
    registry
        .add(&[&NewDriver, &OldDriver])
        .expect("add drivers");
    assert!(registry.find(&tree, node).is_none());
}

#[test]
fn add_rejects_duplicate_compatible() {
    let mut registry = DriverRegistry::new();
    registry.add(&[&NewDriver]).expect("first add");

    let err = registry
        .add(&[&OldDriver, &NewDriver])
        .expect_err("duplicate compatible must fail");
    assert!(matches!(
        err,
        DtError::DuplicateCompatible { ref compatible }
            if compatible == "vendor,new"
    ));
}

#[test]
fn find_matches_a_node_by_device_type_alone() {
    let tree = compile_device_type();
    let memory = tree.node_by_path("/memory@80000000").expect("memory");
    let other = tree.node_by_path("/other@7000").expect("other");
    let plain = tree.node_by_path("/plain@8000").expect("plain");

    let mut registry = DriverRegistry::new();
    registry.add(&[&TypeDriver]).expect("add type driver");
    let found = registry.find(&tree, memory).expect("type driver");
    assert_eq!(found.binding().device_type, Some("memory"));
    assert!(registry.find(&tree, other).is_none());
    assert!(registry.find(&tree, plain).is_none());
}

#[test]
fn find_prefers_compatible_over_device_type() {
    let tree = compile_device_type();
    let both = tree.node_by_path("/both@5000").expect("both");
    let stranger = tree.node_by_path("/stranger@6000").expect("stranger");

    // The node matches vendor,new by compatible and the type driver by
    // device_type; the compatible match wins in either order.
    for drivers in [
        [&NewDriver as &'static dyn DtDriver, &TypeDriver],
        [&TypeDriver, &NewDriver],
    ] {
        let mut registry = DriverRegistry::new();
        registry.add(&drivers).expect("add drivers");
        let found = registry.find(&tree, both).expect("driver");
        assert_eq!(found.binding().compatible, ["vendor,new"]);

        // An unclaimed compatible falls back to the device_type match.
        let found = registry.find(&tree, stranger).expect("type fallback");
        assert_eq!(found.binding().device_type, Some("memory"));
    }
}

#[test]
fn add_rejects_duplicate_device_type() {
    let mut registry = DriverRegistry::new();
    registry.add(&[&TypeDriver]).expect("first add");
    let err = registry
        .add(&[&TypeDupDriver])
        .expect_err("duplicate device_type must fail");
    assert!(matches!(
        err,
        DtError::DuplicateDeviceType { ref device_type }
            if device_type == "memory"
    ));

    // The same claim twice within one call is rejected as well, and
    // the failed call registers nothing.
    let mut registry = DriverRegistry::new();
    let err = registry
        .add(&[&TypeDriver, &TypeDupDriver])
        .expect_err("duplicate within one add must fail");
    assert!(matches!(err, DtError::DuplicateDeviceType { .. }));
    registry.add(&[&TypeDupDriver]).expect("nothing was kept");
}

#[test]
fn bindings_are_sorted_by_first_compatible() {
    let mut registry = DriverRegistry::new();
    registry
        .add(&[&OldDriver, &NewDriver])
        .expect("add drivers");

    let bindings = registry.bindings();
    assert_eq!(bindings.len(), 2);
    assert_eq!(bindings[0].compatible[0], "vendor,new");
    assert_eq!(bindings[1].compatible[0], "vendor,old");
}

#[test]
fn validate_reports_missing_required_property() {
    let tree = compile_registry();
    let node = tree.node_by_path("/missing@3000").expect("node");

    let err = validate(&CHECK_BINDING, &tree, node)
        .expect_err("missing reg must fail");
    assert!(matches!(err, DtError::MissingProperty { prop: "reg", .. }));
}

#[test]
fn validate_rejects_u32_with_wrong_width() {
    let tree = compile_registry();
    let node = tree.node_by_path("/wide@4000").expect("node");

    let err = validate(&CHECK_BINDING, &tree, node)
        .expect_err("8-byte u32 must fail");
    assert!(matches!(
        err,
        DtError::InvalidProperty { prop, .. } if prop == "width"
    ));
}

#[test]
fn validate_rejects_unresolvable_phandle() {
    let tree = compile_registry();
    let node = tree.node_by_path("/badph@5000").expect("node");

    let err = validate(&CHECK_BINDING, &tree, node)
        .expect_err("unknown phandle must fail");
    assert!(matches!(
        err,
        DtError::InvalidProperty { prop, .. } if prop == "clock"
    ));
}

#[test]
fn validate_accepts_strs_and_empty_bool() {
    let tree = compile_registry();

    let strs = tree.node_by_path("/strs@6000").expect("strs node");
    validate(&CHECK_BINDING, &tree, strs).expect("strs must pass");

    let ok = tree.node_by_path("/ok@8000").expect("ok node");
    validate(&CHECK_BINDING, &tree, ok).expect("ok node must pass");
}

#[test]
fn validate_rejects_bool_with_value() {
    let tree = compile_registry();
    let node = tree.node_by_path("/flag@7000").expect("node");

    let err = validate(&CHECK_BINDING, &tree, node)
        .expect_err("boolean with a value must fail");
    assert!(matches!(
        err,
        DtError::InvalidProperty { prop, .. } if prop == "flag"
    ));
}

#[test]
fn validate_rejects_unterminated_string_list() {
    let mut tree = compile_registry();
    let node = tree.node_by_path("/strs@6000").expect("strs node");
    tree.set_prop(node, "names", PropValue::Bytes(b"alpha\0beta".to_vec()))
        .expect("break names");

    let err = validate(&CHECK_BINDING, &tree, node)
        .expect_err("unterminated string list must fail");
    assert!(matches!(
        err,
        DtError::InvalidProperty { ref prop, .. } if prop == "names"
    ));
    assert!(err.to_string().contains("/strs@6000"));
}
