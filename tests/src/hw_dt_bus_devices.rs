//! Devicetree driver tests for bus controllers and bus-attached subdevices.

use std::any::Any;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

use machina_core::address::GPA;
use machina_core::machine::NetdevOpts;
use machina_dt::{compile, DeviceTree, DtsInput};
use machina_hw_core::block::BlockBackend;
use machina_hw_core::bus::SysBus;
use machina_hw_core::chardev::CharFrontend;
use machina_hw_core::dt::{
    DtBackends, DtBuild, DtDevice, DtError, NoBackends, PowerHandle,
};
use machina_hw_i2c::dt::{At24cEepromDt, I2cBusDt, SmbusEepromDt};
use machina_hw_i2c::I2cBus;
use machina_hw_rtc::dt::Ds1338Dt;
use machina_hw_sd::dt::{Pl181Dt, SsiSdDt};
use machina_hw_sensor::dt::{Tmp105Dt, Tmp421Dt};
use machina_hw_ssi::dt::{M25p80Dt, Pl022Dt, SifiveSpiDt};
use machina_hw_ssi::SpiBus;
use machina_hw_storage::MemBackend;
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MemoryRegion;
use machina_platform::{driver_registry, list_compatibles};

const PLIC_BASE: u64 = 0x0c00_0000;
const PLIC_PENDING: u64 = 0x1000;

fn compile_dts(dir: &Path, source: &str) -> DeviceTree {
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

fn assemble<'t>(
    tree: &'t DeviceTree,
    backends: &dyn DtBackends,
) -> (DtBuild<'t>, SysBus, AddressSpace) {
    let registry = driver_registry().expect("registry");
    let mut sysbus = SysBus::new("sysbus0");
    let build = DtBuild::probe_all(tree, &registry, &mut sysbus, backends)
        .expect("probe");
    build.connect_all(&mut sysbus).expect("connect");
    let mut space =
        AddressSpace::new(MemoryRegion::container("root", 0x1_0000_0000));
    build
        .post_build_all(&mut sysbus, &mut space)
        .expect("post-build");
    (build, sysbus, space)
}

fn probe_err(tree: &DeviceTree, backends: &dyn DtBackends) -> DtError {
    let registry = driver_registry().expect("registry");
    let mut sysbus = SysBus::new("sysbus0");
    DtBuild::probe_all(tree, &registry, &mut sysbus, backends)
        .err()
        .expect("expected probe failure")
}

fn device_at<T: DtDevice>(
    build: &DtBuild<'_>,
    tree: &DeviceTree,
    path: &str,
) -> Arc<T> {
    let node = tree.node_by_path(path).expect("node");
    let inst = build
        .instances()
        .iter()
        .find(|inst| inst.node == node)
        .unwrap_or_else(|| panic!("no instance for {path}"));
    let any: Arc<dyn Any + Send + Sync> = inst.device.clone();
    any.downcast::<T>()
        .unwrap_or_else(|_| panic!("{path} has another device type"))
}

fn probe_index(build: &DtBuild<'_>, tree: &DeviceTree, path: &str) -> usize {
    let node = tree.node_by_path(path).expect("node");
    build
        .instances()
        .iter()
        .position(|inst| inst.node == node)
        .unwrap_or_else(|| panic!("no instance for {path}"))
}

fn plic_pending(space: &AddressSpace, source: u32) -> bool {
    let word = u64::from(source / 32);
    let bit = 1u64 << (source % 32);
    (space.read(GPA::new(PLIC_BASE + PLIC_PENDING + word * 4), 4) & bit) != 0
}

struct DriveBackends {
    drives: HashMap<u32, Arc<dyn BlockBackend>>,
}

impl DriveBackends {
    fn new(entries: impl IntoIterator<Item = (u32, Vec<u8>)>) -> Self {
        let drives = entries
            .into_iter()
            .map(|(idx, data)| {
                let backend: Arc<dyn BlockBackend> =
                    Arc::new(MemBackend::new(data, false));
                (idx, backend)
            })
            .collect();
        Self { drives }
    }
}

impl DtBackends for DriveBackends {
    fn drive(&self, index: u32) -> Option<Arc<dyn BlockBackend>> {
        self.drives.get(&index).map(Arc::clone)
    }

    fn netdev(&self, _index: u32) -> Option<NetdevOpts> {
        None
    }

