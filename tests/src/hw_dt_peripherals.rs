//! Devicetree driver tests for standalone MMIO peripherals.

use std::any::Any;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use machina_core::address::GPA;
use machina_core::machine::NetdevOpts;
use machina_dt::{compile, DeviceTree, DtsInput};
use machina_hw_char::dt::{HtifDt, Pl011Dt, SifiveUartDt};
use machina_hw_core::block::BlockBackend;
use machina_hw_core::bus::SysBus;
use machina_hw_core::chardev::{CharFrontend, Chardev};
use machina_hw_core::dt::{
    DtBackends, DtBuild, DtDevice, DtError, NoBackends, PowerHandle,
    PowerRequest,
};
use machina_hw_dma::dt::{Pl080Dt, SifivePdmaDt};
use machina_hw_gpio::dt::{Pl061Dt, SifiveGpioDt};
use machina_hw_intc::dt::{RiscvAplicDt, RiscvImsicDt};
use machina_hw_misc::dt::{
    Pl050Dt, PvpanicDt, SifiveEAonDt, SifiveEPrciDt, SifiveUOtpDt,
    SifiveUPrciDt, VirtCtrlDt,
};
use machina_hw_misc::sifive_e_aon::SIFIVE_E_AON_WDOGKEY;
use machina_hw_riscv::dt::RiscvHartDt;
use machina_hw_rtc::dt::Pl031Dt;
use machina_hw_timer::dt::{SifivePwmDt, SseCounterDt, SseTimerDt};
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

struct VecChardev {
    tx: Arc<Mutex<Vec<u8>>>,
}

impl Chardev for VecChardev {
    fn read(&mut self) -> Option<u8> {
        None
    }

    fn write(&mut self, data: u8) {
        self.tx.lock().unwrap().push(data);
    }

    fn can_read(&self) -> bool {
        false
    }
}

struct TestBackends {
    chardev_path: Option<String>,
    tx: Arc<Mutex<Vec<u8>>>,
    power_requests: Arc<Mutex<Vec<PowerRequest>>>,
    provide_power: bool,
}

impl TestBackends {
    fn with_chardev(path: &str) -> Self {
        Self {
            chardev_path: Some(path.to_string()),
            tx: Arc::new(Mutex::new(Vec::new())),
            power_requests: Arc::new(Mutex::new(Vec::new())),
            provide_power: true,
        }
    }

    fn power_only() -> Self {
        Self {
            chardev_path: None,
            tx: Arc::new(Mutex::new(Vec::new())),
            power_requests: Arc::new(Mutex::new(Vec::new())),
            provide_power: true,
        }
    }
}

impl DtBackends for TestBackends {
    fn drive(&self, _index: u32) -> Option<Arc<dyn BlockBackend>> {
        None
    }

    fn netdev(&self, _index: u32) -> Option<NetdevOpts> {
        None
    }

    fn chardev(&self, path: &str) -> Option<CharFrontend> {
        if self.chardev_path.as_deref() == Some(path) {
            Some(CharFrontend::new(Box::new(VecChardev {
                tx: Arc::clone(&self.tx),
            })))
        } else {
            None
        }
    }

    fn power(&self) -> Option<PowerHandle> {
        if !self.provide_power {
            return None;
        }
        let reqs = Arc::clone(&self.power_requests);
        Some(Arc::new(move |req| reqs.lock().unwrap().push(req)))
    }
}

fn plic_pending(space: &AddressSpace, source: u32) -> bool {
    let word = u64::from(source / 32);
    let bit = 1u64 << (source % 32);
    (space.read(GPA::new(PLIC_BASE + PLIC_PENDING + word * 4), 4) & bit) != 0
}

