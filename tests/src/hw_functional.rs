//! Firmware-free end to end Functional Tests for Machina's bus hierarchy,
//! PCIe NIC, USB Bluetooth HCI, and WiFi 802.11 models.
//!
//! Every test runs without external BIOS, OpenSBI, U Boot, or Linux images:
//! CPU execution tests synthesize tiny bare metal RISC V ELF binaries directly
//! in memory, and multi node network/wireless tests connect real device models
//! across Machina's virtual interconnects and radio mediums.

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use machina_core::address::GPA;
use machina_hw_core::clock::ClockSource;
use machina_hw_core::dt::PowerRequest;
use machina_hw_core::interconnect::VirtualEthernetHub;
use machina_hw_core::net::{HubNetBackend, MII_PHYSID1};
use machina_hw_core::pci::{
    PciAddress, PciDevice, PciHostBridge, PCI_BAR0, PCI_CMD_BUS_MASTER,
    PCI_CMD_MEMORY, PCI_COMMAND,
};
use machina_hw_core::usb::{
    UsbBus, UsbDevice, UsbDirection, UsbSetupPacket, UsbTransferType,
    USB_REQ_SET_ADDRESS, USB_REQ_SET_CONFIGURATION,
};
use machina_hw_core::wireless::{
    BtAddress, BtVendorExt, HciPacket, HciPacketType, VirtualBtMedium,
    VirtualWifiMedium, WifiChannel, WifiControllerBase, WifiLinkState,
    WifiVendorExt, HCI_EVT_CMD_COMPLETE, HCI_EVT_DISCONN_COMPLETE,
    HCI_EVT_LE_META, HCI_OP_DISCONNECT, HCI_OP_LE_CREATE_CONN,
    HCI_OP_LE_SET_ADV_DATA, HCI_OP_LE_SET_ADV_ENABLE,
    HCI_OP_LE_SET_SCAN_ENABLE, HCI_OP_RESET,
};
use machina_hw_pci::nic::{
    PciNic, CTRL_RX_EN, CTRL_TX_EN, IRQ_RX_DONE, IRQ_TX_DONE, MDIC_OP_READ,
    MDIC_PHY_SHIFT, MDIC_REG_SHIFT, PCI_NIC_DEVICE_ID, PCI_NIC_VENDOR_ID,
    REG_CTRL, REG_IER, REG_ISR, REG_MDIC, REG_RX_ADDR_HI, REG_RX_ADDR_LO,
    REG_RX_CMD, REG_RX_LEN, REG_STATUS, REG_TX_ADDR_HI, REG_TX_ADDR_LO,
    REG_TX_CMD, REG_TX_LEN, STATUS_LINK_UP,
};
use machina_hw_usb::bt_hci::UsbBtHci;
use machina_memory::address_space::AddressSpace;
use machina_memory::region::{MemoryRegion, MmioOps};
use machina_platform::{
    build_machine_from_dts, MachineOptions, RuntimeBackends,
};

fn test_work_dir() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/test-tmp");
    fs::create_dir_all(&base).expect("create test work dir");
    tempfile::tempdir_in(&base).expect("create temp dir")
}

/// Build a minimal loadable 64-bit little endian ELF containing `code` at
/// `entry` (RISC V `e_machine = 243`).
fn make_riscv_elf64(entry: u64, code: &[u8]) -> Vec<u8> {
    let ehdr_size = 64usize;
    let phdr_size = 56usize;
    let code_off = (ehdr_size + phdr_size) as u64;
    let mut buf = vec![0u8; ehdr_size + phdr_size];
    buf[0..4].copy_from_slice(b"\x7fELF");
    buf[4] = 2; // ELFCLASS64
    buf[5] = 1; // ELFDATA2LSB
    buf[6] = 1; // EV_CURRENT
    buf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    buf[18..20].copy_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    buf[20..24].copy_from_slice(&1u32.to_le_bytes());
    buf[24..32].copy_from_slice(&entry.to_le_bytes());
    buf[32..40].copy_from_slice(&(ehdr_size as u64).to_le_bytes());
    buf[52..54].copy_from_slice(&(ehdr_size as u16).to_le_bytes());
    buf[54..56].copy_from_slice(&(phdr_size as u16).to_le_bytes());
    buf[56..58].copy_from_slice(&1u16.to_le_bytes());

    let p = ehdr_size;
    buf[p..p + 4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    buf[p + 4..p + 8].copy_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
    buf[p + 8..p + 16].copy_from_slice(&code_off.to_le_bytes());
    buf[p + 16..p + 24].copy_from_slice(&entry.to_le_bytes());
    buf[p + 24..p + 32].copy_from_slice(&entry.to_le_bytes());
    buf[p + 32..p + 40].copy_from_slice(&(code.len() as u64).to_le_bytes());
    buf[p + 40..p + 48].copy_from_slice(&(code.len() as u64).to_le_bytes());
    buf[p + 48..p + 56].copy_from_slice(&0x1000u64.to_le_bytes());
    buf.extend_from_slice(code);
    buf
}

fn rv_lui(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0x37
}

fn rv_addi(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

fn rv_ori(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xFFF) << 20)
        | (rs1 << 15)
        | (6 << 12)
        | (rd << 7)
        | 0x13
}

fn rv_andi(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xFFF) << 20)
        | (rs1 << 15)
        | (7 << 12)
        | (rd << 7)
        | 0x13
}

fn rv_lw(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xFFF) << 20)
        | (rs1 << 15)
        | (2 << 12)
        | (rd << 7)
        | 0x03
}

