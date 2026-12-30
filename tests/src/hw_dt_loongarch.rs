//! Tests for the devicetree drivers of LoongArch CPUs and their
//! interrupt controller.

use std::any::Any;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use machina_core::address::GPA;
use machina_core::machine::NetdevOpts;
use machina_dt::{compile, DeviceTree, DtsInput, PropValue};
use machina_guest_loongarch::loongarch::cpu::LoongArchCpu;
use machina_guest_loongarch::loongarch::csr::{
    CRMD_DA, CRMD_IE, CSR_CPUID, CSR_CRMD, CSR_ECFG,
};
use machina_hw_core::block::BlockBackend;
use machina_hw_core::bus::{SysBus, SysBusMapping};
use machina_hw_core::chardev::CharFrontend;
use machina_hw_core::dt::{
    DriverRegistry, DtBackends, DtBuild, DtDevice, DtError, NoBackends,
    PowerHandle, PowerRequest,
};
use machina_hw_firmware::keys;
use machina_hw_intc::dt::LiointcDt;
use machina_hw_loongarch::dt::{
    EiointcDt, LoongArchCpuDt, LoongArchCpuIcDt, LoongArchIpiDt,
    LoongArchTestFinisherDt, PchMsiDt, PchPicDt,
};
use machina_hw_loongarch::interrupt::{
    LoongArchInterruptCascade, LOONGARCH_DEVICE_HWI,
};
use machina_hw_loongarch::test_finisher::{
    TEST_FINISHER_FAIL, TEST_FINISHER_PASS,
};
use machina_hw_rtc::dt::Ls7aRtcDt;
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MemoryRegion;
use machina_platform::{
    build_machine, driver_registry, CliFixups, HwRoot, Machine, MachineOptions,
    RuntimeBackends,
};

const HWI1: u64 = 1 << 3;

const PLATFORM: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../platform");

const EIOINTC: &str = "/eiointc@2000000";
const PCH_PIC: &str = "/platic@10000000";
const PCH_MSI: &str = "/msi@2ff00000";

const IPI: &str = "/ipi@1000000";

const IPI_BASE: u64 = 0x0100_0000;
const EIOINTC_BASE: u64 = 0x0200_0000;
const PCH_PIC_BASE: u64 = 0x1000_0000;
const PCH_MSI_BASE: u64 = 0x2ff0_0000;

/// Register offsets of the EIOINTC.
const EIO_IPMAP: u64 = 0xc0;
const EIO_ENABLE: u64 = 0x200;
const EIO_COREMAP: u64 = 0x800;

/// Register offsets of the PCH-PIC.
const PCH_INT_MASK: u64 = 0x20;
const PCH_HTMSI_VEC: u64 = 0x200;

/// Register offsets of the IPI block, and the ECFG bit of its interrupt.
const IPI_CORE_EN: u64 = 0x04;
const IPI_CORE_CLEAR: u64 = 0x0c;
const IPI_SEND: u64 = 0x40;
const ECFG_IPI: u64 = 1 << 12;

/// Trigger type cell of a level, active high source.
const LEVEL_HIGH: u32 = 4;

const CPU_DTS: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dt/loongarch_cpu.dts");
const CPUIC_MISSING_DTS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/dt/loongarch_cpuic_missing.dts"
);
const CPUIC_NOCPU_DTS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/dt/loongarch_cpuic_nocpu.dts"
);

fn compile_fixture(source: &str) -> DeviceTree {
    let input = DtsInput {
        file: std::path::Path::new(source),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile loongarch fixture");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn registry() -> DriverRegistry {
    let mut registry = DriverRegistry::new();
    registry
        .add(machina_hw_loongarch::dt::dt_drivers())
        .expect("register loongarch drivers");
    registry
}

fn probe<'t>(tree: &'t DeviceTree) -> Result<DtBuild<'t>, DtError> {
    let mut sysbus = SysBus::new("sysbus0");
    DtBuild::probe_all(tree, &registry(), &mut sysbus, &RuntimeBackends::new())
}

/// Returns the device probed for `path` as its concrete type.
fn device_at<T: DtDevice>(
    build: &DtBuild<'_>,
    tree: &DeviceTree,
    path: &str,
) -> Arc<T> {
    let node = tree.node_by_path(path).expect("node");
    let instance = build
        .instances()
        .iter()
        .find(|instance| instance.node == node)
        .unwrap_or_else(|| panic!("no instance for {path}"));
    let any: Arc<dyn Any + Send + Sync> = instance.device.clone();
    any.downcast::<T>()
        .unwrap_or_else(|_| panic!("{path} has another device type"))
}

/// Lets the CPU take hardware interrupt 1.
fn enable_hwi1(cpu: &Arc<Mutex<LoongArchCpu>>) {
    let mut cpu = cpu.lock().unwrap();
    cpu.csr_write(CSR_CRMD, CRMD_DA | CRMD_IE);
    cpu.csr_write(CSR_ECFG, HWI1);
}

fn pending(cpu: &Arc<Mutex<LoongArchCpu>>) -> Option<u32> {
    cpu.lock().unwrap().pending_interrupt_line()
}

#[test]
fn both_cpu_compatibles_probe_with_their_core_id() {
    let tree = compile_fixture(CPU_DTS);
    let build = probe(&tree).expect("probe");

    // Two enabled CPUs and the controller; the disabled CPU has none.
    assert_eq!(build.instances().len(), 3);
    for (path, id) in [("/cpus/cpu@0", 0u32), ("/cpus/cpu@1", 1)] {
        let cpu: Arc<LoongArchCpuDt> = device_at(&build, &tree, path);
        assert_eq!(cpu.cpu_id(), id);
        let cpuid = cpu.cpu().lock().unwrap().csr_read(CSR_CPUID);
        assert_eq!(cpuid, u64::from(id));
    }
}