    fn chardev(&self, _path: &str) -> Option<CharFrontend> {
        None
    }

    fn power(&self) -> Option<PowerHandle> {
        None
    }
}

/// Transfer one byte through a SiFive SPI controller already in HOLD mode.
fn sifive_spi_xfer(space: &AddressSpace, base: u64, byte: u8) -> u8 {
    space.write(GPA::new(base + 0x48), 4, u64::from(byte));
    let rx = space.read(GPA::new(base + 0x4c), 4);
    assert_eq!(rx & (1 << 31), 0, "RX FIFO unexpectedly empty");
    rx as u8
}

/// Send a 6-byte SPI-mode SD command over SiFive SPI and read `resp_len`
/// response bytes after the 0xFF pull-up delay.
fn sifive_spi_sd_cmd(
    space: &AddressSpace,
    base: u64,
    cmd: u8,
    arg: u32,
    resp_len: usize,
) -> Vec<u8> {
    let packet = [
        0x40 | (cmd & 0x3f),
        (arg >> 24) as u8,
        (arg >> 16) as u8,
        (arg >> 8) as u8,
        arg as u8,
        0x95,
    ];
    for b in packet {
        let _ = sifive_spi_xfer(space, base, b);
    }
    // Skip pull-up / response delay byte.
    let mut first = 0xff;
    for _ in 0..8 {
        first = sifive_spi_xfer(space, base, 0xff);
        if first != 0xff {
            break;
        }
    }
    let mut out = Vec::with_capacity(resp_len);
    out.push(first);
    for _ in 1..resp_len {
        out.push(sifive_spi_xfer(space, base, 0xff));
    }
    out
}

fn i2c_write(bus: &I2cBus, addr: u8, data: &[u8]) {
    bus.start_transfer(addr, false).expect("i2c start write");
    for &b in data {
        bus.send(b).expect("i2c send");
    }
    bus.end_transfer();
}

fn i2c_read(bus: &I2cBus, addr: u8, len: usize) -> Vec<u8> {
    bus.start_transfer(addr, true).expect("i2c start read");
    let out: Vec<u8> = (0..len).map(|_| bus.recv()).collect();
    bus.end_transfer();
    out
}

#[test]
fn pl022_probes_spi_bus_and_m25p80_child() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tree = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            #address-cells = <2>;
            #size-cells = <2>;
            plic: plic@c000000 {
                compatible = "sifive,plic-1.0.0";
                reg = <0x0 0x0c000000 0x0 0x4000>;
                interrupt-controller;
                #interrupt-cells = <1>;
                riscv,ndev = <32>;
            };
            spi@10000000 {
                compatible = "arm,pl022";
                reg = <0x0 0x10000000 0x0 0x1000>;
                interrupt-parent = <&plic>;
                interrupts = <1>;
                #address-cells = <1>;
                #size-cells = <0>;

                flash@0 {
                    compatible = "winbond,w25q128", "jedec,spi-nor";
                    reg = <0>;
                    machina,size = <8192>;
                };
            };
        };
        "#,
    );
    let (build, _sysbus, space) = assemble(&tree, &NoBackends);

    // Controller is probed before its SPI child.
    let spi_pos = probe_index(&build, &tree, "/spi@10000000");
    let flash_pos = probe_index(&build, &tree, "/spi@10000000/flash@0");
    assert!(spi_pos < flash_pos);

    let spi_node = tree.node_by_path("/spi@10000000").expect("spi node");
    assert!(build.bus::<SpiBus>(spi_node).is_some());

    let pl022: Arc<Pl022Dt> = device_at(&build, &tree, "/spi@10000000");
    let flash: Arc<M25p80Dt> =
        device_at(&build, &tree, "/spi@10000000/flash@0");
    assert!(flash.device().realized());
    assert!(pl022.bus().get_cs(0).is_some());

    let base = 0x1000_0000u64;
    // PrimeCell ID at 0xfe0 matches PL022 (0x22).
    assert_eq!(space.read(GPA::new(base + 0xfe0), 4), 0x22);

    // Enable TX IRQ mask (IMSC at 0x14, PL022_INT_TX = bit 3) -> PLIC IRQ 1.
    space.write(GPA::new(base + 0x14), 4, 1 << 3);
    assert!(plic_pending(&space, 1));

    // Program 8-bit frame (CR0 = 7) with SSE disabled, queue RDID + 3 dummy
    // bytes, then assert SSE so all 4 bytes run within one CS assertion.
    space.write(GPA::new(base + 0x00), 4, 7);
    space.write(GPA::new(base + 0x08), 4, 0x9f);
    space.write(GPA::new(base + 0x08), 4, 0x00);
    space.write(GPA::new(base + 0x08), 4, 0x00);
    space.write(GPA::new(base + 0x08), 4, 0x00);
    space.write(GPA::new(base + 0x04), 4, 0x02);

    let resp = [
        space.read(GPA::new(base + 0x08), 4) as u8,
        space.read(GPA::new(base + 0x08), 4) as u8,
        space.read(GPA::new(base + 0x08), 4) as u8,
        space.read(GPA::new(base + 0x08), 4) as u8,
    ];
    assert_eq!(resp, [0x00, 0xef, 0x40, 0x18]);

    flash.reset();
    pl022.reset();
}