fn rv_sw(rs1: u32, rs2: u32, imm12: i32) -> u32 {
    let imm = (imm12 as u32) & 0xFFF;
    ((imm >> 5) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (2 << 12)
        | ((imm & 0x1F) << 7)
        | 0x23
}

fn rv_bne(rs1: u32, rs2: u32, byte_off: i32) -> u32 {
    let imm = byte_off as u32;
    let b12 = (imm >> 12) & 1;
    let b10_5 = (imm >> 5) & 0x3F;
    let b4_1 = (imm >> 1) & 0xF;
    let b11 = (imm >> 11) & 1;
    (b12 << 31)
        | (b10_5 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (1 << 12)
        | (b4_1 << 8)
        | (b11 << 7)
        | 0x63
}

fn rv_load_u32(insns: &mut Vec<u32>, rd: u32, val: u32) {
    let lo = (val & 0xFFF) as i32;
    let signed_lo = if lo >= 0x800 { lo - 0x1000 } else { lo };
    let hi = val.wrapping_sub(signed_lo as u32) >> 12;
    insns.push(rv_lui(rd, hi));
    if signed_lo != 0 {
        insns.push(rv_addi(rd, rd, signed_lo));
    }
}

#[test]
fn functional_riscv_guest_enumerates_pcie_nic_and_probes_mdio_phy() {
    let dts = r#"/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "machina,functional-pcie-rv64";

    chosen {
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

        test0: test@100000 {
            compatible = "sifive,test0";
            reg = <0x0 0x100000 0x0 0x1000>;
        };

        pcie0: pcie@30000000 {
            compatible = "pci-host-ecam-generic";
            device_type = "pci";
            reg = <0x0 0x30000000 0x0 0x00100000
                   0x0 0x40000000 0x0 0x00100000>;
            #address-cells = <3>;
            #size-cells = <2>;

            nic0: ethernet@1,0 {
                compatible = "machina,pci-nic";
                reg = <0 1 0>;
                local-mac-address = "52:54:00:11:22:33";
            };
        };
    };
};
"#;

    // Synthesize a bare metal RISC-V guest program (zero external firmware):
    // 1. Read PCIe ECAM Vendor/Device ID at BDF 00:01.0 (0x3000_8000)
    // 2. Map BAR0 to 0x4001_0000 and enable COMMAND.MSE | BME
    // 3. Read BAR0 STATUS and verify STATUS_LINK_UP
    // 4. Read Clause 22 PHYID1 (0x001C) via BAR0 MDIC register
    // 5. Write FINISHER_PASS (0x5555) to sifive,test0 (0x100000)
    let mut insns: Vec<u32> = Vec::new();
    let mut fail_branches: Vec<usize> = Vec::new();

    // x10 = ECAM base for BDF 00:01.0 (0x3000_8000)
    rv_load_u32(&mut insns, 10, 0x3000_8000);
    // x11 = lw 0(x10), expect (DEVICE_ID << 16) | VENDOR_ID
    insns.push(rv_lw(11, 10, 0));
    let expected_id =
        (u32::from(PCI_NIC_DEVICE_ID) << 16) | u32::from(PCI_NIC_VENDOR_ID);
    rv_load_u32(&mut insns, 12, expected_id);
    fail_branches.push(insns.len());
    insns.push(0); // bne x11, x12, fail

    // Program BAR0 = 0x4001_0000 at ECAM + 0x10, COMMAND = 0x6 at ECAM + 0x04
    rv_load_u32(&mut insns, 13, 0x4001_0000);
    insns.push(rv_sw(10, 13, 0x10));
    insns.push(rv_addi(
        14,
        0,
        i32::from(PCI_CMD_MEMORY | PCI_CMD_BUS_MASTER),
    ));
    insns.push(rv_sw(10, 14, 0x04));

    // Read BAR0 REG_STATUS (offset 0x04) and check STATUS_LINK_UP bit
    insns.push(rv_lw(15, 13, REG_STATUS as i32));
    insns.push(rv_andi(15, 15, STATUS_LINK_UP as i32));
    insns.push(rv_addi(16, 0, STATUS_LINK_UP as i32));
    fail_branches.push(insns.len());
    insns.push(0); // bne x15, x16, fail

    // Issue MDIC read for PHY 1, MII_PHYSID1 (reg 2)
    let mdic_cmd = MDIC_OP_READ
        | (1u32 << MDIC_PHY_SHIFT)
        | (u32::from(MII_PHYSID1) << MDIC_REG_SHIFT);
    rv_load_u32(&mut insns, 17, mdic_cmd);
    insns.push(rv_sw(13, 17, REG_MDIC as i32));
    insns.push(rv_lw(18, 13, REG_MDIC as i32));
    // Mask low 12 bits (0x001C fits in 12-bit signed imm) and verify 0x001C
    insns.push(rv_andi(18, 18, 0x0FF));
    insns.push(rv_ori(19, 0, 0x01C));
    fail_branches.push(insns.len());
    insns.push(0); // bne x18, x19, fail

    // Pass: write FINISHER_PASS (0x5555) to sifive,test0 at 0x0010_0000 and
    // spin so the TB does not fall through into the fail handler.
    rv_load_u32(&mut insns, 20, 0x0010_0000);
    rv_load_u32(&mut insns, 21, 0x5555);
    insns.push(rv_sw(20, 21, 0));
    insns.push(0x0000_006F); // jal x0, 0

    // Fail label: write FINISHER_FAIL (0x3333) to sifive,test0 and spin.
    let fail_idx = insns.len();
    rv_load_u32(&mut insns, 20, 0x0010_0000);
    rv_load_u32(&mut insns, 21, 0x3333);
    insns.push(rv_sw(20, 21, 0));
    insns.push(0x0000_006F); // jal x0, 0

    // Patch conditional branches to fail_idx.
    let regs = [(11, 12), (15, 16), (18, 19)];
    for (idx, (rs1, rs2)) in fail_branches.into_iter().zip(regs) {
        let byte_off = ((fail_idx - idx) * 4) as i32;
        insns[idx] = rv_bne(rs1, rs2, byte_off);
    }

    let mut code = Vec::with_capacity(insns.len() * 4);
    for word in insns {
        code.extend_from_slice(&word.to_le_bytes());
    }

    let dir = test_work_dir();
    let dts_path = dir.path().join("func_pcie.dts");
    let elf_path = dir.path().join("func_pcie.elf");
    fs::write(&dts_path, dts).expect("write DTS");
    fs::write(&elf_path, make_riscv_elf64(0x8000_0000, &code))
        .expect("write ELF");

    let mut opts = MachineOptions::default();
    opts.kernel = Some(elf_path);
    let backends = RuntimeBackends::new();
    let mut machine = build_machine_from_dts(&dts_path, None, &opts, &backends)
        .expect("build functional PCIe RISC-V machine");
    let res = machine.run().expect("run functional PCIe guest");
    assert_eq!(res.power, Some(PowerRequest::Shutdown));
}

#[cfg(unix)]
#[test]
fn functional_two_pcie_nics_dma_exchange_over_virtual_hub() {
    let hub = VirtualEthernetHub::new();
    let mac_a = [0x52, 0x54, 0x00, 0x01, 0x02, 0x03];
    let mac_b = [0x52, 0x54, 0x00, 0x01, 0x02, 0x04];

    let nic_a = PciNic::new("nic-a", mac_a);
    let nic_b = PciNic::new("nic-b", mac_b);
    nic_a.attach_backend(Arc::new(
        HubNetBackend::new(hub.add_port("node-a")).unwrap(),
    ));
    nic_b.attach_backend(Arc::new(
        HubNetBackend::new(hub.add_port("node-b")).unwrap(),
    ));

    let make_ram = || {
        let mut root = MemoryRegion::container("root", 0x10_0000);
        let (ram, _blk) = MemoryRegion::ram("ram", 0x1_0000);
        root.add_subregion(ram, GPA::new(0));
        Arc::new(AddressSpace::new(root))
    };
    let ram_a = make_ram();
    let ram_b = make_ram();

    let bridge_a = PciHostBridge::new("pcie-a");
    let bridge_b = PciHostBridge::new("pcie-b");
    bridge_a.attach_dma_space(Arc::clone(&ram_a));
    bridge_b.attach_dma_space(Arc::clone(&ram_b));

    let msi_b = Arc::new(Mutex::new(Vec::<(u64, u32)>::new()));
    let msi_b_cb = Arc::clone(&msi_b);
    bridge_b.connect_msi(Arc::new(move |addr, data| {
        msi_b_cb.lock().unwrap().push((addr, data));
    }));

    let bdf = PciAddress::new(0, 1, 0).unwrap();
    bridge_a
        .attach_device(bdf, Arc::clone(&nic_a) as Arc<dyn PciDevice>)
        .unwrap();
    bridge_b
        .attach_device(bdf, Arc::clone(&nic_b) as Arc<dyn PciDevice>)
        .unwrap();

    // Map BAR0 on both bridges and enable 64-bit MSI on node B.
    let ecam_a = bridge_a.ecam_mmio();
    let win_a = bridge_a.mmio_window(0x4000_0000);
    ecam_a.write(bdf.ecam_offset(PCI_BAR0), 4, 0x4000_1000);
    ecam_a.write(
        bdf.ecam_offset(PCI_COMMAND),
        2,
        u64::from(PCI_CMD_MEMORY | PCI_CMD_BUS_MASTER),
    );

    let ecam_b = bridge_b.ecam_mmio();
    let win_b = bridge_b.mmio_window(0x4000_0000);
    ecam_b.write(bdf.ecam_offset(PCI_BAR0), 4, 0x4000_1000);
    ecam_b.write(
        bdf.ecam_offset(PCI_COMMAND),
        2,
        u64::from(PCI_CMD_MEMORY | PCI_CMD_BUS_MASTER),
    );
    // MSI capability starts at offset 0x40 on PciNic.
    ecam_b.write(bdf.ecam_offset(0x44), 4, 0x2400_0000);
    ecam_b.write(bdf.ecam_offset(0x48), 4, 0);
    ecam_b.write(bdf.ecam_offset(0x4C), 2, 0x0017);
    ecam_b.write(bdf.ecam_offset(0x42), 2, 0x0081); // 64-bit + MSI Enable

    // Build L2 Ethernet frame from A -> B in Node A RAM and trigger DMA TX.
    let mut frame = Vec::new();
    frame.extend_from_slice(&mac_b);
    frame.extend_from_slice(&mac_a);
    frame.extend_from_slice(&[0x08, 0x00]);
    frame.extend_from_slice(b"PCIE-NIC-DMA-FUNCTIONAL");
    assert!(ram_a.write_bytes(GPA::new(0x1000), &frame));

    let bar_off = 0x1000u64;
    win_a.write(bar_off + REG_IER, 4, u64::from(IRQ_TX_DONE));
    win_a.write(bar_off + REG_CTRL, 4, u64::from(CTRL_TX_EN));
    win_a.write(bar_off + REG_TX_ADDR_LO, 4, 0x1000);
    win_a.write(bar_off + REG_TX_ADDR_HI, 4, 0);
    win_a.write(bar_off + REG_TX_LEN, 4, frame.len() as u64);
    win_a.write(bar_off + REG_TX_CMD, 4, 1);

    // Node B posts RX buffer at 0x2000 and triggers DMA RX -> MSI doorbell!
    win_b.write(bar_off + REG_IER, 4, u64::from(IRQ_RX_DONE));
    win_b.write(bar_off + REG_CTRL, 4, u64::from(CTRL_RX_EN));
    win_b.write(bar_off + REG_RX_ADDR_LO, 4, 0x2000);
    win_b.write(bar_off + REG_RX_ADDR_HI, 4, 0);
    win_b.write(bar_off + REG_RX_LEN, 4, 256);
    win_b.write(bar_off + REG_RX_CMD, 4, 1);

    let rx_len = win_b.read(bar_off + REG_RX_LEN, 4) as usize;
    assert_eq!(rx_len, frame.len());
    let mut rx_data = vec![0u8; rx_len];
    assert!(ram_b.read_bytes(GPA::new(0x2000), &mut rx_data));
    assert_eq!(rx_data, frame);
    assert_eq!(
        win_b.read(bar_off + REG_ISR, 4) as u32 & IRQ_RX_DONE,
        IRQ_RX_DONE
    );
    assert_eq!(*msi_b.lock().unwrap(), vec![(0x2400_0000, 0x0017)]);
    assert_eq!(nic_a.stats().tx_packets, 1);
    assert_eq!(nic_b.stats().rx_packets, 1);
}

#[test]
fn functional_usb_bt_and_wifi_multi_node_radio_lifecycle() {
    // 1. Two USB Bluetooth HCI controllers across timed VirtualBtMedium.
    struct VendorBtPatch;
    impl BtVendorExt for VendorBtPatch {
        fn handle_vendor_command(
            &self,
            ocf: u16,
            _params: &[u8],
        ) -> Option<Vec<u8>> {
            (ocf == 0x0001).then(|| vec![0x00, 0xBE, 0xEF])
        }
    }

    let bt_clk = ClockSource::new();
    let bt_med = VirtualBtMedium::new();
    bt_med.set_timed_delivery(bt_clk.clone(), 25_000);

    let addr_a = BtAddress::parse("00:11:22:33:44:01").unwrap();
    let addr_b = BtAddress::parse("00:11:22:33:44:02").unwrap();
    let bt_a = UsbBtHci::new("usb-bt-a", addr_a);
    let bt_b = UsbBtHci::new("usb-bt-b", addr_b);
    bt_a.attach_radio(bt_med.add_port("a", addr_a));
    bt_b.attach_radio(bt_med.add_port("b", addr_b));
    bt_a.set_vendor_ext(Arc::new(VendorBtPatch));

    let bus_a = UsbBus::new("usb-a", 2);
    let bus_b = UsbBus::new("usb-b", 2);
    bus_a
        .attach(0, Arc::clone(&bt_a) as Arc<dyn UsbDevice>)
        .unwrap();
    bus_b
        .attach(0, Arc::clone(&bt_b) as Arc<dyn UsbDevice>)
        .unwrap();

    for bus in [&bus_a, &bus_b] {
        bus.submit_control(
            0,
            &UsbSetupPacket {
                request_type: 0,
                request: USB_REQ_SET_ADDRESS,
                value: 2,
                index: 0,
                length: 0,
            },
            &[],
        )
        .unwrap();
        bus.submit_control(
            2,
            &UsbSetupPacket {
                request_type: 0,
                request: USB_REQ_SET_CONFIGURATION,
                value: 1,
                index: 0,
                length: 0,
            },
            &[],
        )
        .unwrap();
    }

    let send_hci = |bus: &Arc<UsbBus>, opcode: u16, params: &[u8]| {
        let mut cmd = vec![
            (opcode & 0xFF) as u8,
            (opcode >> 8) as u8,
            params.len() as u8,
        ];
        cmd.extend_from_slice(params);
        bus.submit_control(
            2,
            &UsbSetupPacket {
                request_type: 0x20,
                request: 0,
                value: 0,
                index: 0,
                length: cmd.len() as u16,
            },
            &cmd,
        )
        .unwrap();
    };
    let recv_evt = |bus: &Arc<UsbBus>| {
        let mut buf = [0u8; 64];
        let n = bus
            .submit_data(
                2,
                1,
                UsbDirection::In,
                UsbTransferType::Interrupt,
                &mut buf,
            )
            .unwrap();
        buf[..n].to_vec()
    };

    // Reset + vendor patch check on A.
    send_hci(&bus_a, HCI_OP_RESET, &[]);
    assert_eq!(recv_evt(&bus_a)[0], HCI_EVT_CMD_COMPLETE);
    send_hci(&bus_a, 0xFC01, &[]);
    let v_ev = recv_evt(&bus_a);
    assert_eq!(&v_ev[5..8], &[0x00, 0xBE, 0xEF]);

    // B scans, A advertises -> B receives LE Advertising Report after 25 us.
    send_hci(&bus_b, HCI_OP_LE_SET_SCAN_ENABLE, &[1, 0]);
    let _ = recv_evt(&bus_b);
    send_hci(&bus_a, HCI_OP_LE_SET_ADV_DATA, &[4, 0x03, 0x09, b'B', b'T']);
    let _ = recv_evt(&bus_a);
    send_hci(&bus_a, HCI_OP_LE_SET_ADV_ENABLE, &[1]);
    let _ = recv_evt(&bus_a);
    bt_clk.advance_ns(25_000);
    let adv = recv_evt(&bus_b);
    assert_eq!(adv[0], HCI_EVT_LE_META);
    assert_eq!(adv[2], 0x02);

    // A connects to B, sends ACL via USB Bulk EP2 OUT -> B reads Bulk EP2 IN.
    let mut conn_params = vec![0u8; 12];
    conn_params[6..12].copy_from_slice(&addr_b.0);
    send_hci(&bus_a, HCI_OP_LE_CREATE_CONN, &conn_params);
    let _ = recv_evt(&bus_a); // Command Status
    assert_eq!(recv_evt(&bus_a)[0], HCI_EVT_LE_META); // LE Connection Complete

    let mut acl_tx = *b"\x40\x20\x04\x00GATT";
    bus_a
        .submit_data(
            2,
            2,
            UsbDirection::Out,
            UsbTransferType::Bulk,
            &mut acl_tx,
        )
        .unwrap();
    bt_clk.advance_ns(25_000);
    let mut acl_rx = [0u8; 16];
    let n = bus_b
        .submit_data(2, 2, UsbDirection::In, UsbTransferType::Bulk, &mut acl_rx)
        .unwrap();
    assert_eq!(&acl_rx[..n], &acl_tx);

    send_hci(&bus_a, HCI_OP_DISCONNECT, &[0x40, 0x00, 0x13]);
    let _ = recv_evt(&bus_a); // Command Status
    assert_eq!(recv_evt(&bus_a)[0], HCI_EVT_DISCONN_COMPLETE);

    // 2. WiFi AP + 2 STAs across timed VirtualWifiMedium.
    struct VendorWifiFw;
    impl WifiVendorExt for VendorWifiFw {
        fn handle_vendor_cmd(
            &self,
            cmd_id: u32,
            payload: &[u8],
        ) -> Result<Vec<u8>, u32> {
            if cmd_id == 0x10 {
                Ok(payload.iter().rev().copied().collect())
            } else {
                Err(1)
            }
        }
    }

    let wifi_clk = ClockSource::new();
    let wifi_med = VirtualWifiMedium::new();
    wifi_med.set_timed_delivery(wifi_clk.clone(), 15_000);
    let ch1 = WifiChannel::band_2g(1).unwrap();
    let ch11 = WifiChannel::band_2g(11).unwrap();

    let ap_mac = [0x02, 0xAA, 0, 0, 0, 1];
    let sta1_mac = [0x02, 0xAA, 0, 0, 0, 2];
    let sta2_mac = [0x02, 0xAA, 0, 0, 0, 3];
    let ap = WifiControllerBase::new("ap", ap_mac, ch1);
    let sta1 = WifiControllerBase::new("sta1", sta1_mac, ch1);
    let sta2 = WifiControllerBase::new("sta2", sta2_mac, ch11);
    ap.attach_port(wifi_med.add_port("ap", ap_mac, ch1));
    sta1.attach_port(wifi_med.add_port("sta1", sta1_mac, ch1));
    sta2.attach_port(wifi_med.add_port("sta2", sta2_mac, ch11));
    sta1.set_vendor_ext(Arc::new(VendorWifiFw));

    assert_eq!(sta1.vendor_command(0x10, b"ABC"), Ok(b"CBA".to_vec()));

    // STA1 scans on ch1 and sees AP beacon; STA2 on ch11 stays isolated.
    sta1.start_scan();
    ap.transmit_frame(b"BEACON-MACHINA".to_vec());
    wifi_clk.advance_ns(15_000);
    sta1.poll_air();
    sta2.poll_air();
    assert_eq!(sta1.scan_results().len(), 1);
    assert_eq!(sta1.pop_rx_frame().unwrap().payload, b"BEACON-MACHINA");
    assert!(sta2.pop_rx_frame().is_none());

    // STA1 associates, STA2 retunes to ch1, and both exchange 802.11 data.
    sta1.associate(ap_mac, "machina-wifi");
    assert_eq!(sta1.link_state(), WifiLinkState::Associated);
    sta2.set_channel(ch1);
    sta1.transmit_frame(b"80211-DATA-FRAME".to_vec());
    wifi_clk.advance_ns(15_000);
    ap.poll_air();
    sta2.poll_air();
    assert_eq!(ap.pop_rx_frame().unwrap().payload, b"80211-DATA-FRAME");
    assert_eq!(sta2.pop_rx_frame().unwrap().payload, b"80211-DATA-FRAME");

    // Verify HciPacket H4 helper stays consistent on serialized ACL.
    let pkt = HciPacket {
        kind: HciPacketType::AclData,
        payload: acl_tx.to_vec(),
    };
    let wire = pkt.encode_h4();
    let (decoded, consumed) = HciPacket::decode_h4(&wire).unwrap();
    assert_eq!(consumed, wire.len());
    assert_eq!(decoded, pkt);
}

#[test]
fn functional_riscv_guest_renders_vga_and_probes_virtio_blk_pci() {
    use machina_hw_display::vga::{
        BOCHS_DISPI_MMIO_BASE, BOCHS_VGA_DEVICE_ID, BOCHS_VGA_VENDOR_ID,
        VBE_DISPI_ENABLED, VBE_DISPI_INDEX_BPP, VBE_DISPI_INDEX_ENABLE,
        VBE_DISPI_INDEX_XRES, VBE_DISPI_INDEX_YRES, VBE_DISPI_LFB_ENABLED,
    };
    use machina_hw_virtio::pci::{
        VIRTIO_PCI_DEVICE_BASE, VIRTIO_PCI_DEVICE_OFF, VIRTIO_PCI_VENDOR_ID,
    };

    let dts = r#"/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "machina,functional-vga-virtio-rv64";

    chosen {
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

        test0: test@100000 {
            compatible = "sifive,test0";
            reg = <0x0 0x100000 0x0 0x1000>;
        };

        pcie0: pcie@30000000 {
            compatible = "pci-host-ecam-generic";
            device_type = "pci";
            reg = <0x0 0x30000000 0x0 0x00100000
                   0x0 0x40000000 0x0 0x01000000>;
            #address-cells = <3>;
            #size-cells = <2>;

            blk0: block@1,0 {
                compatible = "virtio,pci-blk";
                reg = <0 1 0>;
                machina,size-bytes = <0x10000>;
            };

            vga0: display@2,0 {
                compatible = "bochs,display";
                reg = <0 2 0>;
                machina,vram-bytes = <0x100000>;
            };
        };
    };
};
"#;

    let mut insns: Vec<u32> = Vec::new();
    let mut fail_branches: Vec<(usize, u32, u32)> = Vec::new();

    // 1. Enumerate Bochs VGA at BDF 00:02.0 (ECAM 0x3001_0000).
    rv_load_u32(&mut insns, 10, 0x3001_0000);
    insns.push(rv_lw(11, 10, 0));
    let vga_id =
        (u32::from(BOCHS_VGA_DEVICE_ID) << 16) | u32::from(BOCHS_VGA_VENDOR_ID);
    rv_load_u32(&mut insns, 12, vga_id);
    fail_branches.push((insns.len(), 11, 12));
    insns.push(0);

    // Map VGA BAR0 (VRAM) = 0x4010_0000, BAR2 (DISPI) = 0x4001_0000, MSE=1.
    rv_load_u32(&mut insns, 13, 0x4010_0000);
    insns.push(rv_sw(10, 13, 0x10));
    rv_load_u32(&mut insns, 14, 0x4001_0000);
    insns.push(rv_sw(10, 14, 0x18));
    insns.push(rv_addi(15, 0, i32::from(PCI_CMD_MEMORY)));
    insns.push(rv_sw(10, 15, 0x04));

    // Modeset 64x48x32bpp via Bochs DISPI MMIO (16-bit sh = funct3 1).
    let rv_sh = |rs1: u32, rs2: u32, imm12: i32| {
        let imm = (imm12 as u32) & 0xFFF;
        ((imm >> 5) << 25)
            | (rs2 << 20)
            | (rs1 << 15)
            | (1 << 12)
            | ((imm & 0x1F) << 7)
            | 0x23
    };
    let dispi_off =
        |idx: usize| (BOCHS_DISPI_MMIO_BASE as i32) + (idx as i32) * 2;
    insns.push(rv_addi(16, 0, 64));
    insns.push(rv_sh(14, 16, dispi_off(VBE_DISPI_INDEX_XRES)));
    insns.push(rv_addi(16, 0, 48));
    insns.push(rv_sh(14, 16, dispi_off(VBE_DISPI_INDEX_YRES)));
    insns.push(rv_addi(16, 0, 32));
    insns.push(rv_sh(14, 16, dispi_off(VBE_DISPI_INDEX_BPP)));
    insns.push(rv_addi(
        16,
        0,
        i32::from(VBE_DISPI_ENABLED | VBE_DISPI_LFB_ENABLED),
    ));
    insns.push(rv_sh(14, 16, dispi_off(VBE_DISPI_INDEX_ENABLE)));

    // Draw pixel 0x0012_3456 into VRAM BAR0 and read it back.
    rv_load_u32(&mut insns, 17, 0x0012_3456);
    insns.push(rv_sw(13, 17, 0));
    insns.push(rv_lw(18, 13, 0));
    fail_branches.push((insns.len(), 17, 18));
    insns.push(0);

    // 2. Enumerate virtio-blk-pci at BDF 00:01.0 (ECAM 0x3000_8000) & verify
    //    capacity == 128 sectors via BAR4 DEVICE_CFG.
    rv_load_u32(&mut insns, 10, 0x3000_8000);
    insns.push(rv_lw(11, 10, 0));
    let blk_id = (u32::from(VIRTIO_PCI_DEVICE_BASE + 2) << 16)
        | u32::from(VIRTIO_PCI_VENDOR_ID);
    rv_load_u32(&mut insns, 12, blk_id);
    fail_branches.push((insns.len(), 11, 12));
    insns.push(0);

    rv_load_u32(&mut insns, 13, 0x4002_0000);
    insns.push(rv_sw(10, 13, 0x20)); // BAR4
    insns.push(rv_addi(
        15,
        0,
        i32::from(PCI_CMD_MEMORY | PCI_CMD_BUS_MASTER),
    ));
    insns.push(rv_sw(10, 15, 0x04));
    rv_load_u32(&mut insns, 14, 0x4002_0000 + VIRTIO_PCI_DEVICE_OFF as u32);
    insns.push(rv_lw(18, 14, 0));
    insns.push(rv_addi(19, 0, 128));
    fail_branches.push((insns.len(), 18, 19));
    insns.push(0);

    // Pass: FINISHER_PASS (0x5555) + spin.
    rv_load_u32(&mut insns, 20, 0x0010_0000);
    rv_load_u32(&mut insns, 21, 0x5555);
    insns.push(rv_sw(20, 21, 0));
    insns.push(0x0000_006F);

    let fail_idx = insns.len();
    rv_load_u32(&mut insns, 20, 0x0010_0000);
    rv_load_u32(&mut insns, 21, 0x3333);
    insns.push(rv_sw(20, 21, 0));
    insns.push(0x0000_006F);

    for (idx, rs1, rs2) in fail_branches {
        insns[idx] = rv_bne(rs1, rs2, ((fail_idx - idx) * 4) as i32);
    }

    let mut code = Vec::with_capacity(insns.len() * 4);
    for word in insns {
        code.extend_from_slice(&word.to_le_bytes());
    }

    let dir = test_work_dir();
    let dts_path = dir.path().join("func_vga_blk.dts");
    let elf_path = dir.path().join("func_vga_blk.elf");
    fs::write(&dts_path, dts).expect("write DTS");
    fs::write(&elf_path, make_riscv_elf64(0x8000_0000, &code))
        .expect("write ELF");

    let mut opts = MachineOptions::default();
    opts.kernel = Some(elf_path);
    let backends = RuntimeBackends::new();
    let mut machine = build_machine_from_dts(&dts_path, None, &opts, &backends)
        .expect("build VGA + VirtIO-Blk-PCI functional machine");
    let res = machine.run().expect("run VGA + VirtIO-Blk-PCI guest");
    assert_eq!(res.power, Some(PowerRequest::Shutdown));
}