#[test]
fn cpu_interrupt_controller_registers_one_domain_for_its_node() {
    let tree = compile_fixture(CPU_DTS);
    let build = probe(&tree).expect("probe");

    let cpuic = tree.node_by_path("/cpuic").expect("cpuic node");
    assert_eq!(build.irq_domains().len(), 1);
    assert!(build.irq_domains().contains_key(&cpuic));

    let device: Arc<LoongArchCpuIcDt> = device_at(&build, &tree, "/cpuic");
    assert_eq!(device.cpu_ids(), [0, 1]);
}

#[test]
fn domain_line_reaches_a_hardware_pin_of_the_boot_cpu() {
    let tree = compile_fixture(CPU_DTS);
    let build = probe(&tree).expect("probe");
    let cpu0: Arc<LoongArchCpuDt> = device_at(&build, &tree, "/cpus/cpu@0");
    let cpu1: Arc<LoongArchCpuDt> = device_at(&build, &tree, "/cpus/cpu@1");
    enable_hwi1(&cpu0.cpu());
    enable_hwi1(&cpu1.cpu());

    let cpuic = tree.node_by_path("/cpuic").expect("cpuic node");
    let domain = &build.irq_domains()[&cpuic];
    // Cell 3 is interrupt number 3 of the CPU, the ESTAT bit of HWI1.
    let line = domain.map(&[3]).expect("map hwi 1");
    assert_eq!(line.irq_num(), 1);

    line.raise();
    assert_eq!(pending(&cpu0.cpu()), Some(3));
    assert_eq!(pending(&cpu1.cpu()), None);
    line.lower();
    assert_eq!(pending(&cpu0.cpu()), None);

    // The software interrupts and anything past HWI7 are no pins.
    for cells in [&[][..], &[3, 2][..], &[1][..], &[10][..]] {
        match domain.map(cells) {
            Err(DtError::InvalidProperty { node, prop, .. }) => {
                assert_eq!(node, "/cpuic");
                assert_eq!(prop, "interrupts");
            }
            other => {
                panic!("unexpected result for {cells:?}: {:?}", other.err())
            }
        }
    }
}

#[test]
fn eiointc_hardware_line_reaches_the_cpu_the_cascade_selects() {
    let tree = compile_fixture(CPU_DTS);
    let build = probe(&tree).expect("probe");
    let cpu0: Arc<LoongArchCpuDt> = device_at(&build, &tree, "/cpus/cpu@0");
    let cpu1: Arc<LoongArchCpuDt> = device_at(&build, &tree, "/cpus/cpu@1");
    enable_hwi1(&cpu0.cpu());
    enable_hwi1(&cpu1.cpu());

    let cpuic: Arc<LoongArchCpuIcDt> = device_at(&build, &tree, "/cpuic");
    let cascade = LoongArchInterruptCascade::new("dt-cascade", 2);
    cpuic.connect_cascade(&cascade, LOONGARCH_DEVICE_HWI);

    // The EIOINTC, not the tree, picks the core: route one source to each.
    cascade.route_eio_irq_to_cpu_hwi(5, 1, LOONGARCH_DEVICE_HWI);
    cascade.route_eio_irq_to_cpu_hwi(6, 0, LOONGARCH_DEVICE_HWI);
    let eiointc = cascade.eiointc();

    eiointc.set_irq(5, true);
    assert_eq!(pending(&cpu0.cpu()), None);
    assert_eq!(pending(&cpu1.cpu()), Some(3));
    cascade.ack_eiointc(1, 5);
    eiointc.set_irq(5, false);
    assert_eq!(pending(&cpu1.cpu()), None);

    eiointc.set_irq(6, true);
    assert_eq!(pending(&cpu0.cpu()), Some(3));
    assert_eq!(pending(&cpu1.cpu()), None);
}

#[test]
fn cpu_list_naming_an_unresolved_phandle_is_rejected() {
    let tree = compile_fixture(CPUIC_MISSING_DTS);
    match probe(&tree) {
        Err(DtError::InvalidProperty { node, prop, reason }) => {
            assert_eq!(node, "/cpuic");
            assert_eq!(prop, "cpus");
            assert!(reason.contains("0x99"), "{reason}");
        }
        other => panic!("unexpected result: {:?}", other.err()),
    }
}

#[test]
fn cpu_list_naming_a_node_without_a_cpu_is_rejected() {
    let tree = compile_fixture(CPUIC_NOCPU_DTS);
    match probe(&tree) {
        Err(DtError::Device { node, reason }) => {
            assert_eq!(node, "/cpuic");
            assert!(reason.contains("/scratch"), "{reason}");
        }
        other => panic!("unexpected result: {:?}", other.err()),
    }
}