#[test]
fn pl011_probes_mmio_chardev_and_irq() {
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
                riscv,ndev = <64>;
            };
            uart@10000000 {
                compatible = "arm,pl011";
                reg = <0x0 0x10000000 0x0 0x1000>;
                interrupt-parent = <&plic>;
                interrupts = <3>;
            };
        };
        "#,
    );
    let backends = TestBackends::with_chardev("/uart@10000000");
    let tx = Arc::clone(&backends.tx);
    let (build, _sysbus, space) = assemble(&tree, &backends);

    let base = 0x1000_0000u64;
    // PrimeCell ID at 0xfe0 matches PL011 (0x11).
    assert_eq!(space.read(GPA::new(base + 0xfe0), 4), 0x11);
    // TX write reaches chardev.
    space.write(GPA::new(base), 4, u64::from(b'Z'));
    assert_eq!(*tx.lock().unwrap(), b"Z");

    // Enable RX interrupt (IMSC at 0x38, INT_RX = bit 4) and inject a byte.
    space.write(GPA::new(base + 0x38), 4, 1 << 4);
    let pl011: Arc<Pl011Dt> = device_at(&build, &tree, "/uart@10000000");
    pl011.device().receive(b'Q');
    assert!(plic_pending(&space, 3));
    assert_eq!(space.read(GPA::new(base), 4), u64::from(b'Q'));
    pl011.reset();
}

#[test]
fn sifive_uart_probes_mmio_chardev_and_irq() {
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
                riscv,ndev = <64>;
            };
            serial@10010000 {
                compatible = "sifive,uart0";
                reg = <0x0 0x10010000 0x0 0x1000>;
                interrupt-parent = <&plic>;
                interrupts = <4>;
            };
        };
        "#,
    );
    let backends = TestBackends::with_chardev("/serial@10010000");
    let tx = Arc::clone(&backends.tx);
    let (build, _sysbus, space) = assemble(&tree, &backends);

    let base = 0x1001_0000u64;
    // Enable TX (TXCTRL at 0x08) and write a byte to TXFIFO (0x00).
    space.write(GPA::new(base + 0x08), 4, 1);
    space.write(GPA::new(base), 4, u64::from(b'S'));
    assert_eq!(*tx.lock().unwrap(), b"S");

    // Enable RX (RXCTRL at 0x0c) and RXWM interrupt (IE at 0x10 = bit 1).
    space.write(GPA::new(base + 0x0c), 4, 1);
    space.write(GPA::new(base + 0x10), 4, 2);
    let uart: Arc<SifiveUartDt> = device_at(&build, &tree, "/serial@10010000");
    uart.device().receive(b'K');
    assert!(plic_pending(&space, 4));
    assert_eq!(space.read(GPA::new(base + 0x04), 4), u64::from(b'K'));
    uart.reset();
}

#[test]
fn htif_probes_mmio_console_and_exit_power() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tree = compile_dts(
        dir.path(),
        r#"
        /dts-v1/;
        / {
            #address-cells = <2>;
            #size-cells = <2>;
            htif@40008000 {
                compatible = "ucb,htif0";
                reg = <0x0 0x40008000 0x0 0x10>;
            };
        };
        "#,
    );
    // Probes cleanly even without chardev or power backends.
    let (_build, _sysbus, _space) = assemble(&tree, &NoBackends);

    let backends = TestBackends::with_chardev("/htif@40008000");
    let tx = Arc::clone(&backends.tx);
    let reqs = Arc::clone(&backends.power_requests);
    let (build, _sysbus, space) = assemble(&tree, &backends);
    let htif: Arc<HtifDt> = device_at(&build, &tree, "/htif@40008000");

    let base = 0x4000_8000u64;
    // Console PUTC (dev=1, cmd=1, ch='H') written to tohost (offset 0x08).
    let putc = (1u64 << 56) | (1u64 << 48) | u64::from(b'H');
    space.write(GPA::new(base + 8), 8, putc);
    assert_eq!(*tx.lock().unwrap(), b"H");
    assert_eq!(
        space.read(GPA::new(base), 8) & 0x1ff,
        0x100 | u64::from(b'H')
    );

    // System exit 0 (dev=0, cmd=0, payload=1) -> Shutdown.
    space.write(GPA::new(base + 8), 8, 1);
    htif.reset();
    // System exit 7 (payload = (7 << 1) | 1) -> Fail(7).
    space.write(GPA::new(base + 8), 8, (7 << 1) | 1);
    assert_eq!(
        *reqs.lock().unwrap(),
        [PowerRequest::Shutdown, PowerRequest::Fail(7)]
    );
}