#[test]
fn sifive_spi_probes_m25p80_and_mmc_spi_slot_children() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tree = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            #address-cells = <2>;
            #size-cells = <2>;
            plic: plic@c000000 {
                compatible = "sifive,plic-1.0.0";
                reg = <0x0 0x0c000000 0x0 0x4000>;
                interrupt-controller;
                #interrupt-cells = <1>;
                riscv,ndev = <32>;
            };
            spi@10040000 {
                compatible = "sifive,spi0";
                reg = <0x0 0x10040000 0x0 0x1000>;
                interrupt-parent = <&plic>;
                interrupts = <2>;
                num-cs = <2>;
                #address-cells = <1>;
                #size-cells = <0>;

                flash@0 {
                    compatible = "jedec,spi-nor";
                    reg = <0>;
                    jedec-id = [c2 20 18];
                    machina,drive = <0>;
                };

                sd@1 {
                    compatible = "mmc-spi-slot";
                    reg = <1>;
                    machina,drive = <1>;
                };
            };
        };
        "#,
    );

    let mut flash_img = vec![0xffu8; 8192];
    flash_img[..4].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
    let mut sd_img = vec![0u8; 4096];
    sd_img[512..516].copy_from_slice(&[0xca, 0xfe, 0xba, 0xbe]);
    let backends = DriveBackends::new([(0, flash_img), (1, sd_img)]);

    let (build, _sysbus, space) = assemble(&tree, &backends);

    let spi_pos = probe_index(&build, &tree, "/spi@10040000");
    let flash_pos = probe_index(&build, &tree, "/spi@10040000/flash@0");
    let sd_pos = probe_index(&build, &tree, "/spi@10040000/sd@1");
    assert!(spi_pos < flash_pos && spi_pos < sd_pos);

    let spi: Arc<SifiveSpiDt> = device_at(&build, &tree, "/spi@10040000");
    let flash: Arc<M25p80Dt> =
        device_at(&build, &tree, "/spi@10040000/flash@0");
    let sd: Arc<SsiSdDt> = device_at(&build, &tree, "/spi@10040000/sd@1");
    assert!(flash.device().realized());
    assert!(sd.device().realized());
    assert!(sd.bus().get_inserted());

    let base = 0x1004_0000u64;
    // TXWM interrupt fires when tx_fifo < TXMARK (1) and IE bit 0 is set.
    space.write(GPA::new(base + 0x50), 4, 1);
    space.write(GPA::new(base + 0x70), 4, 1);
    assert!(plic_pending(&space, 2));

    // CS 0 (M25P80): HOLD mode, check JEDEC ID override [c2, 20, 18].
    space.write(GPA::new(base + 0x10), 4, 0); // CSID = 0
    space.write(GPA::new(base + 0x18), 4, 2); // CSMODE = HOLD
    let id = [
        sifive_spi_xfer(&space, base, 0x9f),
        sifive_spi_xfer(&space, base, 0x00),
        sifive_spi_xfer(&space, base, 0x00),
        sifive_spi_xfer(&space, base, 0x00),
    ];
    assert_eq!(id, [0x00, 0xc2, 0x20, 0x18]);
    space.write(GPA::new(base + 0x18), 4, 0); // CSMODE = AUTO (deassert)

    // CS 0 (M25P80): read first 4 bytes backed by drive 0.
    space.write(GPA::new(base + 0x18), 4, 2);
    let _ = sifive_spi_xfer(&space, base, 0x03);
    let _ = sifive_spi_xfer(&space, base, 0x00);
    let _ = sifive_spi_xfer(&space, base, 0x00);
    let _ = sifive_spi_xfer(&space, base, 0x00);
    let data = [
        sifive_spi_xfer(&space, base, 0x00),
        sifive_spi_xfer(&space, base, 0x00),
        sifive_spi_xfer(&space, base, 0x00),
        sifive_spi_xfer(&space, base, 0x00),
    ];
    assert_eq!(data, [0xde, 0xad, 0xbe, 0xef]);
    space.write(GPA::new(base + 0x18), 4, 0);

    // CS 1 (mmc-spi-slot): bring SD card to transfer state and read block 1.
    space.write(GPA::new(base + 0x10), 4, 1); // CSID = 1
    space.write(GPA::new(base + 0x18), 4, 2); // CSMODE = HOLD
    let _ = sifive_spi_sd_cmd(&space, base, 55, 0, 4);
    let _ = sifive_spi_sd_cmd(&space, base, 41, 0x00ff_8000, 4);
    let _ = sifive_spi_sd_cmd(&space, base, 2, 0, 16);
    let r3 = sifive_spi_sd_cmd(&space, base, 3, 0, 4);
    let rca = u32::from_be_bytes([r3[0], r3[1], r3[2], r3[3]]) >> 16;
    let _ = sifive_spi_sd_cmd(&space, base, 7, rca << 16, 4);

    // CMD17 at byte offset 512: 4-byte response + 0xFE data token + 512 bytes.
    let block_resp = sifive_spi_sd_cmd(&space, base, 17, 512, 4 + 1 + 4);
    assert_eq!(block_resp[4], 0xfe);
    assert_eq!(&block_resp[5..9], &[0xca, 0xfe, 0xba, 0xbe]);
    space.write(GPA::new(base + 0x18), 4, 0);

    sd.reset();
    flash.reset();
    spi.reset();
}