/// Compiles the reference board source the machine is assembled from.
fn board_tree() -> DeviceTree {
    let root = std::path::Path::new(PLATFORM);
    let board = root.join("boards/machina/loongarch64-ref/loongarch64-ref.dts");
    let dts_dir = root.join("dts");
    let include = root.join("dts/include");
    let input = DtsInput {
        file: &board,
        fragments: &[],
        include_dirs: &[dts_dir.as_path(), include.as_path()],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile the board source");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

/// Probes, connects and realizes the machine the tree describes.
fn assemble<'t>(tree: &'t DeviceTree) -> (DtBuild<'t>, SysBus, AddressSpace) {
    let mut sysbus = SysBus::new("sysbus0");
    let build = DtBuild::probe_all(
        tree,
        &registry(),
        &mut sysbus,
        &RuntimeBackends::new(),
    )
    .expect("probe");
    build.connect_all(&mut sysbus).expect("connect");
    let mut space =
        AddressSpace::new(MemoryRegion::container("root", 0x1_0000_0000));
    build
        .post_build_all(&mut sysbus, &mut space)
        .expect("post-build");
    (build, sysbus, space)
}

fn mapping_of(sysbus: &SysBus, owner: &str) -> SysBusMapping {
    let mappings = sysbus.mappings();
    let found: Vec<&SysBusMapping> = mappings
        .iter()
        .filter(|mapping| mapping.owner == owner)
        .collect();
    assert_eq!(found.len(), 1, "{owner}: {found:?}");
    found[0].clone()
}

/// Sets the `reg` window of `path` to `size` bytes at `base`.
fn set_window(tree: &mut DeviceTree, path: &str, base: u64, size: u64) {
    let node = tree.node_by_path(path).expect("node");
    let cells = vec![
        (base >> 32) as u32,
        base as u32,
        (size >> 32) as u32,
        size as u32,
    ];
    tree.set_prop(node, "reg", PropValue::U32List(cells))
        .expect("set reg");
}

fn set_u32(tree: &mut DeviceTree, path: &str, prop: &str, value: u32) {
    let node = tree.node_by_path(path).expect("node");
    tree.set_prop(node, prop, PropValue::U32(value))
        .expect("set property");
}

fn cpus(
    build: &DtBuild<'_>,
    tree: &DeviceTree,
    count: u32,
) -> Vec<Arc<Mutex<LoongArchCpu>>> {
    (0..count)
        .map(|id| {
            let path = format!("/cpus/cpu@{id}");
            let cpu: Arc<LoongArchCpuDt> = device_at(build, tree, &path);
            enable_hwi1(&cpu.cpu());
            cpu.cpu()
        })
        .collect()
}

fn pending_cores(cpus: &[Arc<Mutex<LoongArchCpu>>]) -> Vec<usize> {
    (0..cpus.len())
        .filter(|id| pending(&cpus[*id]).is_some())
        .collect()
}

/// Steers EIOINTC vector `vector` to core `core` on pin HWI1.
fn route_vector(space: &AddressSpace, vector: u64, core: u64) {
    let word = vector / 32;
    space.write(GPA::new(EIOINTC_BASE + EIO_IPMAP + word), 1, 1 << 1);
    space.write(GPA::new(EIOINTC_BASE + EIO_COREMAP + vector), 1, 1 << core);
    let enable = GPA::new(EIOINTC_BASE + EIO_ENABLE + word * 4);
    let old = space.read(enable, 4);
    space.write(enable, 4, old | 1 << (vector % 32));
}

#[test]
fn external_controllers_map_at_their_devicetree_addresses() {
    let tree = board_tree();
    let (build, sysbus, _space) = assemble(&tree);

    for (path, owner, base, size) in [
        (EIOINTC, "eiointc@2000000", EIOINTC_BASE, 0x1_0000),
        (PCH_PIC, "platic@10000000", PCH_PIC_BASE, 0x400),
        (PCH_MSI, "msi@2ff00000", PCH_MSI_BASE, 0x8),
        (IPI, "ipi@1000000", IPI_BASE, 0x100),
    ] {
        let mapping = mapping_of(&sysbus, owner);
        assert_eq!(mapping.base, GPA::new(base), "{path}");
        assert_eq!(mapping.size, size, "{path}");
    }

    // The CPU controller and the three external ones serve interrupts.
    for path in ["/cpuic", EIOINTC, PCH_PIC, PCH_MSI] {
        let node = tree.node_by_path(path).expect("node");
        assert!(build.irq_domains().contains_key(&node), "{path}");
    }
    let _: Arc<EiointcDt> = device_at(&build, &tree, EIOINTC);
    let _: Arc<PchPicDt> = device_at(&build, &tree, PCH_PIC);
    let _: Arc<PchMsiDt> = device_at(&build, &tree, PCH_MSI);

    // The IPI block has no interrupt line, only a mailbox per core.
    let ipi: Arc<LoongArchIpiDt> = device_at(&build, &tree, IPI);
    assert_eq!(ipi.cpu_ids(), [0, 1, 2, 3]);
    let node = tree.node_by_path(IPI).expect("ipi node");
    assert!(!build.irq_domains().contains_key(&node));
}

#[test]
fn pch_pic_source_reaches_the_core_the_coremap_selects() {
    let tree = board_tree();
    let (build, _sysbus, space) = assemble(&tree);
    let cores = cpus(&build, &tree, 4);

    // A device on the PCH-PIC resolves its line through the domain.
    let pic = tree.node_by_path(PCH_PIC).expect("pic node");
    let line = build.irq_domains()[&pic]
        .map(&[6, LEVEL_HIGH])
        .expect("map source 6");
    assert_eq!(line.irq_num(), 6);

    // Output 9 of the PCH-PIC is EIOINTC vector 9, as pic-base-vec is 0.
    space.write(GPA::new(PCH_PIC_BASE + PCH_HTMSI_VEC + 6), 1, 9);
    space.write(GPA::new(PCH_PIC_BASE + PCH_INT_MASK), 8, 0);

    for core in [1, 3, 0] {
        route_vector(&space, 9, core);
        line.raise();
        assert_eq!(pending_cores(&cores), [core as usize], "core {core}");
        line.lower();
        assert!(pending_cores(&cores).is_empty(), "core {core} lowered");
    }
}

#[test]
fn pch_pic_base_vector_comes_from_the_devicetree() {
    let mut tree = board_tree();
    set_u32(&mut tree, PCH_PIC, "loongson,pic-base-vec", 16);
    let (build, _sysbus, space) = assemble(&tree);
    let cores = cpus(&build, &tree, 4);

    let pic = tree.node_by_path(PCH_PIC).expect("pic node");
    let line = build.irq_domains()[&pic]
        .map(&[6, LEVEL_HIGH])
        .expect("map source 6");
    space.write(GPA::new(PCH_PIC_BASE + PCH_HTMSI_VEC + 6), 1, 9);
    space.write(GPA::new(PCH_PIC_BASE + PCH_INT_MASK), 8, 0);

    // Output 9 now lands on vector 16 + 9, so vector 9 sees nothing.
    route_vector(&space, 9, 2);
    line.raise();
    assert!(pending_cores(&cores).is_empty());
    route_vector(&space, 25, 2);
    assert_eq!(pending_cores(&cores), [2]);
}

#[test]
fn pch_msi_doorbell_reaches_the_core_the_coremap_selects() {
    let tree = board_tree();
    let (build, _sysbus, space) = assemble(&tree);
    let cores = cpus(&build, &tree, 4);

    // The default doorbell starts at vector 32 and has 224 vectors.
    route_vector(&space, 35, 3);
    space.write(GPA::new(PCH_MSI_BASE), 4, 35);
    assert_eq!(pending_cores(&cores), [3]);

    // A vector below the doorbell range signals nothing.
    let msi: Arc<PchMsiDt> = device_at(&build, &tree, PCH_MSI);
    msi.msi().reset_runtime();
    assert!(pending_cores(&cores).is_empty());
    route_vector(&space, 5, 1);
    space.write(GPA::new(PCH_MSI_BASE), 4, 5);
    assert!(pending_cores(&cores).is_empty());
}

#[test]
fn pch_msi_range_comes_from_the_devicetree() {
    let mut tree = board_tree();
    set_u32(&mut tree, PCH_MSI, "loongson,msi-base-vec", 64);
    set_u32(&mut tree, PCH_MSI, "loongson,msi-num-vecs", 8);
    let (build, _sysbus, space) = assemble(&tree);
    let cores = cpus(&build, &tree, 4);

    let msi = tree.node_by_path(PCH_MSI).expect("msi node");
    let domain = &build.irq_domains()[&msi];
    assert!(domain.map(&[7]).is_ok());
    assert!(domain.map(&[8]).is_err());

    route_vector(&space, 66, 2);
    space.write(GPA::new(PCH_MSI_BASE), 4, 66);
    assert_eq!(pending_cores(&cores), [2]);
}

/// Lets the cores take the IPI interrupt, and enables it in each mailbox.
fn enable_ipi(cores: &[Arc<Mutex<LoongArchCpu>>], ipi: &LoongArchIpiDt) {
    for (id, cpu) in cores.iter().enumerate() {
        cpu.lock().unwrap().csr_write(CSR_ECFG, ECFG_IPI);
        ipi.ipi().mmio_write(id as u32, IPI_CORE_EN, !0);
    }
}

#[test]
fn ipi_to_core_one_raises_core_one_only() {
    let tree = board_tree();
    let (build, _sysbus, space) = assemble(&tree);
    let cores = cpus(&build, &tree, 4);
    let ipi: Arc<LoongArchIpiDt> = device_at(&build, &tree, IPI);
    enable_ipi(&cores, &ipi);

    // The window is the boot core's view; the target is in the value.
    space.write(GPA::new(IPI_BASE + IPI_SEND), 4, (1 << 16) | 3);
    assert_eq!(pending_cores(&cores), [1]);
    assert_eq!(pending(&cores[1]), Some(12));

    ipi.ipi().mmio_write(1, IPI_CORE_CLEAR, 1 << 3);
    assert!(pending_cores(&cores).is_empty());

    space.write(GPA::new(IPI_BASE + IPI_SEND), 4, (3 << 16) | 3);
    assert_eq!(pending_cores(&cores), [3]);
}

/// Marks the CPUs `ids` of the board tree as disabled, as `-smp` does.
fn disable_cores(tree: &mut DeviceTree, ids: &[u32]) {
    for id in ids {
        let node = tree.node_by_path(&format!("/cpus/cpu@{id}")).unwrap();
        tree.set_prop(node, "status", PropValue::Str(String::from("disabled")))
            .expect("disable cpu");
    }
}

/// Returns the enabled CPUs of the board among `ids`, each ready to
/// take hardware interrupt 1, in the order of `ids`.
fn enabled_cores(
    build: &DtBuild<'_>,
    tree: &DeviceTree,
    ids: &[u32],
) -> Vec<Arc<Mutex<LoongArchCpu>>> {
    ids.iter()
        .map(|id| {
            let path = format!("/cpus/cpu@{id}");
            let cpu: Arc<LoongArchCpuDt> = device_at(build, tree, &path);
            enable_hwi1(&cpu.cpu());
            cpu.cpu()
        })
        .collect()
}

#[test]
fn ipi_keeps_the_mailbox_of_a_core_that_smp_disabled() {
    let mut tree = board_tree();
    disable_cores(&mut tree, &[2, 3]);
    let (build, _sysbus, space) = assemble(&tree);
    let cores = cpus(&build, &tree, 2);
    let ipi: Arc<LoongArchIpiDt> = device_at(&build, &tree, IPI);
    assert_eq!(ipi.cpu_ids(), [0, 1]);
    // The mailbox of core 3 keeps its place behind an empty sink.
    assert_eq!(ipi.mailbox_count(), 4);
    enable_ipi(&cores, &ipi);
    ipi.ipi().mmio_write(3, IPI_CORE_EN, !0);

    // Core 3 is disabled, so its IPI reaches nothing, and core 1 is
    // intact.
    space.write(GPA::new(IPI_BASE + IPI_SEND), 4, (3 << 16) | 3);
    assert!(pending_cores(&cores).is_empty());
    space.write(GPA::new(IPI_BASE + IPI_SEND), 4, (1 << 16) | 3);
    assert_eq!(pending_cores(&cores), [1]);
}

#[test]
fn ipi_to_a_disabled_middle_core_reaches_nothing() {
    let mut tree = board_tree();
    disable_cores(&mut tree, &[1]);
    let (build, _sysbus, space) = assemble(&tree);
    let cores = enabled_cores(&build, &tree, &[0, 2, 3]);
    let ipi: Arc<LoongArchIpiDt> = device_at(&build, &tree, IPI);
    assert_eq!(ipi.cpu_ids(), [0, 2, 3]);
    assert_eq!(ipi.mailbox_count(), 4);
    for (cpu, id) in cores.iter().zip([0u32, 2, 3]) {
        cpu.lock().unwrap().csr_write(CSR_ECFG, ECFG_IPI);
        ipi.ipi().mmio_write(id, IPI_CORE_EN, !0);
    }
    ipi.ipi().mmio_write(1, IPI_CORE_EN, !0);

    space.write(GPA::new(IPI_BASE + IPI_SEND), 4, (1 << 16) | 3);
    assert!(pending_cores(&cores).is_empty());
    // The cores behind the disabled one keep their numbering.
    space.write(GPA::new(IPI_BASE + IPI_SEND), 4, (2 << 16) | 3);
    assert_eq!(pending_cores(&cores), [1]);
}

#[test]
fn eiointc_vector_routed_to_a_disabled_core_reaches_nothing() {
    let mut tree = board_tree();
    disable_cores(&mut tree, &[1]);
    let (build, _sysbus, space) = assemble(&tree);
    let cores = enabled_cores(&build, &tree, &[0, 2, 3]);
    let eiointc: Arc<EiointcDt> = device_at(&build, &tree, EIOINTC);

    route_vector(&space, 9, 1);
    eiointc.eiointc().set_irq(9, true);
    assert!(pending_cores(&cores).is_empty());
    eiointc.eiointc().set_irq(9, false);

    // Core 2 is still core 2, although core 1 is disabled.
    route_vector(&space, 9, 2);
    eiointc.eiointc().set_irq(9, true);
    assert_eq!(pending_cores(&cores), [1]);
}

#[test]
fn pch_pic_source_routed_to_a_disabled_core_reaches_nothing() {
    let mut tree = board_tree();
    disable_cores(&mut tree, &[1]);
    let (build, _sysbus, space) = assemble(&tree);
    let cores = enabled_cores(&build, &tree, &[0, 2, 3]);

    let pic = tree.node_by_path(PCH_PIC).expect("pic node");
    let line = build.irq_domains()[&pic]
        .map(&[6, LEVEL_HIGH])
        .expect("map source 6");
    space.write(GPA::new(PCH_PIC_BASE + PCH_HTMSI_VEC + 6), 1, 9);
    space.write(GPA::new(PCH_PIC_BASE + PCH_INT_MASK), 8, 0);

    route_vector(&space, 9, 1);
    line.raise();
    assert!(pending_cores(&cores).is_empty());
    line.lower();

    route_vector(&space, 9, 3);
    line.raise();
    assert_eq!(pending_cores(&cores), [2]);
}

#[test]
fn pch_msi_vector_routed_to_a_disabled_core_reaches_nothing() {
    let mut tree = board_tree();
    disable_cores(&mut tree, &[1]);
    let (build, _sysbus, space) = assemble(&tree);
    let cores = enabled_cores(&build, &tree, &[0, 2, 3]);
    let msi: Arc<PchMsiDt> = device_at(&build, &tree, PCH_MSI);

    route_vector(&space, 35, 1);
    space.write(GPA::new(PCH_MSI_BASE), 4, 35);
    assert!(pending_cores(&cores).is_empty());
    msi.msi().reset_runtime();

    route_vector(&space, 36, 2);
    space.write(GPA::new(PCH_MSI_BASE), 4, 36);
    assert_eq!(pending_cores(&cores), [1]);
}

#[test]
fn disabling_the_last_core_keeps_every_output_in_place() {
    let mut tree = board_tree();
    disable_cores(&mut tree, &[3]);
    let (build, _sysbus, space) = assemble(&tree);
    let cores = enabled_cores(&build, &tree, &[0, 1, 2]);
    let cpuic: Arc<LoongArchCpuIcDt> = device_at(&build, &tree, "/cpuic");
    assert_eq!(cpuic.cpu_ids(), [0, 1, 2]);
    assert_eq!(cpuic.core_count(), 4);
    let eiointc: Arc<EiointcDt> = device_at(&build, &tree, EIOINTC);

    route_vector(&space, 9, 3);
    eiointc.eiointc().set_irq(9, true);
    assert!(pending_cores(&cores).is_empty());
    eiointc.eiointc().set_irq(9, false);

    route_vector(&space, 9, 1);
    eiointc.eiointc().set_irq(9, true);
    assert_eq!(pending_cores(&cores), [1]);
}

#[test]
fn ipi_cpu_list_without_an_enabled_cpu_is_rejected() {
    let mut tree = board_tree();
    let ipi = tree.node_by_path(IPI).expect("ipi node");
    let cpu0 = tree.node_by_path("/cpus/cpu@0").expect("cpu0");
    let phandle = tree.get_u32(cpu0, "phandle").expect("phandle");
    tree.set_prop(ipi, "cpus", PropValue::U32List(vec![phandle]))
        .expect("set cpus");
    tree.set_prop(cpu0, "status", PropValue::Str(String::from("disabled")))
        .expect("disable cpu");
    match probe(&tree) {
        Err(DtError::InvalidProperty { node, prop, reason }) => {
            assert_eq!(node, IPI);
            assert_eq!(prop, "cpus");
            assert!(reason.contains("no enabled CPU"), "{reason}");
        }
        other => panic!("unexpected result: {:?}", other.err()),
    }
}

#[test]
fn controller_window_too_small_for_its_registers_is_rejected() {
    for (path, base, size, owner) in [
        (EIOINTC, EIOINTC_BASE, 0x100, "/eiointc@2000000"),
        (PCH_PIC, PCH_PIC_BASE, 0x20, "/platic@10000000"),
        (PCH_MSI, PCH_MSI_BASE, 0x4, "/msi@2ff00000"),
        (IPI, IPI_BASE, 0x40, "/ipi@1000000"),
    ] {
        let mut tree = board_tree();
        set_window(&mut tree, path, base, size);
        match probe(&tree) {
            Err(DtError::InvalidProperty { node, prop, reason }) => {
                assert_eq!(node, owner);
                assert_eq!(prop, "reg");
                assert!(reason.contains("smaller"), "{reason}");
            }
            other => panic!("{path}: unexpected result {:?}", other.err()),
        }
    }
}

#[test]
fn msi_vectors_outside_the_eiointc_are_rejected() {
    for (base, count, prop) in [
        (32, 0, "loongson,msi-num-vecs"),
        (32, 225, "loongson,msi-num-vecs"),
        (64, 224, "loongson,msi-base-vec"),
    ] {
        let mut tree = board_tree();
        set_u32(&mut tree, PCH_MSI, "loongson,msi-base-vec", base);
        set_u32(&mut tree, PCH_MSI, "loongson,msi-num-vecs", count);
        match probe(&tree) {
            Err(DtError::InvalidProperty {
                node, prop: bad, ..
            }) => {
                assert_eq!(node, PCH_MSI);
                assert_eq!(bad, prop);
            }
            other => panic!("unexpected result: {:?}", other.err()),
        }
    }
}

#[test]
fn pch_pic_domain_rejects_what_the_model_cannot_serve() {
    let tree = board_tree();
    let build = probe(&tree).expect("probe");
    let pic = tree.node_by_path(PCH_PIC).expect("pic node");
    let domain = &build.irq_domains()[&pic];
    for cells in [&[][..], &[6][..], &[32, LEVEL_HIGH][..], &[6, 1][..]] {
        match domain.map(cells) {
            Err(DtError::InvalidProperty { node, prop, .. }) => {
                assert_eq!(node, PCH_PIC);
                assert_eq!(prop, "interrupts");
            }
            other => {
                panic!("unexpected result for {cells:?}: {:?}", other.err())
            }
        }
    }
}

/// Embedder that records guest power requests.
#[derive(Default)]
struct PowerLog {
    requests: Arc<Mutex<Vec<PowerRequest>>>,
}

impl DtBackends for PowerLog {
    fn drive(&self, _index: u32) -> Option<Arc<dyn BlockBackend>> {
        None
    }

    fn netdev(&self, _index: u32) -> Option<NetdevOpts> {
        None
    }

    fn chardev(&self, _path: &str) -> Option<CharFrontend> {
        None
    }

    fn power(&self) -> Option<PowerHandle> {
        let requests = Arc::clone(&self.requests);
        Some(Arc::new(move |req| requests.lock().unwrap().push(req)))
    }
}

fn compile_inline(dir: &Path, source: &str) -> DeviceTree {
    let path = dir.join("test.dts");
    std::fs::write(&path, source).expect("write dts");
    let input = DtsInput {
        file: &path,
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile dts");
    DeviceTree::from_dtb(&dtb).expect("parse dtb")
}

/// Writes a minimal LoongArch ET_EXEC ELF at `addr` for `build_machine`.
fn write_loongarch_elf(dir: &Path, addr: u64) -> PathBuf {
    const PHDR_OFFSET: u64 = 64;
    const PAYLOAD_OFFSET: u64 = 0x1000;
    let mut elf = Vec::new();
    elf.extend_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1, 0]);
    elf.extend_from_slice(&[0; 8]);
    elf.extend_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    elf.extend_from_slice(&258u16.to_le_bytes()); // EM_LOONGARCH
    elf.extend_from_slice(&1u32.to_le_bytes());
    elf.extend_from_slice(&addr.to_le_bytes());
    elf.extend_from_slice(&PHDR_OFFSET.to_le_bytes());
    elf.extend_from_slice(&0u64.to_le_bytes());
    elf.extend_from_slice(&0u32.to_le_bytes());
    elf.extend_from_slice(&64u16.to_le_bytes());
    elf.extend_from_slice(&56u16.to_le_bytes());
    elf.extend_from_slice(&1u16.to_le_bytes());
    elf.extend_from_slice(&64u16.to_le_bytes());
    elf.extend_from_slice(&[0; 4]);
    assert_eq!(elf.len() as u64, PHDR_OFFSET);
    elf.extend_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    elf.extend_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
    elf.extend_from_slice(&PAYLOAD_OFFSET.to_le_bytes());
    elf.extend_from_slice(&addr.to_le_bytes());
    elf.extend_from_slice(&addr.to_le_bytes());
    elf.extend_from_slice(&4u64.to_le_bytes());
    elf.extend_from_slice(&4u64.to_le_bytes());
    elf.extend_from_slice(&PAYLOAD_OFFSET.to_le_bytes());
    elf.resize(PAYLOAD_OFFSET as usize, 0);
    elf.extend_from_slice(&0x5000_0000u32.to_le_bytes()); // b 0
    let path = dir.join("kernel.elf");
    std::fs::write(&path, elf).expect("write elf");
    path
}