#[test]
fn pl031_probes_mmio_id_and_alarm_irq() {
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
                riscv,ndev = <64>;
            };
            rtc@10020000 {
                compatible = "arm,pl031";
                reg = <0x0 0x10020000 0x0 0x1000>;
                interrupt-parent = <&plic>;
                interrupts = <5>;
            };
        };
        "#,
    );
    let (build, _sysbus, space) = assemble(&tree, &NoBackends);
    let base = 0x1002_0000u64;
    assert_eq!(space.read(GPA::new(base + 0xfe0), 4), 0x31);
    // Load DR=10, MR=12, enable IMSC=1, then tick 2 seconds.
    space.write(GPA::new(base + 0x08), 4, 10);
    space.write(GPA::new(base + 0x04), 4, 12);
    space.write(GPA::new(base + 0x10), 4, 1);
    assert!(!plic_pending(&space, 5));

    let rtc: Arc<Pl031Dt> = device_at(&build, &tree, "/rtc@10020000");
    rtc.device().tick(2);
    assert_eq!(space.read(GPA::new(base), 4), 12);
    assert!(plic_pending(&space, 5));
    rtc.reset();
    assert_eq!(space.read(GPA::new(base), 4), 0);
}

#[test]
fn pl080_and_sifive_pdma_probe_mmio_and_dma_irq() {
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
                riscv,ndev = <64>;
            };
            pl080@10030000 {
                compatible = "arm,pl080";
                reg = <0x0 0x10030000 0x0 0x1000>;
                interrupt-parent = <&plic>;
                interrupts = <6 7 8>;
            };
            pdma@10100000 {
                compatible = "sifive,pdma0";
                reg = <0x0 0x10100000 0x0 0x100000>;
                interrupt-parent = <&plic>;
                interrupts = <9 10>;
            };
        };
        "#,
    );
    let (build, _sysbus, space) = assemble(&tree, &NoBackends);

    // Prepare a RAM address space for DMA transfers.
    let mut dma_root = MemoryRegion::container("dma", 0x1_0000);
    let (ram, _block) = MemoryRegion::ram("ram", 0x1_0000);
    dma_root.add_subregion(ram, GPA::new(0));
    let dma_space = Arc::new(AddressSpace::new(dma_root));
    dma_space.write_u32(GPA::new(0x100), 0xdead_beef);

    // PL080: check PrimeCell ID and perform a 4-byte copy with TC IRQ.
    let pl080_base = 0x1003_0000u64;
    assert_eq!(space.read(GPA::new(pl080_base + 0xfe0), 4), 0x80);
    let pl080: Arc<Pl080Dt> = device_at(&build, &tree, "/pl080@10030000");
    pl080.device().set_dma_address_space(Arc::clone(&dma_space));
    space.write(GPA::new(pl080_base + 0x30), 4, 1);
    space.write(GPA::new(pl080_base + 0x100), 4, 0x100);
    space.write(GPA::new(pl080_base + 0x104), 4, 0x200);
    space.write(GPA::new(pl080_base + 0x108), 4, 0);
    // TC_IRQ | DST_INC | SRC_INC | swidth=4 | dwidth=4 | len=1
    space.write(
        GPA::new(pl080_base + 0x10c),
        4,
        (1 << 31) | (1 << 27) | (1 << 26) | (2 << 21) | (2 << 18) | 1,
    );
    // ITC | ENABLE
    space.write(GPA::new(pl080_base + 0x110), 4, (1 << 15) | 1);
    assert_eq!(dma_space.read_u32(GPA::new(0x200)), 0xdead_beef);
    assert!(plic_pending(&space, 6));
    assert!(plic_pending(&space, 8));
    pl080.reset();

    // SiFive PDMA: copy 4 bytes from 0x100 to 0x300 with DONE_IE.
    let pdma_base = 0x1010_0000u64;
    let pdma: Arc<SifivePdmaDt> = device_at(&build, &tree, "/pdma@10100000");
    pdma.device().set_dma_address_space(Arc::clone(&dma_space));
    space.write(GPA::new(pdma_base), 4, 1);
    space.write(GPA::new(pdma_base + 0x08), 8, 4);
    space.write(GPA::new(pdma_base + 0x10), 8, 0x300);
    space.write(GPA::new(pdma_base + 0x18), 8, 0x100);
    // CLAIM | RUN | DONE_IE
    space.write(GPA::new(pdma_base), 4, 1 | (1 << 1) | (1 << 14));
    assert_eq!(dma_space.read_u32(GPA::new(0x300)), 0xdead_beef);
    assert!(plic_pending(&space, 9));
    pdma.reset();
}