#[test]
fn pl181_probes_mmio_irqs_and_optional_sd_card() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tree = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            #address-cells = <2>;
            #size-cells = <2>;
            plic: plic@c000000 {
                compatible = "sifive,plic-1.0.0";
                reg = <0x0 0x0c000000 0x0 0x4000>;
                interrupt-controller;
                #interrupt-cells = <1>;
                riscv,ndev = <32>;
            };
            mmc0@10050000 {
                compatible = "arm,pl181";
                reg = <0x0 0x10050000 0x0 0x1000>;
                interrupt-parent = <&plic>;
                interrupts = <3 4>;
                machina,drive = <0>;
            };
            mmc1@10060000 {
                compatible = "arm,pl181";
                reg = <0x0 0x10060000 0x0 0x1000>;
            };
        };
        "#,
    );

    let mut image = vec![0u8; 1024];
    image[512..516].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
    let backends = DriveBackends::new([(0, image)]);
    let (build, _sysbus, space) = assemble(&tree, &backends);

    let mmc0: Arc<Pl181Dt> = device_at(&build, &tree, "/mmc0@10050000");
    let mmc1: Arc<Pl181Dt> = device_at(&build, &tree, "/mmc1@10060000");
    assert!(mmc0.bus().get_inserted());
    assert!(!mmc1.bus().get_inserted());

    // Empty PL181 sets STATUS_COMMAND_TIMEOUT (bit 2) on CMD0.
    let empty_base = 0x1006_0000u64;
    space.write(GPA::new(empty_base + 0x0c), 4, 1 << 10);
    assert_ne!(space.read(GPA::new(empty_base + 0x34), 4) & (1 << 2), 0);

    // Card-backed PL181: unmask IRQ0 (CMD_RESPONSE_END = bit 6) and IRQ1
    // (CMD_SENT = bit 7), power up & select the card, then read sector 1.
    let base = 0x1005_0000u64;
    let cmd_enable = 1u64 << 10;
    let cmd_resp = 1u64 << 6;
    space.write(GPA::new(base + 0x3c), 4, 1 << 6); // MASK0
    space.write(GPA::new(base + 0x40), 4, 1 << 7); // MASK1

    // CMD0 -> CMD_SENT triggers IRQ1 (PLIC source 4).
    space.write(GPA::new(base + 0x08), 4, 0);
    space.write(GPA::new(base + 0x0c), 4, cmd_enable);
    assert!(plic_pending(&space, 4));

    // CMD55 + ACMD41 + CMD2 + CMD3 + CMD7 -> CMD_RESPONSE_END triggers IRQ0.
    space.write(GPA::new(base + 0x08), 4, 0);
    space.write(GPA::new(base + 0x0c), 4, cmd_enable | cmd_resp | 55);
    assert!(plic_pending(&space, 3));

    space.write(GPA::new(base + 0x08), 4, 0x00ff_8000);
    space.write(GPA::new(base + 0x0c), 4, cmd_enable | cmd_resp | 41);
    space.write(GPA::new(base + 0x08), 4, 0);
    space.write(GPA::new(base + 0x0c), 4, cmd_enable | cmd_resp | 2);
    space.write(GPA::new(base + 0x08), 4, 0);
    space.write(GPA::new(base + 0x0c), 4, cmd_enable | cmd_resp | 3);
    let rca = space.read(GPA::new(base + 0x14), 4) >> 16;
    space.write(GPA::new(base + 0x08), 4, rca << 16);
    space.write(GPA::new(base + 0x0c), 4, cmd_enable | cmd_resp | 7);

    // CMD17 single-block read at byte offset 512.
    space.write(GPA::new(base + 0x28), 4, 512); // DATALENGTH
    space.write(GPA::new(base + 0x2c), 4, (9 << 4) | (1 << 1) | 1); // DATACTRL
    space.write(GPA::new(base + 0x08), 4, 512); // ARGUMENT
    space.write(GPA::new(base + 0x0c), 4, cmd_enable | cmd_resp | 17);
    assert_eq!(space.read(GPA::new(base + 0x80), 4), 0x4433_2211);

    mmc0.reset();
    mmc1.reset();
}