fn build_loongarch_machine(dir: &Path, smp: Option<u32>) -> Machine {
    let kernel = write_loongarch_elf(dir, 0);
    let root = HwRoot::open(PLATFORM).expect("open catalog");
    let target = root
        .resolve_target("loongarch64-ref")
        .expect("resolve loongarch64-ref");
    let options = MachineOptions {
        fixups: CliFixups {
            smp,
            ..CliFixups::default()
        },
        kernel: Some(kernel),
        ..MachineOptions::default()
    };
    build_machine(&root, &target, &options, &RuntimeBackends::new())
        .expect("build loongarch64-ref")
}

fn machine_device_at<T: DtDevice>(machine: &Machine, path: &str) -> Arc<T> {
    let node = machine.tree().node_by_path(path).expect("node");
    let inst = machine
        .instances()
        .iter()
        .find(|inst| inst.node == node)
        .unwrap_or_else(|| panic!("no instance for {path}"));
    let any: Arc<dyn Any + Send + Sync> = inst.device.clone();
    any.downcast::<T>()
        .unwrap_or_else(|_| panic!("{path} has another device type"))
}

#[test]
fn loongarch_test_finisher_requests_shutdown_and_fail() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tree = compile_inline(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            #address-cells = <2>;
            #size-cells = <2>;
            finisher@1fe08000 {
                compatible = "machina,loongarch-test-finisher";
                reg = <0x0 0x1fe08000 0x0 0x8>;
            };
        };
        "#,
    );
    let reg = driver_registry().expect("registry");

    // Missing power backend is rejected naming the node.
    let mut sysbus = SysBus::new("sysbus0");
    let err = match DtBuild::probe_all(&tree, &reg, &mut sysbus, &NoBackends) {
        Ok(_) => panic!("finisher requires power handle"),
        Err(err) => err,
    };
    assert!(
        matches!(&err, DtError::MissingBackend { node, resource }
            if node == "/finisher@1fe08000" && resource == "power"),
        "{err:?}"
    );

    let backends = PowerLog::default();
    let requests = Arc::clone(&backends.requests);
    let mut sysbus = SysBus::new("sysbus0");
    let build =
        DtBuild::probe_all(&tree, &reg, &mut sysbus, &backends).expect("probe");
    build.connect_all(&mut sysbus).expect("connect");
    let mut space =
        AddressSpace::new(MemoryRegion::container("root", 0x1_0000_0000));
    build
        .post_build_all(&mut sysbus, &mut space)
        .expect("post-build");

    let _: Arc<LoongArchTestFinisherDt> =
        device_at(&build, &tree, "/finisher@1fe08000");
    let base = GPA::new(0x1fe0_8000);
    assert_eq!(space.read(base, 4), 0);
    // Stray offset or wrong width has no effect.
    space.write(GPA::new(0x1fe0_8004), 4, u64::from(TEST_FINISHER_PASS));
    space.write(base, 2, u64::from(TEST_FINISHER_PASS));
    assert!(requests.lock().unwrap().is_empty());

    space.write(base, 4, u64::from(TEST_FINISHER_PASS));
    space.write(base, 4, u64::from(TEST_FINISHER_FAIL));
    assert_eq!(
        *requests.lock().unwrap(),
        [PowerRequest::Shutdown, PowerRequest::Fail(1)]
    );
}

