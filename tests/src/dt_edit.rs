//! Tests for machina-dt tree editing and serialisation.

use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtError;
use machina_dt::DtsInput;
use machina_dt::NodeId;
use machina_dt::PropValue;

const TREE_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/tree.dts");
const ADDRESS_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/address.dts");

fn compile_fixture(path: &str) -> DeviceTree {
    let file = std::path::Path::new(path);
    let input = DtsInput {
        file,
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile fixture");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn tree() -> DeviceTree {
    compile_fixture(TREE_DTS)
}

fn collect_nodes(tree: &DeviceTree, node: NodeId, out: &mut Vec<NodeId>) {
    out.push(node);
    for child in tree.children(node).expect("children") {
        collect_nodes(tree, *child, out);
    }
}

#[test]
fn set_prop_round_trips_every_value_variant() {
    let mut tree = tree();
    let misc = tree.node_by_path("/misc").expect("misc node");

    tree.set_prop(misc, "empty-prop", PropValue::Empty)
        .expect("set empty property");
    tree.set_prop(misc, "bool-prop", PropValue::Bool(true))
        .expect("set bool property");
    tree.set_prop(misc, "u32-prop", PropValue::U32(0xdead_beef))
        .expect("set u32 property");
    tree.set_prop(misc, "u64-prop", PropValue::U64(0x0102_0304_0506_0708))
        .expect("set u64 property");
    tree.set_prop(misc, "str-prop", PropValue::Str(String::from("machina")))
        .expect("set string property");
    tree.set_prop(
        misc,
        "strs-prop",
        PropValue::Strs(vec![
            String::from("alpha"),
            String::from("beta"),
            String::from("gamma"),
        ]),
    )
    .expect("set string list property");
    tree.set_prop(misc, "bytes-prop", PropValue::Bytes(vec![0x01, 0x02, 0xff]))
        .expect("set bytes property");
    tree.set_prop(misc, "u32list-prop", PropValue::U32List(vec![1, 2, 3]))
        .expect("set u32 list property");
    tree.set_prop(
        misc,
        "u64list-prop",
        PropValue::U64List(vec![0x1_0000_0000, 5]),
    )
    .expect("set u64 list property");

    let tree =
        DeviceTree::from_dtb(&tree.to_dtb()).expect("parse round-tripped tree");
    let misc = tree.node_by_path("/misc").expect("misc node");

    assert!(tree.property(misc, "empty-prop").unwrap().is_empty());
    assert!(tree.get_bool(misc, "bool-prop"));
    assert_eq!(tree.get_u32(misc, "u32-prop").unwrap(), 0xdead_beef);
    assert_eq!(
        tree.get_u64(misc, "u64-prop").unwrap(),
        0x0102_0304_0506_0708
    );
    assert_eq!(tree.get_str(misc, "str-prop").unwrap(), "machina");
    assert_eq!(
        tree.get_strs(misc, "strs-prop").unwrap(),
        ["alpha", "beta", "gamma"]
    );
    assert_eq!(
        tree.get_bytes(misc, "bytes-prop").unwrap(),
        [0x01, 0x02, 0xff].as_slice()
    );
    assert_eq!(tree.get_u32_list(misc, "u32list-prop").unwrap(), [1, 2, 3]);
    // A U64 list serialises as high/low u32 cell pairs.
    assert_eq!(
        tree.get_u32_list(misc, "u64list-prop").unwrap(),
        [1, 0, 0, 5]
    );
}

#[test]
fn set_prop_replaces_and_removes_existing_properties() {
    let mut tree = tree();
    let misc = tree.node_by_path("/misc").expect("misc node");
    // tree.dts defines names = "alpha", "beta" and an empty flag property.
    tree.set_prop(misc, "names", PropValue::Str(String::from("gamma")))
        .expect("replace names");
    tree.set_prop(misc, "flag", PropValue::Bool(false))
        .expect("remove flag");

    let tree =
        DeviceTree::from_dtb(&tree.to_dtb()).expect("parse round-tripped tree");
    let misc = tree.node_by_path("/misc").expect("misc node");

    // The replacement is a single property carrying only the new value.
    assert_eq!(tree.get_str(misc, "names").unwrap(), "gamma");
    assert_eq!(tree.get_bytes(misc, "names").unwrap(), "gamma\0".as_bytes());
    assert!(tree.property(misc, "flag").is_err());
}

#[test]
fn set_status_disabled_survives_round_trip() {
    let mut tree = tree();
    let uart = tree.node_by_label("uart0").expect("uart0 label");
    assert!(tree.is_enabled(uart));

    tree.set_status(uart, "disabled").expect("set status");

    let tree =
        DeviceTree::from_dtb(&tree.to_dtb()).expect("parse round-tripped tree");
    let uart = tree.node_by_label("uart0").expect("uart0 label");
    assert_eq!(tree.get_str(uart, "status").unwrap(), "disabled");
    assert!(!tree.is_enabled(uart));
}

#[test]
fn remove_node_drops_subtree_and_all_lookups() {
    let mut tree = tree();
    let cpus = tree.node_by_path("/cpus").expect("cpus node");
    let clk = tree.node_by_label("clk24").expect("clk24 label");
    let uart = tree.node_by_label("uart0").expect("uart0 label");
    let clk_phandle = tree.get_u32_list(uart, "clocks").unwrap()[0];

    tree.remove_node(clk).expect("remove clock");
    // Identifiers from before a removal are invalid, so re-fetch cpus.
    let cpus = tree.node_by_path("/cpus").expect("cpus node");
    tree.remove_node(cpus).expect("remove cpus");

    let tree =
        DeviceTree::from_dtb(&tree.to_dtb()).expect("parse round-tripped tree");
    assert!(tree.node_by_path("/cpus").is_none());
    assert!(tree.node_by_path("/cpus/cpu@0").is_none());
    assert!(tree.node_by_path("/clock").is_none());
    assert!(tree.node_by_label("clk24").is_none());
    assert!(tree.node_by_phandle(clk_phandle).is_none());

    // Sibling nodes and their subtrees are untouched.
    let uart = tree.node_by_path("/uart@9000").expect("uart node");
    assert_eq!(tree.get_str(uart, "status").unwrap(), "okay");
    assert!(tree.node_by_path("/misc").is_some());
}

#[test]
fn to_dts_renders_edited_property() {
    let mut tree = tree();
    let misc = tree.node_by_path("/misc").expect("misc node");
    tree.set_prop(misc, "test-string", PropValue::Str(String::from("edited")))
        .expect("set property");

    let dts = tree.to_dts().expect("render dts");
    assert!(dts.contains("test-string"), "missing property in {dts}");
    assert!(dts.contains("edited"), "missing value in {dts}");
}

#[test]
fn foreign_and_root_node_ids_are_rejected() {
    let mut small = tree();
    let big = compile_fixture(ADDRESS_DTS);

    // Take a node from the larger tree; its index cannot exist in the
    // smaller one, so lookups through it must fail.
    let mut big_nodes = Vec::new();
    collect_nodes(&big, big.root(), &mut big_nodes);
    let mut small_nodes = Vec::new();
    collect_nodes(&small, small.root(), &mut small_nodes);
    let foreign = *big_nodes
        .iter()
        .max_by_key(|node| node.index())
        .expect("foreign node");
    assert!(
        foreign.index() >= small_nodes.len(),
        "foreign node must be out of range of the smaller tree"
    );

    let err = small
        .set_prop(foreign, "prop", PropValue::U32(1))
        .unwrap_err();
    assert!(
        matches!(err, DtError::NodeNotFound(_)),
        "expected NodeNotFound from set_prop, got {err}"
    );

    let err = small.remove_node(foreign).unwrap_err();
    assert!(
        matches!(err, DtError::NodeNotFound(_)),
        "expected NodeNotFound from remove_node, got {err}"
    );

    let err = small.remove_node(small.root()).unwrap_err();
    assert!(
        matches!(err, DtError::InvalidValue { .. }),
        "expected InvalidValue from removing the root, got {err}"
    );
}