#[test]
fn i2c_bus_probes_all_subdevices_and_transactions() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tree = compile_dts(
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
                    compatible = "riscv";
                    reg = <0>;
                    cpu0_intc: interrupt-controller {
                        compatible = "riscv,cpu-intc";
                        interrupt-controller;
                        #interrupt-cells = <1>;
                    };
                };
            };
            plic: plic@c000000 {
                compatible = "sifive,plic-1.0.0";
                reg = <0x0 0x0c000000 0x0 0x400000>;
                interrupt-controller;
                #interrupt-cells = <1>;
                riscv,ndev = <32>;
                interrupts-extended = <&cpu0_intc 11>;
            };
            i2c {
                compatible = "machina,i2c-bus";
                #address-cells = <1>;
                #size-cells = <0>;

                eeprom@50 {
                    compatible = "atmel,24c02";
                    reg = <0x50>;
                };
                eeprom@51 {
                    compatible = "atmel,24c64";
                    reg = <0x51>;
                };
                smbus@52 {
                    compatible = "smbus-eeprom";
                    reg = <0x52>;
                };
                rtc@68 {
                    compatible = "dallas,ds1338";
                    reg = <0x68>;
                };
                temp@48 {
                    compatible = "ti,tmp105";
                    reg = <0x48>;
                    interrupt-parent = <&plic>;
                    interrupts = <5>;
                };
                temp@4c {
                    compatible = "ti,tmp421";
                    reg = <0x4c>;
                };
                temp@4d {
                    compatible = "ti,tmp422";
                    reg = <0x4d>;
                };
                temp@4e {
                    compatible = "ti,tmp423";
                    reg = <0x4e>;
                };
            };
        };
        "#,
    );
    let (build, _sysbus, space) = assemble(&tree, &NoBackends);

    let bus_pos = probe_index(&build, &tree, "/i2c");
    for child in [
        "/i2c/eeprom@50",
        "/i2c/eeprom@51",
        "/i2c/smbus@52",
        "/i2c/rtc@68",
        "/i2c/temp@48",
        "/i2c/temp@4c",
        "/i2c/temp@4d",
        "/i2c/temp@4e",
    ] {
        assert!(bus_pos < probe_index(&build, &tree, child), "{child}");
    }

    let i2c_node = tree.node_by_path("/i2c").expect("i2c node");
    let bus = build.bus::<I2cBus>(i2c_node).expect("registered I2cBus");
    let i2c_dt: Arc<I2cBusDt> = device_at(&build, &tree, "/i2c");
    assert_eq!(i2c_dt.bus().slave_count(), 8);

    // AT24C02 (1-byte address) at 0x50.
    let at24c02: Arc<At24cEepromDt> =
        device_at(&build, &tree, "/i2c/eeprom@50");
    assert!(at24c02.device().realized());
    i2c_write(&bus, 0x50, &[0x10, 0xab, 0xcd]);
    i2c_write(&bus, 0x50, &[0x10]);
    assert_eq!(i2c_read(&bus, 0x50, 2), [0xab, 0xcd]);

    // AT24C64 (2-byte address) at 0x51.
    i2c_write(&bus, 0x51, &[0x01, 0x20, 0x5a]);
    i2c_write(&bus, 0x51, &[0x01, 0x20]);
    assert_eq!(i2c_read(&bus, 0x51, 1), [0x5a]);

    // SMBus EEPROM at 0x52.
    let smbus: Arc<SmbusEepromDt> = device_at(&build, &tree, "/i2c/smbus@52");
    assert!(smbus.device().realized());
    i2c_write(&bus, 0x52, &[0x04, 0x77, 0x88]);
    i2c_write(&bus, 0x52, &[0x04]);
    assert_eq!(i2c_read(&bus, 0x52, 2), [0x77, 0x88]);

    // Dallas DS1338 RTC at 0x68: NVRAM write/read + time read.
    let rtc: Arc<Ds1338Dt> = device_at(&build, &tree, "/i2c/rtc@68");
    assert!(rtc.device().realized());
    i2c_write(&bus, 0x68, &[0x08, 0x42]);
    i2c_write(&bus, 0x68, &[0x08]);
    assert_eq!(i2c_read(&bus, 0x68, 1), [0x42]);
    rtc.device().set_time(45);
    i2c_write(&bus, 0x68, &[0x00]);
    assert_eq!(i2c_read(&bus, 0x68, 1), [0x45]); // 45 in BCD
    rtc.reset();
    assert_eq!(rtc.device().get_offset(), 0);

    // TI TMP105 at 0x48: temperature read + alert IRQ to PLIC source 5.
    // Default alert polarity is active-low (line idles high on connect),
    // so switch to active-high polarity, clear the initial PLIC pending
    // latch via claim/complete, then verify an over-temperature alert fires.
    let tmp105: Arc<Tmp105Dt> = device_at(&build, &tree, "/i2c/temp@48");
    assert!(tmp105.device().realized());
    i2c_write(&bus, 0x48, &[0x01, 0x04]); // CONFIG_POLARITY = active-high
    space.write(GPA::new(PLIC_BASE + 5 * 4), 4, 1); // priority[5] = 1
    space.write(GPA::new(PLIC_BASE + 0x2000), 4, 1 << 5); // enable ctx0
    assert_eq!(space.read(GPA::new(PLIC_BASE + 0x20_0004), 4), 5);
    space.write(GPA::new(PLIC_BASE + 0x20_0004), 4, 5); // complete
    tmp105
        .device()
        .set_temperature_millicelsius(25_000)
        .expect("set temp");
    i2c_write(&bus, 0x48, &[0x00]);
    assert_eq!(i2c_read(&bus, 0x48, 2)[0], 25);
    assert!(!plic_pending(&space, 5));
    // Exceed default T_HIGH (80 C) -> raises alert IRQ.
    tmp105
        .device()
        .set_temperature_millicelsius(85_000)
        .expect("set high temp");
    assert!(plic_pending(&space, 5));
    tmp105.reset();

    // TI TMP421/422/423 at 0x4c, 0x4d, 0x4e: check manufacturer & device IDs.
    let tmp421: Arc<Tmp421Dt> = device_at(&build, &tree, "/i2c/temp@4c");
    assert!(tmp421.device().realized());
    for (addr, expected_id) in [(0x4c, 0x21), (0x4d, 0x22), (0x4e, 0x23)] {
        i2c_write(&bus, addr, &[0xfe]);
        assert_eq!(i2c_read(&bus, addr, 1), [0x55]);
        i2c_write(&bus, addr, &[0xff]);
        assert_eq!(i2c_read(&bus, addr, 1), [expected_id]);
    }
    tmp421
        .device()
        .set_temperature_millicelsius(0, 30_500)
        .expect("set tmp421 temp");
    i2c_write(&bus, 0x4c, &[0x00]);
    assert_eq!(i2c_read(&bus, 0x4c, 2), [30, 0x70]);
    tmp421.reset();
}