#[test]
fn pl061_and_sifive_gpio_probe_mmio_and_irq() {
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
                riscv,ndev = <64>;
            };
            gpio0@10040000 {
                compatible = "arm,pl061";
                reg = <0x0 0x10040000 0x0 0x1000>;
                gpio-controller;
                #gpio-cells = <2>;
                interrupt-parent = <&plic>;
                interrupts = <11>;
            };
            gpio1@10050000 {
                compatible = "sifive,gpio0";
                reg = <0x0 0x10050000 0x0 0x1000>;
                gpio-controller;
                #gpio-cells = <2>;
                interrupt-parent = <&plic>;
                interrupts = <12 13>;
            };
        };
        "#,
    );
    let (build, _sysbus, space) = assemble(&tree, &NoBackends);

    // PL061: check PrimeCell ID and rising-edge IRQ on pin 0.
    let pl061_base = 0x1004_0000u64;
    assert_eq!(space.read(GPA::new(pl061_base + 0xfe0), 4), 0x61);
    space.write(GPA::new(pl061_base + 0x40c), 4, 1); // IEV rising
    space.write(GPA::new(pl061_base + 0x410), 4, 1); // IM enable pin 0
    let pl061: Arc<Pl061Dt> = device_at(&build, &tree, "/gpio0@10040000");
    pl061.device().set_gpio_input(0, true);
    assert!(plic_pending(&space, 11));
    pl061.reset();

    // SiFive GPIO: enable input + rising-edge IRQ on pin 1 -> PLIC source 13.
    let sg_base = 0x1005_0000u64;
    space.write(GPA::new(sg_base + 0x04), 4, 1 << 1); // INPUT_EN
    space.write(GPA::new(sg_base + 0x18), 4, 1 << 1); // RISE_IE
    let sg: Arc<SifiveGpioDt> = device_at(&build, &tree, "/gpio1@10050000");
    sg.device().set_input(1, true);
    assert_eq!(space.read(GPA::new(sg_base), 4) & (1 << 1), 1 << 1);
    assert!(plic_pending(&space, 13));
    sg.reset();
}