fn make_aarch64_elf64(entry: u64, code: &[u8]) -> Vec<u8> {
    let mut elf = make_riscv_elf64(entry, code);
    // Patch e_machine from EM_RISCV (243) to EM_AARCH64 (183).
    elf[18..20].copy_from_slice(&183u16.to_le_bytes());
    elf
}

#[test]
fn functional_aarch64_guest_pcie_vga_virtio_blk_and_psci() {
    use machina_hw_display::dt::BochsVgaDt;
    use machina_hw_display::vga::{
        BOCHS_DISPI_MMIO_BASE, BOCHS_VGA_DEVICE_ID, BOCHS_VGA_VENDOR_ID,
        VBE_DISPI_ENABLED, VBE_DISPI_INDEX_BPP, VBE_DISPI_INDEX_ENABLE,
        VBE_DISPI_INDEX_XRES, VBE_DISPI_INDEX_YRES, VBE_DISPI_LFB_ENABLED,
    };
    use machina_hw_virtio::pci::{
        VIRTIO_PCI_DEVICE_BASE, VIRTIO_PCI_DEVICE_OFF, VIRTIO_PCI_VENDOR_ID,
    };
    use machina_ui::HeadlessDisplaySink;

    let dts = r#"/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "machina,functional-arm64-virt";

    chosen {
        machina,boot-protocol = "elf";
    };

    cpus {
        #address-cells = <1>;
        #size-cells = <0>;
        cpu0: cpu@0 {
            device_type = "cpu";
            compatible = "arm,cortex-a72";
            reg = <0>;
            enable-method = "psci";
        };
    };

    psci {
        compatible = "arm,psci-0.2";
        method = "hvc";
    };

    memory@40000000 {
        device_type = "memory";
        reg = <0x0 0x40000000 0x0 0x01000000>;
    };

    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;

        intc: intc@8000000 {
            compatible = "arm,gic-v3";
            interrupt-controller;
            #interrupt-cells = <3>;
            reg = <0x0 0x08000000 0x0 0x00010000
                   0x0 0x080a0000 0x0 0x00020000>;
        };

        timer {
            compatible = "arm,armv8-timer";
            interrupt-parent = <&intc>;
            interrupts = <1 13 0x4
                          1 14 0x4
                          1 11 0x4
                          1 10 0x4>;
            clock-frequency = <62500000>;
        };

        pcie0: pcie@30000000 {
            compatible = "pci-host-ecam-generic";
            device_type = "pci";
            reg = <0x0 0x30000000 0x0 0x00100000
                   0x0 0x10000000 0x0 0x01000000>;
            #address-cells = <3>;
            #size-cells = <2>;

            blk0: block@1,0 {
                compatible = "virtio,pci-blk";
                reg = <0 1 0>;
                machina,size-bytes = <0x10000>;
            };

            vga0: display@2,0 {
                compatible = "bochs,display";
                reg = <0 2 0>;
                machina,vram-bytes = <0x100000>;
            };
        };
    };
};
"#;

    let movz = |rd: u32, imm16: u16, hw: u32| -> u32 {
        0xD280_0000 | ((hw & 3) << 21) | (u32::from(imm16) << 5) | (rd & 31)
    };
    let movk = |rd: u32, imm16: u16, hw: u32| -> u32 {
        0xF280_0000 | ((hw & 3) << 21) | (u32::from(imm16) << 5) | (rd & 31)
    };
    let load_u32 = |insns: &mut Vec<u32>, rd: u32, val: u32| {
        insns.push(movz(rd, (val & 0xFFFF) as u16, 0));
        if (val >> 16) != 0 {
            insns.push(movk(rd, (val >> 16) as u16, 1));
        }
    };
    let ldr_w = |rt: u32, rn: u32, byte_off: u32| -> u32 {
        0xB940_0000 | (((byte_off / 4) & 0xFFF) << 10) | (rn << 5) | rt
    };
    let str_w = |rt: u32, rn: u32, byte_off: u32| -> u32 {
        0xB900_0000 | (((byte_off / 4) & 0xFFF) << 10) | (rn << 5) | rt
    };
    let str_h = |rt: u32, rn: u32, byte_off: u32| -> u32 {
        0x7900_0000 | (((byte_off / 2) & 0xFFF) << 10) | (rn << 5) | rt
    };
    let subs_x = |rd: u32, rn: u32, rm: u32| -> u32 {
        0xEB00_0000 | (rm << 16) | (rn << 5) | rd
    };
    let b_ne = |delta_insns: i32| -> u32 {
        0x5400_0001 | (((delta_insns as u32) & 0x7_FFFF) << 5)
    };
    let hvc0: u32 = 0xD400_0002;

    let mut insns: Vec<u32> = Vec::new();
    let mut fail_patches: Vec<usize> = Vec::new();

    // 1. Enumerate Bochs VGA at BDF 00:02.0 (ECAM 0x3001_0000).
    load_u32(&mut insns, 1, 0x3001_0000);
    insns.push(ldr_w(2, 1, 0));
    let vga_id =
        (u32::from(BOCHS_VGA_DEVICE_ID) << 16) | u32::from(BOCHS_VGA_VENDOR_ID);
    load_u32(&mut insns, 3, vga_id);
    insns.push(subs_x(31, 2, 3));
    fail_patches.push(insns.len());
    insns.push(0);

    // Map VGA BAR0 = 0x1010_0000, BAR2 = 0x1001_0000, enable Memory Space.
    load_u32(&mut insns, 4, 0x1010_0000);
    insns.push(str_w(4, 1, 0x10));
    load_u32(&mut insns, 5, 0x1001_0000);
    insns.push(str_w(5, 1, 0x18));
    load_u32(&mut insns, 6, u32::from(PCI_CMD_MEMORY));
    insns.push(str_w(6, 1, 0x04));

    // Configure 64x32x32bpp mode via Bochs DISPI MMIO.
    let dispi_off =
        |idx: usize| (BOCHS_DISPI_MMIO_BASE as u32) + (idx as u32) * 2;
    load_u32(&mut insns, 7, 64);
    insns.push(str_h(7, 5, dispi_off(VBE_DISPI_INDEX_XRES)));
    load_u32(&mut insns, 7, 32);
    insns.push(str_h(7, 5, dispi_off(VBE_DISPI_INDEX_YRES)));
    load_u32(&mut insns, 7, 32);
    insns.push(str_h(7, 5, dispi_off(VBE_DISPI_INDEX_BPP)));
    load_u32(
        &mut insns,
        7,
        u32::from(VBE_DISPI_ENABLED | VBE_DISPI_LFB_ENABLED),
    );
    insns.push(str_h(7, 5, dispi_off(VBE_DISPI_INDEX_ENABLE)));

    // Paint ARGB pixel 0x00FF_8800 at (0,0) in VRAM BAR0.
    load_u32(&mut insns, 8, 0x00FF_8800);
    insns.push(str_w(8, 4, 0));

    // 2. Enumerate virtio-blk-pci at BDF 00:01.0 (ECAM 0x3000_8000) & verify
    //    capacity == 128 sectors via BAR4 DEVICE_CFG.
    load_u32(&mut insns, 1, 0x3000_8000);
    insns.push(ldr_w(2, 1, 0));
    let blk_id = (u32::from(VIRTIO_PCI_DEVICE_BASE + 2) << 16)
        | u32::from(VIRTIO_PCI_VENDOR_ID);
    load_u32(&mut insns, 3, blk_id);
    insns.push(subs_x(31, 2, 3));
    fail_patches.push(insns.len());
    insns.push(0);

    load_u32(&mut insns, 4, 0x1002_0000);
    insns.push(str_w(4, 1, 0x20)); // BAR4
    load_u32(
        &mut insns,
        6,
        u32::from(PCI_CMD_MEMORY | PCI_CMD_BUS_MASTER),
    );
    insns.push(str_w(6, 1, 0x04));
    load_u32(&mut insns, 5, 0x1002_0000 + VIRTIO_PCI_DEVICE_OFF as u32);
    insns.push(ldr_w(8, 5, 0));
    load_u32(&mut insns, 9, 128);
    insns.push(subs_x(31, 8, 9));
    fail_patches.push(insns.len());
    insns.push(0);

    // 3. Pass: PSCI SYSTEM_OFF (0x8400_0008).
    load_u32(&mut insns, 0, 0x8400_0008);
    insns.push(hvc0);

    // Fail: PSCI SYSTEM_RESET (0x8400_0009) so mismatch is distinguishable.
    let fail_idx = insns.len();
    load_u32(&mut insns, 0, 0x8400_0009);
    insns.push(hvc0);

    for idx in fail_patches {
        insns[idx] = b_ne((fail_idx - idx) as i32);
    }

    let mut code = Vec::with_capacity(insns.len() * 4);
    for w in insns {
        code.extend_from_slice(&w.to_le_bytes());
    }

    let dir = test_work_dir();
    let dts_path = dir.path().join("func_arm64_vga_blk.dts");
    let elf_path = dir.path().join("func_arm64_vga_blk.elf");
    fs::write(&dts_path, dts).expect("write ARM64 DTS");
    fs::write(&elf_path, make_aarch64_elf64(0x4000_0000, &code))
        .expect("write ARM64 ELF");

    let mut opts = MachineOptions::default();
    opts.kernel = Some(elf_path);
    let backends = RuntimeBackends::new();
    let mut machine = build_machine_from_dts(&dts_path, None, &opts, &backends)
        .expect("build ARM64 functional machine");

    // Attach headless display sink to inspect rendered framebuffer.
    let sink = HeadlessDisplaySink::new();
    let vga = machine
        .instances()
        .iter()
        .find_map(|i| {
            (&*i.device as &dyn std::any::Any)
                .downcast_ref::<BochsVgaDt>()
                .map(|d| Arc::clone(d.device()))
        })
        .expect("BochsVgaDt probed");
    vga.add_sink(
        Arc::clone(&sink) as Arc<dyn machina_hw_core::display::DisplaySink>
    );

    let res = machine.run().expect("run ARM64 guest");
    assert_eq!(res.power, Some(PowerRequest::Shutdown));

    // Flush VGA framebuffer and verify exact AArch64 guest pixel output!
    vga.refresh_scanout();
    let surf = sink.latest_surface();
    assert_eq!((surf.width(), surf.height()), (64, 32));
    assert_eq!(surf.pixel_at(0, 0), Some(0x00FF_8800));
}