#[test]
fn liointc_maps_and_routes_irq_to_cpu_hwi() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tree = compile_inline(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            #address-cells = <2>;
            #size-cells = <2>;
            cpus {
                #address-cells = <1>;
                #size-cells = <0>;
                cpu0: cpu@0 {
                    device_type = "cpu";
                    compatible = "loongarch,la464";
                    reg = <0>;
                };
            };
            cpuic: cpuic {
                compatible = "loongson,cpu-interrupt-controller";
                cpus = <&cpu0>;
                interrupt-controller;
                #interrupt-cells = <1>;
            };
            liointc: liointc@1fe01400 {
                compatible = "loongson,liointc-2.0";
                reg = <0x0 0x1fe01400 0x0 0x60>;
                interrupt-controller;
                #interrupt-cells = <2>;
                interrupt-parent = <&cpuic>;
                interrupts = <3>;
            };
        };
        "#,
    );
    let reg = driver_registry().expect("registry");
    let mut sysbus = SysBus::new("sysbus0");
    let build = DtBuild::probe_all(&tree, &reg, &mut sysbus, &NoBackends)
        .expect("probe");
    build.connect_all(&mut sysbus).expect("connect");
    let mut space =
        AddressSpace::new(MemoryRegion::container("root", 0x1_0000_0000));
    build
        .post_build_all(&mut sysbus, &mut space)
        .expect("post-build");

    let cpu0: Arc<LoongArchCpuDt> = device_at(&build, &tree, "/cpus/cpu@0");
    enable_hwi1(&cpu0.cpu());
    let lio_dt: Arc<LiointcDt> = device_at(&build, &tree, "/liointc@1fe01400");
    let lio_node = tree.node_by_path("/liointc@1fe01400").expect("lio node");
    let domain = &build.irq_domains()[&lio_node];
    let line = domain.map(&[5, LEVEL_HIGH]).expect("map irq 5");
    assert!(domain.map(&[32, LEVEL_HIGH]).is_err());
    assert!(domain.map(&[5]).is_err());

    let base = 0x1fe0_1400u64;
    // Route IRQ 5 to core 0 (bit 0) and IP 0 (bit 4) -> parent index 0.
    space.write(GPA::new(base + 5), 1, 0x11);
    // Enable IRQ 5 via IEN_SET (0x28).
    space.write(GPA::new(base + 0x28), 4, 1 << 5);
    line.raise();
    assert_eq!(space.read(GPA::new(base + 0x20), 4), 1 << 5);
    assert_eq!(pending(&cpu0.cpu()), Some(3));

    lio_dt.reset();
    assert_eq!(pending(&cpu0.cpu()), None);
}