#[test]
fn sifive_pwm_and_sse_counter_timer_probe_mmio_and_irq() {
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
                riscv,ndev = <64>;
            };
            pwm@10060000 {
                compatible = "sifive,pwm0";
                reg = <0x0 0x10060000 0x0 0x1000>;
                clock-frequency = <1000000>;
                interrupt-parent = <&plic>;
                interrupts = <14 15>;
            };
            counter: counter@10070000 {
                compatible = "arm,sse-counter";
                reg = <0x0 0x10071000 0x0 0x1000>,
                      <0x0 0x10070000 0x0 0x1000>;
                reg-names = "status", "control";
                clock-frequency = <1000000>;
            };
            timer@10072000 {
                compatible = "arm,sse-timer";
                reg = <0x0 0x10072000 0x0 0x1000>;
                arm,counter = <&counter>;
                interrupt-parent = <&plic>;
                interrupts = <16>;
            };
            standalone@10073000 {
                compatible = "arm,sse-timer";
                reg = <0x0 0x10073000 0x0 0x1000>;
            };
        };
        "#,
    );
    let (build, _sysbus, space) = assemble(&tree, &NoBackends);

    // SiFive PWM: set cmp0 = 5, enable always (1 << 12), tick 5 us -> IRQ 14.
    let pwm_base = 0x1006_0000u64;
    space.write(GPA::new(pwm_base + 0x20), 4, 5);
    space.write(GPA::new(pwm_base), 4, 1 << 12);
    let pwm: Arc<SifivePwmDt> = device_at(&build, &tree, "/pwm@10060000");
    pwm.device().tick(5_000);
    assert!(plic_pending(&space, 14));
    pwm.reset();

    // SSE counter (honors reg-names order) + linked SSE timer.
    let ctrl_base = 0x1007_0000u64;
    let status_base = 0x1007_1000u64;
    let timer_base = 0x1007_2000u64;
    assert_eq!(space.read(GPA::new(ctrl_base + 0xfe0), 4), 0xba);
    assert_eq!(space.read(GPA::new(status_base + 0xfe0), 4), 0xbb);
    assert_eq!(space.read(GPA::new(timer_base + 0xfe0), 4), 0xb7);
    assert_eq!(space.read(GPA::new(0x1007_3000 + 0xfe0), 4), 0xb7);

    // Enable counter, set timer CVAL = 10 & CTL_ENABLE = 1, tick counter 10 us.
    space.write(GPA::new(ctrl_base), 4, 1);
    space.write(GPA::new(timer_base + 0x20), 4, 10);
    space.write(GPA::new(timer_base + 0x2c), 4, 1);
    assert!(!plic_pending(&space, 16));

    let counter: Arc<SseCounterDt> =
        device_at(&build, &tree, "/counter@10070000");
    let timer: Arc<SseTimerDt> = device_at(&build, &tree, "/timer@10072000");
    counter.device().tick(10_000);
    assert_eq!(space.read(GPA::new(status_base), 4), 10);
    assert!(plic_pending(&space, 16));
    timer.reset();
    counter.reset();
}