#[test]
fn functional_aarch64_virt_catalog_board_and_virtio_input_pci() {
    use machina_hw_core::input::{InputEvent, MouseButton};
    use machina_hw_virtio::dt::VirtioPciInputDt;
    use machina_hw_virtio::input::{
        BTN_LEFT, EV_KEY, EV_SYN, SYN_REPORT, VIRTIO_ID_INPUT,
        VIRTIO_INPUT_CFG_ID_NAME,
    };
    use machina_hw_virtio::pci::{
        VIRTIO_PCI_COMMON_OFF, VIRTIO_PCI_DEVICE_BASE, VIRTIO_PCI_DEVICE_OFF,
        VIRTIO_PCI_NOTIFY_OFF, VIRTIO_PCI_VENDOR_ID,
    };
    use machina_platform::{build_machine, HwRoot};

    // 1. Assemble the embedded `aarch64-virt` desktop/UEFI catalog board.
    let root = HwRoot::embedded();
    let target = root
        .resolve_target("aarch64-virt")
        .expect("resolve aarch64-virt");
    let dir = test_work_dir();
    let elf_path = dir.path().join("aarch64_virt_noop.elf");
    let nop_psci: [u32; 3] = [0xD280_0100, 0xF2B0_8000, 0xD400_0002];
    let mut code = Vec::new();
    for w in nop_psci {
        code.extend_from_slice(&w.to_le_bytes());
    }
    fs::write(&elf_path, make_aarch64_elf64(0x4000_0000, &code))
        .expect("write minimal ELF");
    let mut opts = MachineOptions::default();
    opts.kernel = Some(elf_path);
    let backends = RuntimeBackends::new();
    let machine = build_machine(&root, &target, &opts, &backends)
        .expect("build aarch64-virt board");

    // Verify VirtIO-Input PCI probed at BDF 00:04.0 and responds on BAR4.
    let space = machine.address_space();
    let ecam = 0x3000_0000u64;
    let bdf_off = 4u64 << 15; // bus 0, dev 4, fn 0
    let id = space.read(GPA::new(ecam + bdf_off), 4) as u32;
    let expected_id =
        (u32::from(VIRTIO_PCI_DEVICE_BASE + VIRTIO_ID_INPUT as u16) << 16)
            | u32::from(VIRTIO_PCI_VENDOR_ID);
    assert_eq!(id, expected_id);

    let bar4 = 0x1004_0000u64;
    space.write(GPA::new(ecam + bdf_off + 0x20), 4, bar4);
    space.write(
        GPA::new(ecam + bdf_off + 0x04),
        2,
        u64::from(PCI_CMD_MEMORY | PCI_CMD_BUS_MASTER),
    );

    // Query VIRTIO_INPUT_CFG_ID_NAME via BAR4 DEVICE_CFG.
    let dev_cfg = bar4 + VIRTIO_PCI_DEVICE_OFF;
    space.write(GPA::new(dev_cfg), 1, u64::from(VIRTIO_INPUT_CFG_ID_NAME));
    space.write(GPA::new(dev_cfg + 1), 1, 0);
    let name_len = space.read(GPA::new(dev_cfg + 2), 1) as usize;
    assert!(name_len > 0);
    let mut name_bytes = vec![0u8; name_len];
    for (i, b) in name_bytes.iter_mut().enumerate() {
        *b = space.read(GPA::new(dev_cfg + 8 + i as u64), 1) as u8;
    }
    assert!(String::from_utf8_lossy(&name_bytes).contains("Machina"));

    // Push a key press + left mouse click into InputDeviceBase and read the
    // resulting 8-byte virtio_input_event packets via VirtQueue 0 DMA!
    let input_dt = machine
        .instances()
        .iter()
        .find_map(|i| {
            (&*i.device as &dyn std::any::Any)
                .downcast_ref::<VirtioPciInputDt>()
        })
        .expect("VirtioPciInputDt probed");
    input_dt.input().push_event(InputEvent::Key {
        code: 30, // KEY_A
        pressed: true,
    });
    input_dt.input().push_event(InputEvent::Button {
        button: MouseButton::Left,
        pressed: true,
    });

    // Program eventq (queue 0) in RAM at 0x4010_0000 with 4 descriptors.
    let desc_addr = 0x4010_0000u64;
    let avail_addr = 0x4010_1000u64;
    let used_addr = 0x4010_2000u64;
    let buf_base = 0x4010_4000u64;
    for i in 0..4u64 {
        let d = desc_addr + i * 16;
        space.write(GPA::new(d), 8, buf_base + i * 16);
        space.write(GPA::new(d + 8), 4, 8);
        space.write(GPA::new(d + 12), 2, 2); // VRING_DESC_F_WRITE
        space.write(GPA::new(avail_addr + 4 + i * 2), 2, i);
    }
    space.write(GPA::new(avail_addr + 2), 2, 4);

    let common = bar4 + VIRTIO_PCI_COMMON_OFF;
    space.write(GPA::new(common + 0x14), 1, 0x0F); // DRIVER_OK
    space.write(GPA::new(common + 0x16), 2, 0); // queue_select = 0
    space.write(GPA::new(common + 0x18), 2, 16); // queue_size = 16
    space.write(GPA::new(common + 0x20), 4, desc_addr);
    space.write(GPA::new(common + 0x24), 4, desc_addr >> 32);
    space.write(GPA::new(common + 0x28), 4, avail_addr);
    space.write(GPA::new(common + 0x2C), 4, avail_addr >> 32);
    space.write(GPA::new(common + 0x30), 4, used_addr);
    space.write(GPA::new(common + 0x34), 4, used_addr >> 32);
    space.write(GPA::new(common + 0x1C), 2, 1); // queue_enable = 1
    space.write(GPA::new(bar4 + VIRTIO_PCI_NOTIFY_OFF), 2, 0);

    let used_idx = space.read(GPA::new(used_addr + 2), 2);
    assert_eq!(used_idx, 4);

    let read_ev = |slot: u64| -> (u16, u16, u32) {
        let p = buf_base + slot * 16;
        let ty = space.read(GPA::new(p), 2) as u16;
        let code = space.read(GPA::new(p + 2), 2) as u16;
        let val = space.read(GPA::new(p + 4), 4) as u32;
        (ty, code, val)
    };
    assert_eq!(read_ev(0), (EV_KEY, 30, 1));
    assert_eq!(read_ev(1), (EV_SYN, SYN_REPORT, 0));
    assert_eq!(read_ev(2), (EV_KEY, BTN_LEFT, 1));
    assert_eq!(read_ev(3), (EV_SYN, SYN_REPORT, 0));
}

