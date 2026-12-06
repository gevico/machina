//! Tests for the boot-protocol layer of the platform crate.

use std::path::Path;

use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_platform::enabled_cpus;
use machina_platform::run_boot;
use machina_platform::select_boot_cpu;
use machina_platform::BootOptions;
use machina_platform::BootProtocolId;
use machina_platform::BootState;
use machina_platform::PlatformError;

const FIXTURES: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/platform/boot");

fn tree(name: &str) -> DeviceTree {
    let file = format!("{FIXTURES}/{name}.dts");
    let input = DtsInput {
        file: Path::new(&file),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile dts");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

#[test]
fn protocol_defaults_to_elf() {
    let tree = tree("default");
    assert_eq!(
        BootProtocolId::from_tree(&tree).unwrap(),
        BootProtocolId::Elf
    );
    assert_eq!(BootProtocolId::DEFAULT.name(), "elf");
}

#[test]
fn protocol_is_read_from_the_tree() {
    let tree = tree("protocol-fw-dynamic");
    assert_eq!(
        BootProtocolId::from_tree(&tree).unwrap(),
        BootProtocolId::RiscvFwDynamic
    );
}

#[test]
fn every_protocol_name_parses_back() {
    for id in BootProtocolId::ALL {
        assert_eq!(BootProtocolId::parse(id.name()).unwrap(), id);
    }
}

#[test]
fn unknown_protocol_is_an_error_naming_the_value() {
    let err = BootProtocolId::from_tree(&tree("protocol-bogus")).unwrap_err();
    assert!(
        matches!(&err, PlatformError::UnknownBootProtocol { value }
            if value == "bogus-boot"),
        "{err:?}"
    );
    let text = err.to_string();
    assert!(text.contains("bogus-boot"), "{text}");
    assert!(text.contains("riscv-fw-dynamic"), "{text}");
}

#[test]
fn enabled_cpus_skip_disabled_ones_in_tree_order() {
    let cpus = enabled_cpus(&tree("default")).unwrap();
    let paths: Vec<&str> = cpus.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, ["/cpus/cpu@0", "/cpus/cpu@1"]);
    assert_eq!(cpus[1].index, 1);
}

#[test]
fn boot_cpu_defaults_to_the_first_enabled_cpu() {
    let cpu = select_boot_cpu(&tree("default")).unwrap();
    assert_eq!((cpu.index, cpu.path.as_str()), (0, "/cpus/cpu@0"));

    let cpu = select_boot_cpu(&tree("cpu-first-disabled")).unwrap();
    assert_eq!((cpu.index, cpu.path.as_str()), (0, "/cpus/cpu@1"));
}

#[test]
fn boot_cpu_property_selects_the_cpu() {
    let cpu = select_boot_cpu(&tree("cpu-second")).unwrap();
    assert_eq!((cpu.index, cpu.path.as_str()), (1, "/cpus/cpu@1"));
}

#[test]
fn disabled_boot_cpu_is_an_error_naming_it() {
    let err = select_boot_cpu(&tree("cpu-disabled")).unwrap_err();
    assert!(
        matches!(&err, PlatformError::DisabledBootCpu { node }
            if node == "/cpus/cpu@2"),
        "{err:?}"
    );
    assert!(err.to_string().contains("/cpus/cpu@2"), "{err}");
}

#[test]
fn boot_cpu_that_is_not_a_cpu_is_an_error_naming_it() {
    let err = select_boot_cpu(&tree("cpu-not-a-cpu")).unwrap_err();
    assert!(
        matches!(&err, PlatformError::UnknownBootCpu { reference }
            if reference == "/memory@80000000"),
        "{err:?}"
    );
}

#[test]
fn boot_state_starts_with_every_cpu_off() {
    let state = BootState::all_off(3);
    assert_eq!(state.cpus.len(), 3);
    assert!(state
        .cpus
        .iter()
        .all(|c| c.power == machina_platform::CpuPower::Off));
}

#[test]
fn protocols_without_an_implementation_report_it() {
    use machina_memory::region::MemoryRegion;
    use machina_memory::AddressSpace;

    let tree = tree("protocol-fw-dynamic");
    let space = AddressSpace::new(MemoryRegion::container("root", 0x1000));
    let options = BootOptions::new(select_boot_cpu(&tree).unwrap());
    let err = run_boot(&tree, &space, &options).unwrap_err();
    assert!(
        matches!(&err, PlatformError::BootProtocolUnavailable { protocol }
            if *protocol == "riscv-fw-dynamic"),
        "{err:?}"
    );
}