#[test]
fn misc_peripherals_probe_mmio_irq_and_power() {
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
                riscv,ndev = <64>;
            };
            aon@10000000 {
                compatible = "sifive,e310-aon";
                reg = <0x0 0x10000000 0x0 0x1000>;
                interrupt-parent = <&plic>;
                interrupts = <17>;
            };
            eprci@10008000 {
                compatible = "sifive,e310-prci";
                reg = <0x0 0x10008000 0x0 0x1000>;
            };
            uprci@10009000 {
                compatible = "sifive,fu540-c000-prci";
                reg = <0x0 0x10009000 0x0 0x1000>;
            };
            otp@1000a000 {
                compatible = "sifive,fu540-c000-otp";
                reg = <0x0 0x1000a000 0x0 0x1000>;
                machina,serial = <0x12345678>;
            };
            pvpanic@1000b000 {
                compatible = "qemu,pvpanic-mmio";
                reg = <0x0 0x1000b000 0x0 0x2>;
            };
            pl050@1000c000 {
                compatible = "arm,pl050";
                reg = <0x0 0x1000c000 0x0 0x1000>;
                interrupt-parent = <&plic>;
                interrupts = <18>;
            };
            ctrl@1000d000 {
                compatible = "machina,virt-ctrl";
                reg = <0x0 0x1000d000 0x0 0x100>;
            };
        };
        "#,
    );
    let backends = TestBackends::power_only();
    let reqs = Arc::clone(&backends.power_requests);
    let (build, _sysbus, space) = assemble(&tree, &backends);

    // SiFive E310 AON: unlock, set cmp0 = 0, enable always -> fires IRQ 17.
    let aon_base = 0x1000_0000u64;
    let aon: Arc<SifiveEAonDt> = device_at(&build, &tree, "/aon@10000000");
    space.write(
        GPA::new(aon_base + 0x1c),
        4,
        u64::from(SIFIVE_E_AON_WDOGKEY),
    );
    space.write(GPA::new(aon_base + 0x20), 4, 0);
    space.write(
        GPA::new(aon_base + 0x1c),
        4,
        u64::from(SIFIVE_E_AON_WDOGKEY),
    );
    space.write(GPA::new(aon_base), 4, 1 << 12);
    assert!(plic_pending(&space, 17));
    aon.reset();

    // SiFive E PRCI: HFROSCCFG ready/en default; writes keep RDY bit set.
    let eprci_base = 0x1000_8000u64;
    let eprci: Arc<SifiveEPrciDt> = device_at(&build, &tree, "/eprci@10008000");
    assert_eq!(space.read(GPA::new(eprci_base), 4), 0xc000_0000);
    space.write(GPA::new(eprci_base + 0x0c), 4, 0x2a);
    assert_eq!(space.read(GPA::new(eprci_base + 0x0c), 4), 0x2a);
    eprci.reset();
    assert_eq!(space.read(GPA::new(eprci_base + 0x0c), 4), 1 << 8);

    // SiFive FU540 PRCI: CORECLKSEL defaults to 1, writable.
    let uprci_base = 0x1000_9000u64;
    let uprci: Arc<SifiveUPrciDt> = device_at(&build, &tree, "/uprci@10009000");
    assert_eq!(space.read(GPA::new(uprci_base + 0x24), 4), 1);
    space.write(GPA::new(uprci_base + 0x24), 4, 0);
    assert_eq!(space.read(GPA::new(uprci_base + 0x24), 4), 0);
    uprci.reset();
    assert_eq!(space.read(GPA::new(uprci_base + 0x24), 4), 1);

    // SiFive FU540 OTP: preloaded serial at fuse 0xfc and ~serial at 0xfd.
    let otp_base = 0x1000_a000u64;
    let _otp: Arc<SifiveUOtpDt> = device_at(&build, &tree, "/otp@1000a000");
    space.write(GPA::new(otp_base + 0x0c), 4, 1); // PCE
    space.write(GPA::new(otp_base + 0x1c), 4, 1); // PDSTB
    space.write(GPA::new(otp_base + 0x34), 4, 1); // PTRIM
    space.write(GPA::new(otp_base), 4, 0xfc); // PA
    assert_eq!(space.read(GPA::new(otp_base + 0x18), 4), 0x1234_5678);
    space.write(GPA::new(otp_base), 4, 0xfd);
    assert_eq!(
        space.read(GPA::new(otp_base + 0x18), 4),
        !0x1234_5678u32 as u64
    );

    // pvpanic: reads supported mask 0x7, writes dispatch power requests.
    let pv_base = 0x1000_b000u64;
    let _pv: Arc<PvpanicDt> = device_at(&build, &tree, "/pvpanic@1000b000");
    assert_eq!(space.read(GPA::new(pv_base), 1), 0x7);
    space.write(GPA::new(pv_base), 1, 1); // PANICKED
    space.write(GPA::new(pv_base), 1, 4); // SHUTDOWN

    // PL050: PrimeCell ID, enable RX interrupt (CR = 0x10), write data -> IRQ.
    let pl050_base = 0x1000_c000u64;
    assert_eq!(space.read(GPA::new(pl050_base + 0xfe0), 4), 0x50);
    let pl050: Arc<Pl050Dt> = device_at(&build, &tree, "/pl050@1000c000");
    space.write(GPA::new(pl050_base), 4, 0x10);
    space.write(GPA::new(pl050_base + 0x08), 4, 0xaa);
    assert!(plic_pending(&space, 18));
    assert_eq!(space.read(GPA::new(pl050_base + 0x08), 4), 0xfe);
    pl050.reset();

    // virt-ctrl: FEATURES == 1, CMD 1/2/3 -> Reset/Shutdown/Fail(1).
    let ctrl_base = 0x1000_d000u64;
    let _ctrl: Arc<VirtCtrlDt> = device_at(&build, &tree, "/ctrl@1000d000");
    assert_eq!(space.read(GPA::new(ctrl_base), 4), 1);
    space.write(GPA::new(ctrl_base + 4), 4, 1);
    space.write(GPA::new(ctrl_base + 4), 4, 2);
    space.write(GPA::new(ctrl_base + 4), 4, 3);

    assert_eq!(
        *reqs.lock().unwrap(),
        [
            PowerRequest::Fail(1),
            PowerRequest::Shutdown,
            PowerRequest::Reset,
            PowerRequest::Shutdown,
            PowerRequest::Fail(1),
        ]
    );
}