#[test]
fn functional_pflash_interleaved_2x16_write_buffer_edk2_regression() {
    use machina_hw_storage::pflash::{PFlashCfi01, PFlashCfi01Config};
    use machina_hw_storage::{FlashMedia, MemBackend};

    let media =
        FlashMedia::new(MemBackend::new(vec![0xFF; 0x4_0000], false), 0x1_0000)
            .expect("create flash media");
    let cfg = PFlashCfi01Config {
        bank_width: 4,
        device_width: 2,
        max_device_width: 2,
        sector_len: 0x1_0000,
        num_blocks: 4,
        ..PFlashCfi01Config::default()
    };
    let flash = PFlashCfi01::new(media, cfg).expect("create 2x16 pflash");

    // EDK2 NorFlashDxe sends interleaved 2x16-bit write-to-buffer (0x00e8_00e8),
    // count = N-1 replicated across both 16-bit chips (0x0003_0003 for 4 words),
    // then 4 words, then confirm (0x00d0_00d0), then read-array (0x00ff_00ff).
    flash.do_write(0x100, 4, 0x00E8_00E8);
    let sr = flash.do_read(0x100, 4);
    assert_eq!(sr & 0x0080_0080, 0x0080_0080);
    flash.do_write(0x100, 4, 0x0003_0003);
    for i in 0..4u64 {
        flash.do_write(0x100 + i * 4, 4, 0x1122_3340 + i);
    }
    flash.do_write(0x100, 4, 0x00D0_00D0);
    let sr_done = flash.do_read(0x100, 4);
    assert_eq!(sr_done, 0x0080_0080);
    flash.do_write(0x100, 4, 0x00FF_00FF);

    for i in 0..4u64 {
        assert_eq!(flash.do_read(0x100 + i * 4, 4), 0x1122_3340 + i);
    }
}