#[test]
fn loongarch64_ref_catalog_binds_every_peripheral_and_matches_snapshot() {
    let dir = tempfile::tempdir().expect("tempdir");

    for smp in [1u32, 4] {
        let machine = build_loongarch_machine(dir.path(), Some(smp));
        let mut unbound = machine.unbound().to_vec();
        unbound.sort();
        // Only the board root and the empty ISA bus container stay unbound.
        assert_eq!(unbound, ["/", "/isa@8000"], "smp {smp}");
        assert_eq!(machine.cpus().len(), smp as usize);

        // Compare every sysbus window against the WP6 golden snapshot DTS.
        let snap_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("fixtures/boards/loongarch64-ref_smp{smp}.dts"));
        let snap = compile_fixture(snap_path.to_str().unwrap());
        let mut expected_windows: Vec<(u64, u64)> = Vec::new();
        for path in [
            "/ipi@1000000",
            "/eiointc@2000000",
            "/platic@10000000",
            "/rtc@100d0100",
            "/flash@1c000000",
            "/fw_cfg@1e020000",
            "/serial@1fe001e0",
            "/msi@2ff00000",
        ] {
            let node = snap.node_by_path(path).expect("snapshot node");
            for reg in snap.mmio_ranges(node).expect("snapshot reg") {
                expected_windows.push((reg.addr, reg.size));
            }
        }
        // Host-only test finisher at 0x1fe0_8000 is stripped from Linux
        // guest DTB snapshots, so include its window alongside snapshot nodes.
        expected_windows.push((0x1fe0_8000, 0x8));
        expected_windows.sort();

        let mut actual_windows: Vec<(u64, u64)> = machine
            .sysbus()
            .mappings()
            .iter()
            .map(|m| (m.base.0, m.size))
            .collect();
        actual_windows.sort();
        assert_eq!(actual_windows, expected_windows, "smp {smp} windows");

        // All 4 RAM windows from /memory@0 are mapped and usable.
        let space = machine.address_space();
        for addr in [0x0100u64, 0x1_8000, 0x100_1000, 0x201_0000] {
            space.write_u32(GPA::new(addr), 0x1357_2468);
            assert_eq!(space.read_u32(GPA::new(addr)), 0x1357_2468);
        }

        // Real devices respond at their snapshot addresses.
        assert_eq!(space.read(GPA::new(0x1fe0_01e0 + 5), 1), 0x60);
        space.write(GPA::new(0x1e02_0000 + 8), 2, u64::from(keys::SIGNATURE));
        assert_eq!(space.read(GPA::new(0x1e02_0000), 4), 0x5145_4d55);
        assert_eq!(space.read(GPA::new(0x1c00_0000), 4), 0xffff_ffff);
        assert_eq!(space.read(GPA::new(0x1d00_0000), 4), 0xffff_ffff);

        let owners: BTreeSet<&str> = machine
            .sysbus()
            .mappings()
            .iter()
            .map(|m| m.owner.as_str())
            .collect();
        for expected in [
            "ipi@1000000",
            "eiointc@2000000",
            "platic@10000000",
            "rtc@100d0100",
            "flash@1c000000.0",
            "flash@1c000000.1",
            "fw_cfg@1e020000",
            "serial@1fe001e0",
            "msi@2ff00000",
        ] {
            assert!(owners.contains(expected), "missing {expected}");
        }
    }
}