#[test]
fn aplic_direct_mode_and_imsic_probe_and_deliver_irqs() {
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
            aplic: aplic@c000000 {
                compatible = "riscv,aplic";
                reg = <0x0 0x0c000000 0x0 0x8000>;
                interrupt-controller;
                #interrupt-cells = <2>;
                riscv,num-sources = <32>;
                interrupts-extended = <&cpu0_intc 11>;
            };
            imsic: imsic@24000000 {
                compatible = "riscv,imsics";
                reg = <0x0 0x24000000 0x0 0x1000>;
                interrupt-controller;
                msi-controller;
                #interrupt-cells = <0>;
                riscv,num-ids = <63>;
                interrupts-extended = <&cpu0_intc 9>;
            };
            aplic_msi@d000000 {
                compatible = "riscv,aplic";
                reg = <0x0 0x0d000000 0x0 0x4000>;
                interrupt-controller;
                #interrupt-cells = <2>;
                riscv,num-sources = <16>;
                msi-parent = <&imsic>;
            };
        };
        "#,
    );
    let (build, _sysbus, space) = assemble(&tree, &NoBackends);
    let hart0: Arc<RiscvHartDt> = device_at(&build, &tree, "/cpus/cpu@0");
    let aplic_dt: Arc<RiscvAplicDt> =
        device_at(&build, &tree, "/aplic@c000000");
    let imsic_dt: Arc<RiscvImsicDt> =
        device_at(&build, &tree, "/imsic@24000000");
    let _msi_aplic: Arc<RiscvAplicDt> =
        device_at(&build, &tree, "/aplic_msi@d000000");

    // APLIC direct mode: source 5 level-high -> hart0 MEI (bit 11).
    let aplic_base = 0x0c00_0000u64;
    let aplic_node = tree.node_by_path("/aplic@c000000").expect("aplic node");
    let line = build.irq_domains()[&aplic_node]
        .map(&[5, 4])
        .expect("map source 5");
    // DOMAINCFG.IE = 1<<8; SOURCECFG[5] = LEVEL_HIGH (6); SETIENUM = 5;
    // IDC0 IDELIVERY = 1.
    space.write(GPA::new(aplic_base), 4, 1 << 8);
    space.write(GPA::new(aplic_base + 5 * 4), 4, 6);
    space.write(GPA::new(aplic_base + 0x1edc), 4, 5);
    space.write(GPA::new(aplic_base + 0x4000), 4, 1);
    line.raise();
    assert_eq!(hart0.mip().load(Ordering::SeqCst), 1 << 11);
    line.lower();
    let claimed = space.read(GPA::new(aplic_base + 0x401c), 4);
    assert_eq!(claimed >> 16, 5);
    assert_eq!(hart0.mip().load(Ordering::SeqCst), 0);
    aplic_dt.reset();

    // IMSIC: enable S-mode eidelivery + eie0 bit 3 via AIA rmw, then doorbell.
    let mut old = 0u64;
    let s_eidelivery = (64u64 << 24) | (1u64 << 16) | 0x70;
    let s_eie0 = (64u64 << 24) | (1u64 << 16) | 0xc0;
    assert_eq!(imsic_dt.device().rmw(s_eidelivery, &mut old, 1, 1), 0);
    assert_eq!(imsic_dt.device().rmw(s_eie0, &mut old, 1 << 3, 1 << 3), 0);
    space.write(GPA::new(0x2400_0000), 4, 3);
    assert_eq!(hart0.mip().load(Ordering::SeqCst), 1 << 9);
    imsic_dt.reset();
    assert_eq!(hart0.mip().load(Ordering::SeqCst), 0);
}

