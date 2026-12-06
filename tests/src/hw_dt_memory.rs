//! Tests for the devicetree drivers of SRAM and ROM memory nodes.

use machina_core::address::GPA;
use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_hw_core::bus::SysBus;
use machina_hw_core::dt::{DriverRegistry, DtBuild, NoBackends};
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MemoryRegion;

const MEMORY_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/memory.dts");

const SRAM0_BASE: u64 = 0x2000_0000;
const SRAM0_SIZE: u64 = 0x1000;
const SRAM1_BASE: u64 = 0x2010_0000;
const SRAM1_SIZE: u64 = 0x2000;
const ROM_BASE: u64 = 0x1000;
const ROM_SIZE: u64 = 0x2000;

fn compile_fixture(source: &str) -> DeviceTree {
    let input = DtsInput {
        file: std::path::Path::new(source),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile memory fixture");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

/// Runs all three build phases on the fixture and hands the machine to `f`.
fn with_machine(f: impl FnOnce(&mut AddressSpace, &DtBuild<'_>)) {
    let tree = compile_fixture(MEMORY_DTS);
    let mut registry = DriverRegistry::new();
    registry
        .add(machina_hw_misc::dt::dt_drivers())
        .expect("register memory drivers");
    let mut sysbus = SysBus::new("sysbus0");
    let build = DtBuild::probe_all(&tree, &registry, &mut sysbus, &NoBackends)
        .expect("probe");
    build.connect_all(&mut sysbus).expect("connect");
    let root = MemoryRegion::container("root", 0x1_0000_0000_0000);
    let mut aspace = AddressSpace::new(root);
    build
        .post_build_all(&mut sysbus, &mut aspace)
        .expect("post-build");
    f(&mut aspace, &build);
}

fn round_trip(aspace: &AddressSpace, addr: u64) {
    aspace.write(GPA::new(addr), 4, 0xa5a5_5a5a);
    assert_eq!(aspace.read(GPA::new(addr), 4), 0xa5a5_5a5a);
}

#[test]
fn every_sram_entry_is_ram() {
    with_machine(|aspace, _build| {
        for (base, size) in [(SRAM0_BASE, SRAM0_SIZE), (SRAM1_BASE, SRAM1_SIZE)]
        {
            assert!(aspace.is_mapped(GPA::new(base), 4));
            round_trip(aspace, base);
            round_trip(aspace, base + size - 4);
        }
    });
}

#[test]
fn reads_outside_every_window_are_unmapped() {
    with_machine(|aspace, _build| {
        for addr in [
            0,
            ROM_BASE - 4,
            ROM_BASE + ROM_SIZE,
            SRAM0_BASE - 4,
            SRAM0_BASE + SRAM0_SIZE,
            SRAM1_BASE - 4,
            SRAM1_BASE + SRAM1_SIZE,
        ] {
            assert!(!aspace.is_mapped(GPA::new(addr), 4), "{addr:#x}");
            aspace.write(GPA::new(addr), 4, 0xffff_ffff);
            assert_eq!(aspace.read(GPA::new(addr), 4), 0, "{addr:#x}");
        }
    });
}

#[test]
fn rom_ignores_guest_writes() {
    with_machine(|aspace, _build| {
        for addr in [ROM_BASE, ROM_BASE + ROM_SIZE - 4] {
            assert!(aspace.is_mapped(GPA::new(addr), 4));
            let before = aspace.read(GPA::new(addr), 4);
            aspace.write(GPA::new(addr), 4, 0xdead_beef);
            assert_eq!(aspace.read(GPA::new(addr), 4), before);
        }
    });
}
