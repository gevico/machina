//! Centralized regression tests for virtual interconnects, multi machine
//! sessions, and external devicetree overlay device overrides.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use machina_hw_core::dt::PowerRequest;
use machina_hw_core::interconnect::{
    CanFrame, LinkFaultConfig, VirtualCanBus, VirtualEthernetHub,
    VirtualUartLink,
};
use machina_hw_misc::dt::FaultStubDt;
use machina_platform::{
    build_machine, build_machine_from_dts, BiosMode, HwRoot, Machine,
    MachineOptions, MachineRunResult, MultiMachineSession, RuntimeBackends,
    SerialSpec,
};

fn work_tempdir() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/test-tmp");
    fs::create_dir_all(&base).expect("create test work directory");
    tempfile::tempdir_in(&base).expect("create temp directory")
}

fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, bytes).expect("write fixture file");
    p
}

fn make_elf64_riscv(entry: u64, payload: &[u8]) -> Vec<u8> {
    let header_len: usize = 64 + 56;
    let mut buf = vec![0u8; header_len + payload.len()];
    buf[0..4].copy_from_slice(b"\x7fELF");
    buf[4] = 2; // ELFCLASS64
    buf[5] = 1; // ELFDATA2LSB
    buf[6] = 1; // EV_CURRENT
    buf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    buf[18..20].copy_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    buf[20..24].copy_from_slice(&1u32.to_le_bytes());
    buf[24..32].copy_from_slice(&entry.to_le_bytes());
    buf[32..40].copy_from_slice(&64u64.to_le_bytes());
    buf[52..54].copy_from_slice(&64u16.to_le_bytes());
    buf[54..56].copy_from_slice(&56u16.to_le_bytes());
    buf[56..58].copy_from_slice(&1u16.to_le_bytes());

    let ph = &mut buf[64..120];
    ph[0..4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    ph[4..8].copy_from_slice(&7u32.to_le_bytes()); // PF_R|W|X
    ph[8..16].copy_from_slice(&(header_len as u64).to_le_bytes());
    ph[16..24].copy_from_slice(&entry.to_le_bytes());
    ph[24..32].copy_from_slice(&entry.to_le_bytes());
    ph[32..40].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    ph[40..48].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    ph[48..56].copy_from_slice(&4096u64.to_le_bytes());

    buf[header_len..].copy_from_slice(payload);
    buf
}

fn insns_to_bytes(insns: &[u32]) -> Vec<u8> {
    insns.iter().flat_map(|i| i.to_le_bytes()).collect()
}

fn rv_lui(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0x37
}

fn rv_addi(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

fn rv_andi(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xfff) << 20)
        | (rs1 << 15)
        | (7 << 12)
        | (rd << 7)
        | 0x13
}

fn rv_lbu(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xfff) << 20)
        | (rs1 << 15)
        | (4 << 12)
        | (rd << 7)
        | 0x03
}

fn rv_lw(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xfff) << 20)
        | (rs1 << 15)
        | (2 << 12)
        | (rd << 7)
        | 0x03
}