#[test]
fn peripherals_reject_too_small_windows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = driver_registry().expect("registry");
    let backends = TestBackends::power_only();

    let cases = [
        ("arm,pl011", 0x100u32),
        ("sifive,uart0", 0x10u32),
        ("ucb,htif0", 0x8u32),
        ("loongson,ls7a-rtc", 0x40u32),
        ("arm,pl031", 0x100u32),
        ("arm,pl080", 0x100u32),
        ("sifive,pdma0", 0x1000u32),
        ("arm,pl061", 0x100u32),
        ("sifive,gpio0", 0x20u32),
        ("sifive,pwm0", 0x20u32),
        ("arm,sse-counter", 0x100u32),
        ("arm,sse-timer", 0x100u32),
        ("sifive,e310-aon", 0x40u32),
        ("sifive,e310-prci", 0x8u32),
        ("sifive,fu540-c000-prci", 0x10u32),
        ("sifive,fu540-c000-otp", 0x20u32),
        ("qemu,pvpanic-mmio", 0x1u32),
        ("arm,pl050", 0x100u32),
        ("machina,virt-ctrl", 0x4u32),
        ("loongson,liointc-2.0", 0x40u32),
        ("riscv,imsics", 0x800u32),
        ("machina,loongarch-test-finisher", 0x2u32),
    ];
    for (compat, size) in cases {
        let dts = format!(
            r#"
            /dts-v1/;
            / {{
                #address-cells = <2>;
                #size-cells = <2>;
                dev@10000000 {{
                    compatible = "{compat}";
                    reg = <0x0 0x10000000 0x0 {size:#x}>;
                }};
            }};
            "#
        );
        let tree = compile_dts(dir.path(), &dts);
        let mut sysbus = SysBus::new("sysbus0");
        let err = match DtBuild::probe_all(
            &tree,
            &registry,
            &mut sysbus,
            &backends,
        ) {
            Ok(_) => panic!("{compat} window {size:#x} must fail"),
            Err(err) => err,
        };
        assert!(
            matches!(&err, DtError::InvalidProperty { node, prop, .. }
                if node == "/dev@10000000" && prop == "reg"),
            "{compat}: {err:?}"
        );
    }
}

#[test]
fn registry_lists_every_t916_compatible() {
    driver_registry().expect("no duplicate compatibles");
    let names: BTreeSet<&str> = list_compatibles()
        .into_iter()
        .map(|e| e.compatible)
        .collect();
    for compat in [
        "loongarch,la464",
        "loongson,la464",
        "loongson,cpu-interrupt-controller",
        "loongson,ipi",
        "loongson,ls2k2000-eiointc",
        "loongson,htvec-1.0",
        "loongson,pch-pic-1.0",
        "loongson,pch-msi-1.0",
        "loongson,liointc-2.0",
        "loongson,ls7a-rtc",
        "machina,loongarch-test-finisher",
        "arm,pl011",
        "sifive,uart0",
        "ucb,htif0",
        "arm,pl031",
        "arm,pl080",
        "sifive,pdma0",
        "arm,pl061",
        "sifive,gpio0",
        "sifive,pwm0",
        "arm,sse-counter",
        "arm,sse-timer",
        "sifive,e310-aon",
        "sifive,e310-prci",
        "sifive,e-prci0",
        "sifive,fu540-c000-prci",
        "sifive,fu540-c000-otp",
        "qemu,pvpanic-mmio",
        "arm,pl050",
        "machina,virt-ctrl",
        "riscv,aplic",
        "riscv,imsics",
        "riscv,imsic",
    ] {
        assert!(names.contains(compat), "missing compatible {compat}");
    }
}