#[test]
fn loongarch64_ref_machine_delivers_rtc_and_uart_irqs_through_pch_pic() {
    let dir = tempfile::tempdir().expect("tempdir");
    let machine = build_loongarch_machine(dir.path(), Some(4));
    let space = machine.address_space();

    let cores: Vec<Arc<Mutex<LoongArchCpu>>> = (0..4)
        .map(|id| {
            let cpu: Arc<LoongArchCpuDt> =
                machine_device_at(&machine, &format!("/cpus/cpu@{id}"));
            enable_hwi1(&cpu.cpu());
            cpu.cpu()
        })
        .collect();

    // Route PCH-PIC source 6 (LS7A RTC) -> EIOINTC vector 6 -> core 2 HWI1.
    space.write(GPA::new(PCH_PIC_BASE + PCH_HTMSI_VEC + 6), 1, 6);
    // Route PCH-PIC source 2 (UART0) -> EIOINTC vector 2 -> core 1 HWI1.
    space.write(GPA::new(PCH_PIC_BASE + PCH_HTMSI_VEC + 2), 1, 2);
    space.write(GPA::new(PCH_PIC_BASE + PCH_INT_MASK), 8, 0);
    route_vector(space, 6, 2);
    route_vector(space, 2, 1);

    // Enable LS7A RTC (EO | RTCEN) and set RTCMATCH0 = 32768 ticks (1s).
    let rtc_base = 0x100d_0100u64;
    space.write(GPA::new(rtc_base + 0x40), 4, (1 << 8) | (1 << 13));
    space.write(GPA::new(rtc_base + 0x6c), 4, 32768);
    let rtc: Arc<Ls7aRtcDt> = machine_device_at(&machine, "/rtc@100d0100");
    rtc.device().tick(1);
    assert_eq!(pending_cores(&cores), [2]);
    rtc.reset();
    assert!(pending_cores(&cores).is_empty());

    // Enable UART0 THRE interrupt (IER = 0x02) -> reaches core 1 HWI1.
    space.write(GPA::new(0x1fe0_01e0 + 1), 1, 0x02);
    assert_eq!(pending_cores(&cores), [1]);
    space.write(GPA::new(0x1fe0_01e0 + 1), 1, 0x00);
    assert!(pending_cores(&cores).is_empty());
}