#[test]
fn on_bus_mismatch_returns_bus_error() {
    let dir = tempfile::tempdir().expect("tempdir");

    // SPI child directly under root (no bus driver).
    let spi_under_root = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            flash@0 {
                compatible = "jedec,spi-nor";
                reg = <0>;
            };
        };
        "#,
    );
    match probe_err(&spi_under_root, &NoBackends) {
        DtError::Bus { node, reason } => {
            assert_eq!(node, "/flash@0");
            assert!(reason.contains("spi"), "{reason}");
        }
        other => panic!("expected DtError::Bus, got {other}"),
    }

    // I2C child under simple-bus (unbound parent).
    let i2c_under_simple_bus = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            soc {
                compatible = "simple-bus";
                eeprom@50 {
                    compatible = "atmel,24c02";
                    reg = <0x50>;
                };
            };
        };
        "#,
    );
    match probe_err(&i2c_under_simple_bus, &NoBackends) {
        DtError::Bus { node, reason } => {
            assert_eq!(node, "/soc/eeprom@50");
            assert!(reason.contains("i2c"), "{reason}");
        }
        other => panic!("expected DtError::Bus, got {other}"),
    }

    // I2C child placed under an SPI controller (wrong bus kind).
    let i2c_on_spi = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            #address-cells = <2>;
            #size-cells = <2>;
            spi@10000000 {
                compatible = "arm,pl022";
                reg = <0x0 0x10000000 0x0 0x1000>;
                #address-cells = <1>;
                #size-cells = <0>;
                temp@48 {
                    compatible = "ti,tmp105";
                    reg = <0x48>;
                };
            };
        };
        "#,
    );
    match probe_err(&i2c_on_spi, &NoBackends) {
        DtError::Bus { node, reason } => {
            assert_eq!(node, "/spi@10000000/temp@48");
            assert!(
                reason.contains("i2c") && reason.contains("spi"),
                "{reason}"
            );
        }
        other => panic!("expected DtError::Bus, got {other}"),
    }

    // SPI child placed under an I2C bus (wrong bus kind).
    let spi_on_i2c = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            i2c {
                compatible = "machina,i2c-bus";
                #address-cells = <1>;
                #size-cells = <0>;
                sd@0 {
                    compatible = "mmc-spi-slot";
                    reg = <0>;
                };
            };
        };
        "#,
    );
    match probe_err(&spi_on_i2c, &NoBackends) {
        DtError::Bus { node, reason } => {
            assert_eq!(node, "/i2c/sd@0");
            assert!(
                reason.contains("spi") && reason.contains("i2c"),
                "{reason}"
            );
        }
        other => panic!("expected DtError::Bus, got {other}"),
    }

    // I2C child placed under a bound controller that provides no bus.
    let i2c_under_plic = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            #address-cells = <2>;
            #size-cells = <2>;
            plic@c000000 {
                compatible = "sifive,plic-1.0.0";
                reg = <0x0 0x0c000000 0x0 0x4000>;
                interrupt-controller;
                #interrupt-cells = <1>;
                riscv,ndev = <16>;
                rtc@68 {
                    compatible = "dallas,ds1338";
                    reg = <0x68>;
                };
            };
        };
        "#,
    );
    match probe_err(&i2c_under_plic, &NoBackends) {
        DtError::Bus { node, reason } => {
            assert_eq!(node, "/plic@c000000/rtc@68");
            assert!(reason.contains("provides no bus"), "{reason}");
        }
        other => panic!("expected DtError::Bus, got {other}"),
    }
}