fn rv_sb(rs2: u32, rs1: u32, imm12: i32) -> u32 {
    let imm = (imm12 as u32) & 0xfff;
    ((imm >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | ((imm & 0x1f) << 7) | 0x23
}

fn rv_sw(rs2: u32, rs1: u32, imm12: i32) -> u32 {
    let imm = (imm12 as u32) & 0xfff;
    ((imm >> 5) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (2 << 12)
        | ((imm & 0x1f) << 7)
        | 0x23
}

fn rv_beq(rs1: u32, rs2: u32, imm13: i32) -> u32 {
    let imm = imm13 as u32;
    let b12 = (imm >> 12) & 1;
    let b11 = (imm >> 11) & 1;
    let b10_5 = (imm >> 5) & 0x3f;
    let b4_1 = (imm >> 1) & 0xf;
    (b12 << 31)
        | (b10_5 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (b4_1 << 8)
        | (b11 << 7)
        | 0x63
}

fn rv_bne(rs1: u32, rs2: u32, imm13: i32) -> u32 {
    let imm = imm13 as u32;
    let b12 = (imm >> 12) & 1;
    let b11 = (imm >> 11) & 1;
    let b10_5 = (imm >> 5) & 0x3f;
    let b4_1 = (imm >> 1) & 0xf;
    (b12 << 31)
        | (b10_5 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (1 << 12)
        | (b4_1 << 8)
        | (b11 << 7)
        | 0x63
}

fn rv_jal(rd: u32, imm21: i32) -> u32 {
    let imm = imm21 as u32;
    let b20 = (imm >> 20) & 1;
    let b10_1 = (imm >> 1) & 0x3ff;
    let b11 = (imm >> 11) & 1;
    let b19_12 = (imm >> 12) & 0xff;
    (b20 << 31)
        | (b10_1 << 21)
        | (b11 << 20)
        | (b19_12 << 12)
        | (rd << 7)
        | 0x6f
}

/// Emits instructions loading signed 32 bit `val` into `rd` (sign extended on
/// RV64 to match `lw`).
fn rv_load_i32(insns: &mut Vec<u32>, rd: u32, val: i32) {
    let u = val as u32;
    let hi = u.wrapping_add(0x800) >> 12;
    let lo = u.wrapping_sub(hi << 12) as i32;
    insns.push(rv_lui(rd, hi));
    if lo != 0 {
        insns.push(rv_addi(rd, rd, lo));
    }
}

const PEER_RV_DTS: &str = r#"/dts-v1/;

/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "acme,peer-rv64";

    aliases {
        serial0 = &uart0;
    };

    chosen {
        stdout-path = "serial0";
        machina,boot-protocol = "elf";
    };

    cpus {
        #address-cells = <1>;
        #size-cells = <0>;

        cpu0: cpu@0 {
            device_type = "cpu";
            compatible = "riscv";
            reg = <0>;
            riscv,isa = "rv64imafdc";
            mmu-type = "riscv,sv39";
            cpu0_intc: interrupt-controller {
                #interrupt-cells = <1>;
                interrupt-controller;
                compatible = "riscv,cpu-intc";
            };
        };
    };

    memory@80000000 {
        device_type = "memory";
        reg = <0x0 0x80000000 0x0 0x01000000>;
    };

    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;

        uart0: serial@20000000 {
            compatible = "ns16550a";
            reg = <0x0 0x20000000 0x0 0x100>;
        };

        test0: test@20010000 {
            compatible = "sifive,test0";
            reg = <0x0 0x20010000 0x0 0x1000>;
        };
    };
};
"#;

fn run_machine_with_timeout(
    machine: &mut Machine,
    timeout: Duration,
) -> MachineRunResult {
    let stop = Arc::clone(machine.stop_signal());
    let done = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let timed_out_bg = Arc::clone(&timed_out);
    let watcher = std::thread::spawn(move || {
        let start = Instant::now();
        while !done_bg.load(Ordering::Acquire) {
            if start.elapsed() >= timeout {
                timed_out_bg.store(true, Ordering::Release);
                stop.stop();
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let res = machine.run().expect("run machine");
    done.store(true, Ordering::Release);
    watcher.join().expect("join watchdog");
    assert!(
        !timed_out.load(Ordering::Acquire),
        "machine run exceeded {timeout:?}"
    );
    res
}

/// Emits a guest routine that sends `tx_first`, polls UART0 to receive and
/// verify `expect_rx`, optionally sends `tx_after`, then exits PASS or FAIL.
fn build_uart_peer_elf(
    tx_first: &[u8],
    expect_rx: &[u8],
    tx_after: &[u8],
) -> Vec<u8> {
    let mut insns = Vec::new();
    // x1 = 0x2000_0000 (UART0), x3 = 0x2001_0000 (sifive,test0).
    insns.push(rv_lui(1, 0x20000));
    insns.push(rv_lui(3, 0x20010));

    for &b in tx_first {
        insns.push(rv_addi(2, 0, i32::from(b)));
        insns.push(rv_sb(2, 1, 0));
    }

    let mut fail_patches = Vec::new();
    for &expected in expect_rx {
        // Poll LSR (offset 5) bit 0 (Data Ready).
        insns.push(rv_lbu(5, 1, 5));
        insns.push(rv_andi(5, 5, 1));
        insns.push(rv_beq(5, 0, -8));
        // Read RBR (offset 0) and compare against expected byte.
        insns.push(rv_lbu(6, 1, 0));
        insns.push(rv_addi(7, 0, i32::from(expected)));
        fail_patches.push(insns.len());
        insns.push(0); // patched to bne x6, x7, fail_label
    }

    for &b in tx_after {
        insns.push(rv_addi(2, 0, i32::from(b)));
        insns.push(rv_sb(2, 1, 0));
    }

    // PASS: write 0x5555 to sifive,test0.
    insns.push(rv_lui(4, 0x5));
    insns.push(rv_addi(4, 4, 0x555));
    insns.push(rv_sw(4, 3, 0));
    insns.push(rv_jal(0, 0));

    // FAIL: write 0x3333 to sifive,test0.
    let fail_idx = insns.len();
    insns.push(rv_lui(4, 0x3));
    insns.push(rv_addi(4, 4, 0x333));
    insns.push(rv_sw(4, 3, 0));
    insns.push(rv_jal(0, 0));

    for patch_idx in fail_patches {
        let off = ((fail_idx as isize - patch_idx as isize) * 4) as i32;
        insns[patch_idx] = rv_bne(6, 7, off);
    }

    make_elf64_riscv(0x8000_0000, &insns_to_bytes(&insns))
}

fn make_eth_frame(dst: [u8; 6], src: [u8; 6], payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.extend_from_slice(&dst);
    frame.extend_from_slice(&src);
    frame.extend_from_slice(&0x0800u16.to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

#[test]
fn virtual_uart_link_bidirectional_callbacks_and_faults() {
    // 1. Polling consumer mode (no input callback installed).
    let link = VirtualUartLink::new();
    let mut a = link.endpoint_a();
    let mut b = link.endpoint_b();

    assert!(!a.can_read());
    assert!(!b.can_read());

    a.write(b'H');
    a.write(b'i');
    assert!(b.can_read());
    assert_eq!(b.read(), Some(b'H'));
    assert_eq!(b.read(), Some(b'i'));
    assert_eq!(b.read(), None);
    assert_eq!(link.bytes_a_to_b(), 2);

    b.write(b'!');
    assert!(a.can_read());
    assert_eq!(a.read(), Some(b'!'));
    assert_eq!(link.bytes_b_to_a(), 1);

    // Fault injection: disconnect A->B while B->A stays active.
    link.set_fault_a_to_b(LinkFaultConfig {
        disconnected: true,
        drop_next: 0,
        corrupt_xor: 0,
    });
    a.write(b'X');
    assert!(!b.can_read());
    b.write(b'Y');
    assert_eq!(a.read(), Some(b'Y'));

    // Fault injection: drop next 2 bytes and XOR corrupt subsequent byte.
    link.set_fault_a_to_b(LinkFaultConfig {
        disconnected: false,
        drop_next: 2,
        corrupt_xor: 0x0f,
    });
    a.write(0x10); // dropped
    a.write(0x20); // dropped
    a.write(0x30); // delivered as 0x30 ^ 0x0f = 0x3f
    assert_eq!(b.read(), Some(0x3f));
    assert_eq!(b.read(), None);
    assert_eq!(link.bytes_a_to_b(), 3);

    // 2. Callback delivery consumes bytes without retaining them in rx_queue.
    link.set_fault_a_to_b(LinkFaultConfig::default());
    a.write(b'P'); // pre-queued byte flushed on start_input
    assert!(b.can_read());

    let cb_b = Arc::new(Mutex::new(Vec::new()));
    let cb_b_clone = Arc::clone(&cb_b);
    b.start_input(Arc::new(Mutex::new(move |byte| {
        cb_b_clone.lock().unwrap().push(byte);
    })));
    assert!(!b.can_read());
    assert_eq!(b.read(), None);
    assert_eq!(*cb_b.lock().unwrap(), vec![b'P']);

    a.write(b'Q');
    a.write(b'R');
    assert_eq!(*cb_b.lock().unwrap(), vec![b'P', b'Q', b'R']);
    assert!(!b.can_read());
    assert_eq!(b.read(), None);
}

#[test]
fn multi_machine_session_two_riscv_guests_uart_handshake() {
    let dir = work_tempdir();
    let dts = write_file(dir.path(), "peer_rv.dts", PEER_RV_DTS.as_bytes());
    let elf_a = build_uart_peer_elf(b"PING", b"PONG", b"");
    let elf_b = build_uart_peer_elf(b"", b"PING", b"PONG");
    let kernel_a = write_file(dir.path(), "node_a.elf", &elf_a);
    let kernel_b = write_file(dir.path(), "node_b.elf", &elf_b);

    let opts_a = MachineOptions {
        kernel: Some(kernel_a),
        serials: vec![SerialSpec::Null],
        ..MachineOptions::default()
    };

    let opts_b = MachineOptions {
        kernel: Some(kernel_b),
        serials: vec![SerialSpec::Null],
        ..MachineOptions::default()
    };

    let backends = RuntimeBackends::new();
    let machine_a = build_machine_from_dts(&dts, None, &opts_a, &backends)
        .expect("build machine A");
    let machine_b = build_machine_from_dts(&dts, None, &opts_b, &backends)
        .expect("build machine B");

    let mut session = MultiMachineSession::new();
    session.add_machine("node_a", machine_a).expect("add A");
    session.add_machine("node_b", machine_b).expect("add B");
    let link = session
        .connect_uart_link("node_a", 0, "node_b", 0)
        .expect("connect virtual UART link");

    let stop_handle = session.stop_handle();
    let done = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let timed_out_bg = Arc::clone(&timed_out);
    let watcher = std::thread::spawn(move || {
        let start = Instant::now();
        while !done_bg.load(Ordering::Acquire) {
            if start.elapsed() >= Duration::from_secs(10) {
                timed_out_bg.store(true, Ordering::Release);
                stop_handle.stop_all();
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });

    let results = session.run_all().expect("run multi machine session");
    done.store(true, Ordering::Release);
    watcher.join().expect("join session watchdog");
    assert!(
        !timed_out.load(Ordering::Acquire),
        "two machine UART handshake timed out"
    );

    assert_eq!(results["node_a"].power, Some(PowerRequest::Shutdown));
    assert_eq!(results["node_b"].power, Some(PowerRequest::Shutdown));
    assert_eq!(link.bytes_a_to_b(), 4);
    assert_eq!(link.bytes_b_to_a(), 4);
}

#[test]
fn virtual_can_bus_broadcast_loopback_suppression_and_faults() {
    let bus = VirtualCanBus::new();
    let node_a = bus.attach("ecu_a");
    let node_b = bus.attach("ecu_b");
    let node_c = bus.attach("ecu_c");
    assert_eq!(node_a.name(), "ecu_a");

    let cb_seen = Arc::new(Mutex::new(Vec::new()));
    let cb_clone = Arc::clone(&cb_seen);
    node_c.set_rx_callback(move |frame| {
        cb_clone.lock().unwrap().push(frame);
    });

    // 3 node broadcast: B and C receive, sender A does not loop back.
    let frame = CanFrame::new(0x123, false, &[1, 2, 3, 4]);
    node_a.send(frame);
    assert_eq!(bus.frames_sent(), 1);
    assert_eq!(node_a.pending(), 0);
    assert_eq!(node_a.recv(), None);
    assert_eq!(node_b.pending(), 1);
    assert_eq!(node_c.pending(), 1);
    assert_eq!(node_b.recv(), Some(frame));
    assert_eq!(node_c.recv(), Some(frame));
    assert_eq!(*cb_seen.lock().unwrap(), vec![frame]);

    // Extended ID and 8 byte truncation.
    let long =
        CanFrame::new(0x1fff_0001, true, &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
    assert_eq!(long.len, 8);
    assert!(long.extended);

    // Fault injection: drop next frame, then XOR corrupt payload bytes.
    bus.set_fault(LinkFaultConfig {
        disconnected: false,
        drop_next: 1,
        corrupt_xor: 0xaa,
    });
    node_b.send(frame); // dropped
    assert_eq!(node_a.pending(), 0);
    assert_eq!(node_c.pending(), 0);
    assert_eq!(bus.frames_sent(), 1);

    node_b.send(frame); // corrupted payload
    let corrupted = node_a.recv().expect("receive corrupted CAN frame");
    assert_eq!(corrupted.id, 0x123);
    assert_eq!(
        &corrupted.data[..4],
        &[1 ^ 0xaa, 2 ^ 0xaa, 3 ^ 0xaa, 4 ^ 0xaa]
    );
    assert_eq!(node_c.recv(), Some(corrupted));

    // Disconnect drops all subsequent frames.
    bus.set_fault(LinkFaultConfig {
        disconnected: true,
        drop_next: 0,
        corrupt_xor: 0,
    });
    node_a.send(frame);
    assert_eq!(node_b.pending(), 0);
    assert_eq!(node_c.pending(), 0);
}

#[test]
fn virtual_ethernet_hub_mac_learning_unicast_broadcast_and_faults() {
    let hub = VirtualEthernetHub::new();
    let p0 = hub.add_port("nic0");
    let p1 = hub.add_port("nic1");
    let p2 = hub.add_port("nic2");
    assert_eq!(p0.port_id(), 0);
    assert_eq!(p1.port_id(), 1);
    assert_eq!(p2.port_id(), 2);

    let mac_a = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
    let mac_b = [0x02, 0x00, 0x00, 0x00, 0x00, 0x02];
    let bcast = [0xff; 6];

    // Broadcast from port 0 floods to port 1 and port 2 and learns MAC A.
    let arp = make_eth_frame(bcast, mac_a, b"WHOHAS");
    p0.send_frame(&arp);
    assert_eq!(hub.learned_port(mac_a), Some(0));
    assert_eq!(p0.pending(), 0);
    assert_eq!(p1.recv_frame(), Some(arp.clone()));
    assert_eq!(p2.recv_frame(), Some(arp));

    // Unicast from port 1 to learned MAC A reaches port 0 only, never port 2.
    let reply = make_eth_frame(mac_a, mac_b, b"IAMB");
    p1.send_frame(&reply);
    assert_eq!(hub.learned_port(mac_b), Some(1));
    assert_eq!(p0.recv_frame(), Some(reply));
    assert_eq!(p1.pending(), 0);
    assert_eq!(p2.pending(), 0);

    // Unicast from port 0 to learned MAC B reaches port 1 only.
    let data = make_eth_frame(mac_b, mac_a, b"HELLO");
    p0.send_frame(&data);
    assert_eq!(p1.recv_frame(), Some(data.clone()));
    assert_eq!(p2.pending(), 0);

    // Port fault: drop_next on egress port 1 drops one frame, then delivers.
    hub.set_port_fault(
        p1.port_id(),
        LinkFaultConfig {
            disconnected: false,
            drop_next: 1,
            corrupt_xor: 0x55,
        },
    );
    p0.send_frame(&data); // dropped on port 1
    assert_eq!(p1.pending(), 0);

    p0.send_frame(&data); // delivered with XOR payload corruption
    let rx = p1.recv_frame().expect("corrupted Ethernet frame");
    // Ethernet header bytes 0..14 remain intact; payload is XORed with 0x55.
    assert_eq!(&rx[..14], &data[..14]);
    let expected_payload: Vec<u8> = b"HELLO".iter().map(|b| b ^ 0x55).collect();
    assert_eq!(&rx[14..], expected_payload.as_slice());
}

#[cfg(unix)]
#[test]
fn hub_net_backend_integrates_with_virtio_net_rx_tx() {
    use machina_core::address::GPA;
    use machina_hw_core::irq::{IrqLine, IrqSink};
    use machina_hw_core::net::{HubNetBackend, NetBackend};
    use machina_hw_virtio::mmio::VirtioMmio;
    use machina_hw_virtio::net::{VirtioNet, VIRTIO_NET_HDR_SIZE_BASE};
    use machina_hw_virtio::queue::VirtQueue;
    use machina_hw_virtio::VirtioDevice;
    use machina_memory::address_space::AddressSpace;
    use machina_memory::region::{MemoryRegion, MmioOps};

    struct AtomicSink(AtomicBool);
    impl IrqSink for AtomicSink {
        fn set_irq(&self, _irq: u32, level: bool) {
            self.0.store(level, Ordering::Release);
        }
    }

    let hub = VirtualEthernetHub::new();
    let backend_a =
        Arc::new(HubNetBackend::new(hub.add_port("vm0")).expect("hub net a"));
    let backend_b =
        Arc::new(HubNetBackend::new(hub.add_port("vm1")).expect("hub net b"));

    // Empty backend returns WouldBlock.
    let mut empty_buf = [0u8; 64];
    let err = backend_b.read_packet(&mut empty_buf).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);

    // Direct backend round trip via VirtualEthernetHub.
    let mac_a = [0x52, 0x54, 0x00, 0x00, 0x00, 0x01];
    let mac_b = [0x52, 0x54, 0x00, 0x00, 0x00, 0x02];
    let probe = make_eth_frame(mac_b, mac_a, b"HUB_PROBE");
    assert_eq!(backend_a.write_packet(&probe).unwrap(), probe.len());
    let mut got = [0u8; 128];
    let n = backend_b.read_packet(&mut got).unwrap();
    assert_eq!(&got[..n], probe.as_slice());

    // End to end VirtioNet TX on node A -> HubNetBackend -> VirtioMmio RX
    // worker on node B writing directly into node B guest RAM.
    const RAM_BASE: u64 = 0x8000_0000;
    let make_ram = || {
        let mut root = MemoryRegion::container("dma", u64::MAX);
        let (ram, _) = MemoryRegion::ram("ram", 2 * 1024 * 1024);
        root.add_subregion(ram, GPA::new(RAM_BASE));
        Arc::new(AddressSpace::new(root))
    };
    let space_a = make_ram();
    let space_b = make_ram();

    let mut net_a =
        VirtioNet::new(Arc::clone(&backend_a) as Arc<dyn NetBackend>, mac_a);
    let net_b =
        VirtioNet::new(Arc::clone(&backend_b) as Arc<dyn NetBackend>, mac_b);
    let sink_b = Arc::new(AtomicSink(AtomicBool::new(false)));
    let mmio_b = VirtioMmio::new(
        Box::new(net_b),
        IrqLine::new(Arc::clone(&sink_b) as Arc<dyn IrqSink>, 1),
        Arc::clone(&space_b),
    );

    // Prepare node B RX virtqueue 0.
    let rx_desc = 0x10000u64;
    let rx_avail = 0x11000u64;
    let rx_used = 0x12000u64;
    let rx_buf = 0x13000u64;
    let mut desc = [0u8; 16];
    desc[0..8].copy_from_slice(&(RAM_BASE + rx_buf).to_le_bytes());
    desc[8..12].copy_from_slice(&2048u32.to_le_bytes());
    desc[12..14].copy_from_slice(&2u16.to_le_bytes()); // VRING_DESC_F_WRITE
    assert!(space_b.write_bytes(GPA::new(RAM_BASE + rx_desc), &desc));
    let mut avail = [0u8; 6];
    avail[2..4].copy_from_slice(&1u16.to_le_bytes());
    assert!(space_b.write_bytes(GPA::new(RAM_BASE + rx_avail), &avail));
    assert!(space_b.write_bytes(GPA::new(RAM_BASE + rx_used), &[0u8; 4]));

    mmio_b.write(0x030, 4, 0);
    mmio_b.write(0x038, 4, 16);
    mmio_b.write(0x080, 4, (RAM_BASE + rx_desc) & 0xffff_ffff);
    mmio_b.write(0x084, 4, (RAM_BASE + rx_desc) >> 32);
    mmio_b.write(0x090, 4, (RAM_BASE + rx_avail) & 0xffff_ffff);
    mmio_b.write(0x094, 4, (RAM_BASE + rx_avail) >> 32);
    mmio_b.write(0x0a0, 4, (RAM_BASE + rx_used) & 0xffff_ffff);
    mmio_b.write(0x0a4, 4, (RAM_BASE + rx_used) >> 32);
    mmio_b.write(0x044, 4, 1);
    mmio_b.write(0x070, 4, 0x0f); // DRIVER_OK

    // Prepare node A TX virtqueue 1 with an Ethernet frame.
    let wire_frame = make_eth_frame(mac_b, mac_a, b"VIRTIO_HUB_E2E");
    let hdr = VIRTIO_NET_HDR_SIZE_BASE;
    let mut tx_packet = vec![0u8; hdr + wire_frame.len()];
    tx_packet[hdr..].copy_from_slice(&wire_frame);
    let tx_desc = 0x1000u64;
    let tx_avail = 0x2000u64;
    let tx_used = 0x3000u64;
    let tx_data = 0x4000u64;
    assert!(space_a.write_bytes(GPA::new(RAM_BASE + tx_data), &tx_packet));
    let mut tdesc = [0u8; 16];
    tdesc[0..8].copy_from_slice(&(RAM_BASE + tx_data).to_le_bytes());
    tdesc[8..12].copy_from_slice(&(tx_packet.len() as u32).to_le_bytes());
    assert!(space_a.write_bytes(GPA::new(RAM_BASE + tx_desc), &tdesc));
    assert!(space_a.write_bytes(GPA::new(RAM_BASE + tx_avail), &avail));
    assert!(space_a.write_bytes(GPA::new(RAM_BASE + tx_used), &[0u8; 4]));

    let mut tx_q = VirtQueue::new();
    tx_q.num = 16;
    tx_q.ready = true;
    tx_q.desc_addr = RAM_BASE + tx_desc;
    tx_q.avail_addr = RAM_BASE + tx_avail;
    tx_q.used_addr = RAM_BASE + tx_used;
    assert_eq!(net_a.handle_queue_space(1, &mut tx_q, &space_a), 1);

    // Wait for node B RX worker to receive the frame from the hub wake pipe.
    let mut used_idx = 0u16;
    for _ in 0..50 {
        let mut raw = [0u8; 2];
        assert!(space_b.read_bytes(GPA::new(RAM_BASE + rx_used + 2), &mut raw));
        used_idx = u16::from_le_bytes(raw);
        if used_idx > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(used_idx, 1, "node B RX worker must deliver hub frame");
    assert!(
        sink_b.0.load(Ordering::Acquire),
        "node B RX IRQ must assert"
    );

    let mut received = vec![0u8; hdr + wire_frame.len()];
    assert!(space_b.read_bytes(GPA::new(RAM_BASE + rx_buf), &mut received));
    assert_eq!(&received[hdr..], wire_frame.as_slice());

    drop(mmio_b);
    drop(net_a);
}

#[test]
fn external_overlay_replaces_board_device_with_fault_stub() {
    let _guard = crate::observability::TraceTestGuard::new(64);
    let dir = work_tempdir();

    // Override riscv64-ref `/soc/rtc@101000` with `machina,fault-stub` via
    // external overlay without changing any board Rust code.
    let overlay_src = r#"/ {
    soc {
        rtc@101000 {
            compatible = "machina,fault-stub";
            machina,read-value = <0xdeadbeef>;
            machina,sticky-read;
            machina,ignore-writes;
        };
    };
};
"#;
    let overlay_path =
        write_file(dir.path(), "fault_stub.dtsi", overlay_src.as_bytes());

    // Guest reads 0x0010_1000, writes 0x1234_5678 to 0x0010_1004, reads
    // 0x0010_1004 back, verifies both reads equal 0xdead_beef, then shuts down
    // via sifive,test0 at 0x0010_0000 (0x5555 PASS, 0x3333 FAIL).
    let mut insns = Vec::new();
    insns.push(rv_lui(1, 0x00101)); // x1 = 0x0010_1000 (overridden rtc)
    insns.push(rv_lui(3, 0x00100)); // x3 = 0x0010_0000 (sifive,test0)
    rv_load_i32(&mut insns, 2, 0xdead_beefu32 as i32); // x2 = expected
    rv_load_i32(&mut insns, 5, 0x1234_5678); // x5 = write probe

    // First read at offset 0x0.
    insns.push(rv_lw(6, 1, 0));
    let patch_first = insns.len();
    insns.push(0); // bne x6, x2, fail

    // Write at offset 0x4 (ignored and tracked by fault stub).
    insns.push(rv_sw(5, 1, 4));

    // Second read at offset 0x4 (sticky read still returns 0xdead_beef).
    insns.push(rv_lw(7, 1, 4));
    let patch_second = insns.len();
    insns.push(0); // bne x7, x2, fail

    // PASS: 0x5555.
    insns.push(rv_lui(4, 0x5));
    insns.push(rv_addi(4, 4, 0x555));
    insns.push(rv_sw(4, 3, 0));
    insns.push(rv_jal(0, 0));

    // FAIL: 0x3333.
    let fail_idx = insns.len();
    insns.push(rv_lui(4, 0x3));
    insns.push(rv_addi(4, 4, 0x333));
    insns.push(rv_sw(4, 3, 0));
    insns.push(rv_jal(0, 0));

    insns[patch_first] = rv_bne(
        6,
        2,
        ((fail_idx as isize - patch_first as isize) * 4) as i32,
    );
    insns[patch_second] = rv_bne(
        7,
        2,
        ((fail_idx as isize - patch_second as isize) * 4) as i32,
    );

    let elf = make_elf64_riscv(0x8000_0000, &insns_to_bytes(&insns));
    let kernel = write_file(dir.path(), "overlay_guest.elf", &elf);

    let root = HwRoot::embedded();
    let target = root.resolve_target("riscv64-ref").expect("riscv64-ref");
    let opts = MachineOptions {
        bios: BiosMode::None,
        kernel: Some(kernel),
        serials: vec![SerialSpec::Null],
        overlays: vec![overlay_path],
        ..MachineOptions::default()
    };

    let backends = RuntimeBackends::new();
    let mut machine =
        build_machine(&root, &target, &opts, &backends).expect("build machine");

    let stub_dt = machine
        .device::<FaultStubDt>("/soc/rtc@101000")
        .expect("overlay must bind /soc/rtc@101000 to FaultStubDt");
    let stub = Arc::clone(stub_dt.device());
    assert_eq!(stub.config().read_value, 0xdead_beef);
    assert!(stub.config().sticky_read);
    assert!(stub.config().ignore_writes);

    let res = run_machine_with_timeout(&mut machine, Duration::from_secs(10));
    assert_eq!(res.power, Some(PowerRequest::Shutdown));
    assert_eq!(stub.read_count(), 2);
    assert_eq!(stub.write_count(), 1);
    assert_eq!(stub.last_write(), Some((0x4, 0x1234_5678)));
}

#[test]
fn machine_drop_releases_uart_without_reference_cycle() {
    let root = HwRoot::embedded();
    let target = root.resolve_target("riscv64-ref").expect("riscv64-ref");
    let opts = MachineOptions {
        bios: BiosMode::None,
        serials: vec![SerialSpec::Null],
        ..MachineOptions::default()
    };
    let backends = RuntimeBackends::new();
    let machine =
        build_machine(&root, &target, &opts, &backends).expect("build machine");
    let uart_weak = {
        let uart_dt = machine
            .device::<machina_hw_char::dt::Uart16550Dt>("/soc/serial@10000000")
            .expect("probed uart");
        Arc::downgrade(uart_dt.device())
    };
    assert!(uart_weak.upgrade().is_some());
    drop(machine);
    assert!(
        uart_weak.upgrade().is_none(),
        "dropping Machine must release UART without Arc reference cycles"
    );
}

#[test]
fn concurrent_sifive_uart_tx_over_virtual_link_does_not_deadlock() {
    use machina_hw_char::sifive_uart::{SiFiveUart, SiFiveUartMmio};
    use machina_hw_core::bus::SysBus;
    use machina_hw_core::chardev::CharFrontend;
    use machina_memory::address_space::AddressSpace;
    use machina_memory::region::{MemoryRegion, MmioOps};
    use std::sync::Mutex;

    let link = VirtualUartLink::new();
    let uart_a = Arc::new(SiFiveUart::new_named("uart_a"));
    let uart_b = Arc::new(SiFiveUart::new_named("uart_b"));
    uart_a
        .attach_chardev(CharFrontend::new(link.endpoint_a()))
        .expect("attach a");
    uart_b
        .attach_chardev(CharFrontend::new(link.endpoint_b()))
        .expect("attach b");

    let mut bus = SysBus::new("sysbus");
    let mut aspace = AddressSpace::new(MemoryRegion::container("root", 0x1000));
    uart_a.attach_to_bus(&mut bus).expect("attach bus a");
    uart_a
        .register_mmio(
            MemoryRegion::io(
                "uart_a",
                0x1c,
                Arc::new(SiFiveUartMmio(Arc::clone(&uart_a))),
            ),
            machina_core::address::GPA::new(0x0),
        )
        .expect("register mmio a");
    uart_b.attach_to_bus(&mut bus).expect("attach bus b");
    uart_b
        .register_mmio(
            MemoryRegion::io(
                "uart_b",
                0x1c,
                Arc::new(SiFiveUartMmio(Arc::clone(&uart_b))),
            ),
            machina_core::address::GPA::new(0x100),
        )
        .expect("register mmio b");
    uart_a
        .realize_onto(&mut bus, &mut aspace)
        .expect("realize a");
    uart_b
        .realize_onto(&mut bus, &mut aspace)
        .expect("realize b");

    let weak_a = Arc::downgrade(&uart_a);
    uart_a.start_chardev_input(Arc::new(Mutex::new(move |b| {
        if let Some(u) = weak_a.upgrade() {
            u.receive(b);
        }
    })));
    let weak_b = Arc::downgrade(&uart_b);
    uart_b.start_chardev_input(Arc::new(Mutex::new(move |b| {
        if let Some(u) = weak_b.upgrade() {
            u.receive(b);
        }
    })));

    let mmio_a = SiFiveUartMmio(Arc::clone(&uart_a));
    let mmio_b = SiFiveUartMmio(Arc::clone(&uart_b));
    // Enable TX and RX on both UARTs.
    mmio_a.write(8, 4, 1);
    mmio_a.write(12, 4, 1);
    mmio_b.write(8, 4, 1);
    mmio_b.write(12, 4, 1);

    std::thread::scope(|scope| {
        let a_ref = &mmio_a;
        let b_ref = &mmio_b;
        let t1 = scope.spawn(move || {
            for i in 0..200u64 {
                a_ref.write(0, 4, (i & 0x7f) | 0x20);
            }
        });
        let t2 = scope.spawn(move || {
            for i in 0..200u64 {
                b_ref.write(0, 4, (i & 0x7f) | 0x20);
            }
        });
        t1.join().expect("tx a");
        t2.join().expect("tx b");
    });

    assert_eq!(link.bytes_a_to_b(), 200);
    assert_eq!(link.bytes_b_to_a(), 200);
}

#[test]
fn multi_machine_session_coordinated_virtual_time_with_uart_latency() {
    use machina_core::vtime::VirtualTimeConfig;

    let dir = work_tempdir();
    let dts = write_file(dir.path(), "peer_vt.dts", PEER_RV_DTS.as_bytes());
    let elf_a = build_uart_peer_elf(b"PING", b"PONG", b"");
    let elf_b = build_uart_peer_elf(b"", b"PING", b"PONG");
    let kernel_a = write_file(dir.path(), "node_a_vt.elf", &elf_a);
    let kernel_b = write_file(dir.path(), "node_b_vt.elf", &elf_b);

    let opts_a = MachineOptions {
        kernel: Some(kernel_a),
        serials: vec![SerialSpec::Null],
        ..MachineOptions::default()
    };
    let opts_b = MachineOptions {
        kernel: Some(kernel_b),
        serials: vec![SerialSpec::Null],
        ..MachineOptions::default()
    };

    let backends = RuntimeBackends::new();
    let machine_a = build_machine_from_dts(&dts, None, &opts_a, &backends)
        .expect("build machine A");
    let machine_b = build_machine_from_dts(&dts, None, &opts_b, &backends)
        .expect("build machine B");

    let cfg = VirtualTimeConfig {
        quantum_insns: 64,
        ..VirtualTimeConfig::default()
    };
    let mut session = MultiMachineSession::new().with_virtual_time(cfg);
    session.add_machine("node_a", machine_a).expect("add A");
    session.add_machine("node_b", machine_b).expect("add B");
    // 50 us virtual propagation latency per byte across domains.
    let link = session
        .connect_uart_link_with_latency("node_a", 0, "node_b", 0, 50_000_000)
        .expect("connect timed virtual UART link");

    let stop_handle = session.stop_handle();
    let done = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let timed_out_bg = Arc::clone(&timed_out);
    let watcher = std::thread::spawn(move || {
        let start = Instant::now();
        while !done_bg.load(Ordering::Acquire) {
            if start.elapsed() >= Duration::from_secs(10) {
                timed_out_bg.store(true, Ordering::Release);
                stop_handle.stop_all();
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });

    let results = session.run_all().expect("run coordinated session");
    done.store(true, Ordering::Release);
    watcher.join().expect("join session watchdog");
    assert!(
        !timed_out.load(Ordering::Acquire),
        "coordinated virtual time UART handshake timed out"
    );

    assert_eq!(results["node_a"].power, Some(PowerRequest::Shutdown));
    assert_eq!(results["node_b"].power, Some(PowerRequest::Shutdown));
    assert_eq!(link.bytes_a_to_b(), 4);
    assert_eq!(link.bytes_b_to_a(), 4);
    let clk_a = session.machine_clock("node_a").expect("domain A clock");
    let clk_b = session.machine_clock("node_b").expect("domain B clock");
    // Round trip over 50 us link must advance virtual time past 100 us.
    assert!(
        clk_a.now_ps() >= 100_000_000,
        "node_a virtual time must reflect round trip latency, got {}",
        clk_a.now_ps()
    );
    assert!(
        clk_b.now_ps() >= 50_000_000,
        "node_b virtual time must reflect one way latency, got {}",
        clk_b.now_ps()
    );
}
