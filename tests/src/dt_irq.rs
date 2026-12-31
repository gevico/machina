//! Tests for machina-dt interrupt specifier resolution.

use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtError;
use machina_dt::DtsInput;
use machina_dt::IrqSpec;

const IRQ_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/irq.dts");

fn compile_irq() -> DeviceTree {
    let file = std::path::Path::new(IRQ_DTS);
    let input = DtsInput {
        file,
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile fixtures/dt/irq.dts");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

#[test]
fn interrupts_inherits_root_interrupt_parent() {
    let tree = compile_irq();
    let plic = tree
        .node_by_path("/interrupt-controller@ff000000")
        .expect("plic node");

    let device = tree.node_by_path("/device@1000").expect("device node");
    assert_eq!(
        tree.interrupts(device).unwrap(),
        [
            IrqSpec {
                controller: plic,
                cells: vec![10],
            },
            IrqSpec {
                controller: plic,
                cells: vec![11],
            },
        ],
    );
}

#[test]
fn child_inherits_bus_interrupt_parent() {
    let tree = compile_irq();
    let gic = tree
        .node_by_path("/interrupt-controller@fd000000")
        .expect("gic node");
    let plic = tree
        .node_by_path("/interrupt-controller@ff000000")
        .expect("plic node");

    let device = tree
        .node_by_path("/gic-bus/device@2000")
        .expect("bus device");
    assert_eq!(
        tree.interrupts(device).unwrap(),
        [IrqSpec {
            controller: gic,
            cells: vec![0, 5, 4],
        }],
    );
    // The bus override must win over the root's interrupt-parent.
    assert_ne!(gic, plic);
}

#[test]
fn interrupts_extended_wins_over_interrupts() {
    let tree = compile_irq();
    let plic = tree
        .node_by_path("/interrupt-controller@ff000000")
        .expect("plic node");
    let gic = tree
        .node_by_path("/interrupt-controller@fd000000")
        .expect("gic node");

    let device = tree.node_by_path("/dual@3000").expect("dual device");
    // The device also carries `interrupts = <3>`; the extended property
    // must take precedence and the plain property must be ignored.
    assert_eq!(
        tree.interrupts(device).unwrap(),
        [
            IrqSpec {
                controller: plic,
                cells: vec![7],
            },
            IrqSpec {
                controller: gic,
                cells: vec![0, 9, 4],
            },
        ],
    );
}

#[test]
fn interrupts_length_not_multiple_of_cells_errors() {
    let tree = compile_irq();

    let device = tree
        .node_by_path("/bad-width@4000")
        .expect("bad-width device");
    // Two cells cannot fill the gic's three-cell interrupt specifier.
    let err = tree.interrupts(device).unwrap_err();
    assert!(
        matches!(&err, DtError::InvalidValue { name, .. }
            if name == "interrupts"),
        "expected InvalidValue for interrupts, got {err}"
    );
}

#[test]
fn interrupt_parent_without_cells_errors() {
    let tree = compile_irq();

    let device = tree
        .node_by_path("/bad-parent@5000")
        .expect("bad-parent device");
    // plain-node has no `#interrupt-cells` property.
    let err = tree.interrupts(device).unwrap_err();
    assert!(
        matches!(&err, DtError::PropertyNotFound { name, .. }
            if name == "#interrupt-cells"),
        "expected PropertyNotFound for #interrupt-cells, got {err}"
    );
}

#[test]
fn node_without_interrupts_returns_empty() {
    let tree = compile_irq();

    let device = tree.node_by_path("/quiet@6000").expect("quiet device");
    assert!(tree.interrupts(device).unwrap().is_empty());
}