#[test]
fn functional_aarch64_smp_psci_cpu_on_and_context_id() {
    use machina_platform::{build_machine, HwRoot};

    // 2-core aarch64-virt guest:
    //   CPU 0 starts at 0x4000_0000:
    //     - Calls PSCI_CPU_ON_64 (0xC400_0003) with target=1,
    //       entry=0x4000_0100, context_id=0xCAFE_1234.
    //     - Polls mailbox at 0x4001_0000 until non-zero.
    //     - Calls PSCI_SYSTEM_OFF (0x8400_0008).
    //   CPU 1 enters at 0x4000_0100 with X0 = 0xCAFE_1234:
    //     - Reads MPIDR_EL1, masks Aff0 (1), stores (X0 | Aff0) at 0x4001_0000.
    //     - Calls PSCI_CPU_OFF (0x8400_0002).
    let mut code = vec![0u8; 0x140];
    let cpu0_insns: [u32; 16] = [
        0xD280_0060, // movz x0, #0x0003
        0xF2B8_8000, // movk x0, #0xc400, lsl #16 (PSCI_CPU_ON_64)
        0xD280_0021, // movz x1, #1 (target MPIDR Aff0 = 1)
        0xD280_2002, // movz x2, #0x0100
        0xF2A8_0002, // movk x2, #0x4000, lsl #16 (entry = 0x4000_0100)
        0xD282_4683, // movz x3, #0x1234
        0xF2B9_5FC3, // movk x3, #0xcafe, lsl #16 (context_id = 0xCAFE_1234)
        0xD400_0002, // hvc #0
        // Poll mailbox at 0x4001_0000:
        0xD280_000A, // movz x10, #0
        0xF2A8_002A, // movk x10, #0x4001, lsl #16
        0xF940_014B, // ldr x11, [x10]
        0xB4FF_FFEB, // cbz x11, -4
        // Store PSCI return code x0 at [x10 + 8] and power off:
        0xF900_0540, // str x0, [x10, #8]
        0xD280_0100, // movz x0, #0x0008
        0xF2B0_8000, // movk x0, #0x8400, lsl #16 (PSCI_SYSTEM_OFF)
        0xD400_0002, // hvc #0
    ];
    for (i, w) in cpu0_insns.iter().enumerate() {
        code[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    let cpu1_insns: [u32; 8] = [
        0xD538_00A1, // mrs x1, mpidr_el1
        0x9240_1C21, // and x1, x1, #0xff
        0xAA01_0002, // orr x2, x0, x1
        0xD280_000A, // movz x10, #0
        0xF2A8_002A, // movk x10, #0x4001, lsl #16
        0xF900_0142, // str x2, [x10]
        0xD280_0040, // movz x0, #0x0002
        0xF2B0_8000, // movk x0, #0x8400, lsl #16 (PSCI_CPU_OFF)
    ];
    for (i, w) in cpu1_insns.iter().enumerate() {
        let off = 0x100 + i * 4;
        code[off..off + 4].copy_from_slice(&w.to_le_bytes());
    }
    code[0x120..0x124].copy_from_slice(&0xD400_0002u32.to_le_bytes()); // hvc #0

    let root = HwRoot::embedded();
    let target = root
        .resolve_target("aarch64-virt")
        .expect("resolve aarch64-virt");
    let dir = test_work_dir();
    let elf_path = dir.path().join("aarch64_smp_psci.elf");
    fs::write(&elf_path, make_aarch64_elf64(0x4000_0000, &code))
        .expect("write SMP ELF");

    let mut opts = MachineOptions::default();
    opts.fixups.smp = Some(2);
    opts.kernel = Some(elf_path);
    let backends = RuntimeBackends::new();
    let mut machine = build_machine(&root, &target, &opts, &backends)
        .expect("build 2-core aarch64-virt");
    let res = machine.run().expect("run 2-core PSCI SMP guest");
    assert_eq!(res.power, Some(PowerRequest::Shutdown));

    let space = machine.address_space();
    assert_eq!(space.read(GPA::new(0x4001_0000), 8), 0xCAFE_1235);
    assert_eq!(space.read(GPA::new(0x4001_0008), 8), 0);
}

#[test]
fn functional_arm64_acpi_fw_cfg_be_gicv3_its_and_nvme_pci() {
    use machina_hw_firmware::{FwCfg, FwCfgMmio};
    use machina_hw_intc::gicv3::{GicV3, GicV3Its, GicV3ItsMmio};
    use machina_hw_storage::nvme::NvmeController;
    use machina_hw_storage::MemBackend;
    use machina_memory::region::MmioOps;
    use machina_platform::acpi::{build_arm64_acpi, Arm64AcpiConfig};

    // 1. ARM64 ACPI 6.3 table generation + big-endian fw_cfg MMIO.
    let cfg = Arm64AcpiConfig {
        num_cpus: 2,
        gicd_base: 0x0800_0000,
        gicr_base: 0x080A_0000,
        gicr_size: 0x0008_0000,
        its_base: Some(0x0808_0000),
        uart_base: 0x0900_0000,
        uart_gsiv: 33,
        rtc_base: Some(0x0901_0000),
        rtc_gsiv: 34,
        pcie_ecam_base: 0x3000_0000,
        pcie_ecam_size: 0x0100_0000,
        pcie_mmio32_base: 0x1000_0000,
        pcie_mmio32_size: 0x2000_0000,
        pcie_mmio64_base: Some((0x80_0000_0000, 0x8000_0000)),
        pcie_irq_base: 35,
    };
    let blobs = build_arm64_acpi(&cfg);
    assert_eq!(&blobs.rsdp[0..8], b"RSD PTR ");
    assert!(!blobs.tables.is_empty());
    assert_eq!(blobs.table_loader.len() % 128, 0);

    let fw = FwCfg::new();
    fw.add_file(0x0021, "etc/acpi/tables", blobs.tables);
    let mmio = FwCfgMmio::new(Arc::clone(&fw));
    mmio.set_big_endian_mmio(true);
    // Big-endian selector write for 0x0000 ("QEMU" signature in LE memory order).
    mmio.write(0x08, 2, 0u16.swap_bytes() as u64);
    assert_eq!(mmio.read(0x00, 4), u32::from_le_bytes(*b"QEMU") as u64);

    // 2. GICv3 ITS command queue (MAPD/MAPC/MAPTI) + GITS_TRANSLATER -> LPI.
    let mut root = MemoryRegion::container("root", 0x10_0000);
    let (ram, _blk) = MemoryRegion::ram("ram", 0x4_0000);
    root.add_subregion(ram, GPA::new(0));
    let space = Arc::new(AddressSpace::new(root));

    let gic = Arc::new(GicV3::new(2, 128));
    gic.attach_dma_space(Arc::clone(&space));
    // Enable LPIs on CPU 0 redistributor (`GICR_CTLR` bit 0).
    gic.gicr_write(0x0000, 1, 4);

    let its = Arc::new(GicV3Its::new());
    its.attach_gic(Arc::clone(&gic));
    its.attach_dma_space(Arc::clone(&space));
    let its_mmio = GicV3ItsMmio(Arc::clone(&its));
    // Program GITS_CBASER at GPA 0x10000 (Valid=1<<63, 1 page = 0) and enable ITS.
    its_mmio.write(0x0080, 8, (1u64 << 63) | 0x1_0000);
    its_mmio.write(0x0000, 4, 1);

    // Write MAPD (dev=0x30), MAPC (icid=1 -> cpu 0), MAPTI (dev=0x30, ev=0 -> LPI 8192, icid=1).
    let mut cmdq = vec![0u8; 96];
    // Cmd 0: MAPD (0x08) dev=0x30, valid=1<<63
    cmdq[0..8].copy_from_slice(&(0x08u64 | (0x30u64 << 32)).to_le_bytes());
    cmdq[16..24].copy_from_slice(&((1u64 << 63) | 0x2_0000).to_le_bytes());
    // Cmd 1: MAPC (0x09) icid=1, rdbase=0, valid=1<<63
    cmdq[32..40].copy_from_slice(&0x09u64.to_le_bytes());
    cmdq[48..56].copy_from_slice(&((1u64 << 63) | 1u64).to_le_bytes());
    // Cmd 2: MAPTI (0x0A) dev=0x30, ev=0, pINTID=8192, icid=1
    cmdq[64..72].copy_from_slice(&(0x0Au64 | (0x30u64 << 32)).to_le_bytes());
    cmdq[72..80].copy_from_slice(&(8192u64 << 32).to_le_bytes());
    cmdq[80..88].copy_from_slice(&1u64.to_le_bytes());
    assert!(space.write_bytes(GPA::new(0x1_0000), &cmdq));
    its_mmio.write(0x0088, 8, 96); // GITS_CWRITER = 96

    its.translate_msi(0x30, 0);
    assert_eq!(gic.ack_irq(0), 8192);

    // 3. NVMe 1.4 PCIe controller 64-bit BAR0 probe and Admin Identify.
    let backend = Arc::new(MemBackend::new(vec![0x5Au8; 0x1_0000], false));
    let nvme = NvmeController::new("nvme-test", backend);
    let bridge = PciHostBridge::new("pcie-nvme");
    bridge.attach_dma_space(Arc::clone(&space));
    let bdf = PciAddress::new(0, 6, 0).unwrap();
    bridge
        .attach_device(bdf, Arc::clone(&nvme) as Arc<dyn PciDevice>)
        .unwrap();
    let ecam = bridge.ecam_mmio();
    assert_eq!(ecam.read(bdf.ecam_offset(0x00), 4), 0x0010_1B36);
    assert_eq!(ecam.read(bdf.ecam_offset(0x08), 4) >> 8, 0x0108_02);
    // Assign 64-bit BAR0 at 0x80_0000_0000 and verify VS = NVMe 1.4 (0x0001_0400).
    ecam.write(bdf.ecam_offset(PCI_BAR0), 4, 0x0000_0000);
    ecam.write(bdf.ecam_offset(PCI_BAR0 + 4), 4, 0x0000_0080);
    ecam.write(
        bdf.ecam_offset(PCI_COMMAND),
        2,
        u64::from(PCI_CMD_MEMORY | PCI_CMD_BUS_MASTER),
    );
    let win64 = bridge.mmio_window(0x80_0000_0000);
    assert_eq!(win64.read(0x08, 4), 0x0001_0400);
}