#[test]
fn bus_device_invalid_properties_and_address_conflicts_fail() {
    let dir = tempfile::tempdir().expect("tempdir");

    // I2C address > 0x7f rejected.
    let bad_i2c_addr = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            i2c {
                compatible = "machina,i2c-bus";
                #address-cells = <1>;
                #size-cells = <0>;
                eeprom@80 {
                    compatible = "atmel,24c02";
                    reg = <0x80>;
                };
            };
        };
        "#,
    );
    assert!(matches!(
        probe_err(&bad_i2c_addr, &NoBackends),
        DtError::InvalidProperty { ref prop, .. } if prop == "reg"
    ));

    // Duplicate I2C address on the same bus rejected.
    let dup_i2c = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            i2c {
                compatible = "machina,i2c-bus";
                #address-cells = <1>;
                #size-cells = <0>;
                a@50 {
                    compatible = "atmel,24c02";
                    reg = <0x50>;
                };
                b@50 {
                    compatible = "smbus-eeprom";
                    reg = <0x50>;
                };
            };
        };
        "#,
    );
    assert!(matches!(
        probe_err(&dup_i2c, &NoBackends),
        DtError::Bus { ref node, .. } if node == "/i2c/b@50"
    ));

    // Duplicate SPI chip-select on the same bus rejected.
    let dup_spi = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            #address-cells = <2>;
            #size-cells = <2>;
            spi@10000000 {
                compatible = "arm,pl022";
                reg = <0x0 0x10000000 0x0 0x1000>;
                #address-cells = <1>;
                #size-cells = <0>;
                a@0 {
                    compatible = "jedec,spi-nor";
                    reg = <0>;
                };
                b@0 {
                    compatible = "mmc-spi-slot";
                    reg = <0>;
                };
            };
        };
        "#,
    );
    assert!(matches!(
        probe_err(&dup_spi, &NoBackends),
        DtError::Bus { ref node, .. } if node == "/spi@10000000/b@0"
    ));

    // SiFive SPI num-cs = 0 rejected.
    let bad_num_cs = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            #address-cells = <2>;
            #size-cells = <2>;
            spi@10040000 {
                compatible = "sifive,spi0";
                reg = <0x0 0x10040000 0x0 0x1000>;
                num-cs = <0>;
            };
        };
        "#,
    );
    assert!(matches!(
        probe_err(&bad_num_cs, &NoBackends),
        DtError::InvalidProperty { ref prop, .. } if prop == "num-cs"
    ));

    // PL181 with 3 interrupts rejected.
    let bad_pl181_irqs = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            #address-cells = <2>;
            #size-cells = <2>;
            plic: plic@c000000 {
                compatible = "sifive,plic-1.0.0";
                reg = <0x0 0x0c000000 0x0 0x4000>;
                interrupt-controller;
                #interrupt-cells = <1>;
                riscv,ndev = <16>;
            };
            mmc@10050000 {
                compatible = "arm,pl181";
                reg = <0x0 0x10050000 0x0 0x1000>;
                interrupt-parent = <&plic>;
                interrupts = <1 2 3>;
            };
        };
        "#,
    );
    assert!(matches!(
        probe_err(&bad_pl181_irqs, &NoBackends),
        DtError::InvalidProperty { ref prop, .. } if prop == "interrupts"
    ));

    // jedec,spi-nor with a 2-byte jedec-id rejected.
    let bad_jedec = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            #address-cells = <2>;
            #size-cells = <2>;
            spi@10000000 {
                compatible = "arm,pl022";
                reg = <0x0 0x10000000 0x0 0x1000>;
                #address-cells = <1>;
                #size-cells = <0>;
                flash@0 {
                    compatible = "jedec,spi-nor";
                    reg = <0>;
                    jedec-id = [01 02];
                };
            };
        };
        "#,
    );
    assert!(matches!(
        probe_err(&bad_jedec, &NoBackends),
        DtError::InvalidProperty { ref prop, .. } if prop == "jedec-id"
    ));
}

#[test]
fn platform_registry_lists_all_bus_and_subdevice_compatibles() {
    let listed: BTreeSet<&str> = list_compatibles()
        .into_iter()
        .map(|entry| entry.compatible)
        .collect();
    for expected in [
        "arm,pl022",
        "sifive,spi0",
        "jedec,spi-nor",
        "arm,pl181",
        "mmc-spi-slot",
        "machina,i2c-bus",
        "atmel,24c02",
        "atmel,24c04",
        "atmel,24c08",
        "atmel,24c16",
        "atmel,24c32",
        "atmel,24c64",
        "atmel,24c128",
        "atmel,24c256",
        "atmel,24c512",
        "smbus-eeprom",
        "dallas,ds1338",
        "ti,tmp105",
        "ti,tmp421",
        "ti,tmp422",
        "ti,tmp423",
    ] {
        assert!(listed.contains(expected), "missing compatible {expected}");
    }
}
