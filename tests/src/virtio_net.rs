use std::sync::Arc;

use machina_hw_virtio::net::{
    parse_mac, NetBackend, PipeBackend, VirtioNet, DEFAULT_MAC,
    VIRTIO_NET_HDR_SIZE_BASE, VIRTIO_NET_HDR_SIZE_MRG,
};
use machina_hw_virtio::VirtioDevice;

// ── TapBackend error ─────────────────────────────────
// TapBackend only exists on Linux (/dev/net/tun + TUNSETIFF).

#[cfg(target_os = "linux")]
#[test]
fn test_tap_backend_invalid_ifname() {
    use machina_hw_virtio::net::TapBackend;
    let result = TapBackend::new("nonexistent_xyz99");
    assert!(result.is_err());
}

// ── parse_mac ─────────────────────────────────────────

#[test]
fn test_parse_mac_valid() {
    let mac = parse_mac("52:54:00:12:34:56").unwrap();
    assert_eq!(mac, [0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
}

#[test]
fn test_parse_mac_all_ff() {
    let mac = parse_mac("ff:ff:ff:ff:ff:ff").unwrap();
    assert_eq!(mac, [0xff; 6]);
}

#[test]
fn test_parse_mac_empty() {
    assert!(parse_mac("").is_err());
}

#[test]
fn test_parse_mac_too_few() {
    assert!(parse_mac("52:54:00:12:34").is_err());
}

#[test]
fn test_parse_mac_too_many() {
    assert!(parse_mac("52:54:00:12:34:56:78").is_err());
}

#[test]
fn test_parse_mac_bad_hex() {
    assert!(parse_mac("ZZ:54:00:12:34:56").is_err());
}

// ── VirtioDevice trait ────────────────────────────────

fn make_net() -> VirtioNet {
    let pipe = PipeBackend::new().expect("pipe backend");
    VirtioNet::new_default(Arc::new(pipe))
}

#[test]
fn test_net_device_id() {
    let net = make_net();
    assert_eq!(net.device_id(), 1);
}

#[test]
fn test_net_num_queues() {
    let net = make_net();
    assert_eq!(net.num_queues(), 2);
}

#[test]
fn test_net_features() {
    let net = make_net();
    let f = net.features();
    assert_ne!(f & (1 << 32), 0); // VERSION_1
    assert_ne!(f & (1 << 5), 0); // MAC
    assert_ne!(f & (1 << 16), 0); // STATUS
    assert_ne!(f & (1 << 15), 0); // MRG_RXBUF
}

// ── Config space ──────────────────────────────────────

#[test]
fn test_net_config_mac() {
    let net = make_net();
    for i in 0..6u64 {
        let byte = net.config_read(i, 1) as u8;
        assert_eq!(byte, DEFAULT_MAC[i as usize]);
    }
}

#[test]
fn test_net_config_status() {
    let net = make_net();
    let status = net.config_read(6, 2) as u16;
    assert_eq!(status, 1); // link up
}

#[test]
fn test_net_config_max_vq_pairs_hidden_without_mq_feature() {
    let net = make_net();
    assert_eq!(net.features() & (1 << 22), 0); // MQ not advertised
    let pairs = net.config_read(8, 2) as u16;
    assert_eq!(pairs, 0);
}

#[test]
fn test_net_config_out_of_range() {
    let net = make_net();
    assert_eq!(net.config_read(100, 1), 0);
}

// ── Feature negotiation ──────────────────────────────

#[test]
fn test_net_hdr_size_base() {
    let mut net = make_net();
    // Ack features without MRG_RXBUF.
    net.ack_features((1u64 << 32) | (1 << 5));
    assert_eq!(net.hdr_size(), VIRTIO_NET_HDR_SIZE_BASE);
}

#[test]
fn test_net_hdr_size_mrg() {
    let mut net = make_net();
    // Ack features with MRG_RXBUF.
    net.ack_features((1u64 << 32) | (1 << 5) | (1 << 15));
    assert_eq!(net.hdr_size(), VIRTIO_NET_HDR_SIZE_MRG);
}

#[test]
fn test_net_reset_clears_features() {
    let mut net = make_net();
    net.ack_features(0xFFFF_FFFF);
    net.reset();
    assert_eq!(net.acked_features, 0);
}

// ── TX path (via MMIO transport) ─────────────────────

use std::sync::atomic::{AtomicBool, Ordering};

use machina_core::address::GPA;
use machina_hw_core::irq::{IrqLine, IrqSink};
use machina_hw_virtio::mmio::VirtioMmio;
use machina_memory::address_space::AddressSpace;
use machina_memory::region::{MemoryRegion, MmioOps};

fn make_empty_space() -> Arc<AddressSpace> {
    Arc::new(AddressSpace::new(MemoryRegion::container("dma", u64::MAX)))
}

fn make_guest_ram_space() -> Arc<AddressSpace> {
    let mut root = MemoryRegion::container("dma", u64::MAX);
    let (ram, _block) = MemoryRegion::ram("ram", RAM_SIZE as u64);
    root.add_subregion(ram, GPA::new(RAM_BASE));
    Arc::new(AddressSpace::new(root))
}

struct DummySink {
    level: AtomicBool,
}

impl IrqSink for DummySink {
    fn set_irq(&self, _irq: u32, level: bool) {
        self.level.store(level, Ordering::SeqCst);
    }
}

fn make_net_mmio() -> (VirtioMmio, Arc<DummySink>) {
    let pipe = PipeBackend::new().unwrap();
    let net = VirtioNet::new_default(Arc::new(pipe));
    let sink = Arc::new(DummySink {
        level: AtomicBool::new(false),
    });
    let irq = IrqLine::new(sink.clone() as Arc<dyn IrqSink>, 1);
    let mmio = VirtioMmio::new(Box::new(net), irq, make_empty_space());
    (mmio, sink)
}

#[test]
fn test_net_queue0_notify_is_noop() {
    let (dev, sink) = make_net_mmio();
    dev.write(0x070, 4, 0x0f); // DRIVER_OK
    dev.write(0x050, 4, 0); // QUEUE_NOTIFY queue 0 (RX)
    assert!(!sink.level.load(Ordering::SeqCst));
}

#[test]
fn test_net_rx_worker_starts_on_create() {
    let pipe = PipeBackend::new().unwrap();
    let net = VirtioNet::new_default(Arc::new(pipe));
    let sink = Arc::new(DummySink {
        level: AtomicBool::new(false),
    });
    let irq = IrqLine::new(sink.clone() as Arc<dyn IrqSink>, 1);
    let mmio = VirtioMmio::new(Box::new(net), irq, make_empty_space());
    // The RX worker should be running. Dropping
    // the VirtioMmio should join the worker thread
    // without hanging.
    std::thread::sleep(std::time::Duration::from_millis(50));
    drop(mmio);
}

#[test]
fn test_net_drop_joins_rx_thread() {
    let pipe = PipeBackend::new().unwrap();
    let net = VirtioNet::new_default(Arc::new(pipe));
    let sink = Arc::new(DummySink {
        level: AtomicBool::new(false),
    });
    let irq = IrqLine::new(sink.clone() as Arc<dyn IrqSink>, 1);
    let mmio = VirtioMmio::new(Box::new(net), irq, make_empty_space());
    let start = std::time::Instant::now();
    drop(mmio);
    let elapsed = start.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "drop took too long: {:?}",
        elapsed
    );
}

#[test]
fn test_net_reset_does_not_deadlock() {
    let pipe = PipeBackend::new().unwrap();
    let backend = Arc::new(pipe);
    let net_backend: Arc<dyn machina_hw_virtio::net::NetBackend> =
        Arc::clone(&backend) as _;
    let net = VirtioNet::new_default(net_backend);
    let sink = Arc::new(DummySink {
        level: AtomicBool::new(false),
    });
    let irq = IrqLine::new(sink.clone() as Arc<dyn IrqSink>, 1);
    let mmio = VirtioMmio::new(Box::new(net), irq, make_empty_space());
    // Inject a packet so the RX worker has data.
    backend.inject_packet(b"hello").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    // Reset via MMIO STATUS write (holds MMIO lock
    // during device.reset()). Must not deadlock.
    let start = std::time::Instant::now();
    mmio.write(0x070, 4, 0); // STATUS = 0 → reset
    let elapsed = start.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(300),
        "reset deadlocked: {:?}",
        elapsed
    );
    drop(mmio);
}

// ── AC-3: deterministic lifecycle ────────────────────

#[test]
fn test_net_stop_within_200ms() {
    let (mmio, _) = make_net_mmio();
    let start = std::time::Instant::now();
    drop(mmio);
    assert!(start.elapsed() < std::time::Duration::from_millis(200),);
}

#[test]
fn test_net_reset_contention_via_shared_state() {
    let pipe = PipeBackend::new().unwrap();
    let backend = Arc::new(pipe);
    let nb: Arc<dyn machina_hw_virtio::net::NetBackend> =
        Arc::clone(&backend) as _;
    let net = VirtioNet::new_default(nb);
    let sink = Arc::new(DummySink {
        level: AtomicBool::new(false),
    });
    let irq = IrqLine::new(sink.clone() as Arc<dyn IrqSink>, 1);
    let mmio = VirtioMmio::new(Box::new(net), irq, make_empty_space());

    // Hold the MMIO lock to force worker contention.
    let ss = mmio.shared_state();
    let _guard = ss.lock().unwrap();

    // Inject packet while lock is held — worker will
    // try_lock and skip.
    backend.inject_packet(b"pkt1").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(150));

    // Release lock, then reset from the transport.
    drop(_guard);
    let start = std::time::Instant::now();
    mmio.write(0x070, 4, 0); // reset
    assert!(
        start.elapsed() < std::time::Duration::from_millis(200),
        "reset contention deadlocked"
    );

    drop(mmio);
}

// ── AC-4: distinct IRQ assertion ─────────────────────

#[test]
fn test_net_irq_distinct_from_blk() {
    use machina_platform::{build_devicetree, CliFixups, HwRoot};

    let root = HwRoot::embedded();
    let target = root.resolve_target("riscv64-ref").expect("riscv64-ref");
    let mut fixups = CliFixups::default();
    fixups.drives.insert(0);
    fixups.netdevs.insert(0);
    let tree =
        build_devicetree(&root, &target, &[], &[], &fixups).expect("build dt");
    let blk = tree
        .node_by_path("/soc/virtio_mmio@10001000")
        .expect("virtio blk node");
    let net = tree
        .node_by_path("/soc/virtio_mmio@10002000")
        .expect("virtio net node");
    let blk_irq = tree.interrupts(blk).expect("blk irq")[0].cells[0];
    let net_irq = tree.interrupts(net).expect("net irq")[0].cells[0];
    assert_ne!(net_irq, blk_irq, "net IRQ must differ from block IRQ");
    assert_eq!(net_irq, 12);
}

// ── AC-2: descriptor-backed TX test ──────────────────

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 4 * 1024 * 1024;

fn setup_tx_queue(
    space: &AddressSpace,
    desc_off: u64,
    avail_off: u64,
    used_off: u64,
    data_off: u64,
    payload: &[u8],
    hdr_size: usize,
) {
    let mut frame = vec![0u8; hdr_size + payload.len()];
    frame[hdr_size..].copy_from_slice(payload);
    assert!(space.write_bytes(GPA::new(RAM_BASE + data_off), &frame));

    let total = frame.len() as u32;
    let mut desc = [0u8; 16];
    desc[0..8].copy_from_slice(&(RAM_BASE + data_off).to_le_bytes());
    desc[8..12].copy_from_slice(&total.to_le_bytes());
    assert!(space.write_bytes(GPA::new(RAM_BASE + desc_off), &desc));

    let mut avail = [0u8; 6];
    avail[2..4].copy_from_slice(&1u16.to_le_bytes());
    assert!(space.write_bytes(GPA::new(RAM_BASE + avail_off), &avail));

    assert!(space.write_bytes(GPA::new(RAM_BASE + used_off), &[0u8; 4]));
}

#[test]
fn test_net_tx_strips_header_and_sends() {
    use machina_hw_virtio::queue::VirtQueue;

    let space = make_guest_ram_space();
    let pipe = PipeBackend::new().unwrap();
    let pipe_arc = Arc::new(pipe);
    let nb: Arc<dyn machina_hw_virtio::net::NetBackend> =
        Arc::clone(&pipe_arc) as _;
    let mut net = VirtioNet::new_default(nb);

    let desc_off: u64 = 0x1000;
    let avail_off: u64 = 0x2000;
    let used_off: u64 = 0x3000;
    let data_off: u64 = 0x4000;
    let payload = b"ETHERNET_FRAME_DATA";
    let hdr_size = VIRTIO_NET_HDR_SIZE_BASE;

    setup_tx_queue(
        &space, desc_off, avail_off, used_off, data_off, payload, hdr_size,
    );

    let mut queue = VirtQueue::new();
    queue.num = 16;
    queue.ready = true;
    queue.desc_addr = RAM_BASE + desc_off;
    queue.avail_addr = RAM_BASE + avail_off;
    queue.used_addr = RAM_BASE + used_off;

    let n = net.handle_queue_space(1, &mut queue, &space);
    assert!(n > 0, "handle_queue_space should process TX");

    let mut recv_buf = [0u8; 256];
    let nr = pipe_arc.read_packet(&mut recv_buf).unwrap();
    assert_eq!(
        &recv_buf[..nr],
        payload,
        "TX should strip vnet header and send payload"
    );

    drop(net);
}

// ── AC-2: descriptor-backed RX test ──────────────────

fn setup_rx_queue(
    space: &AddressSpace,
    desc_off: u64,
    avail_off: u64,
    used_off: u64,
    buf_off: u64,
    buf_len: u32,
) {
    let mut desc = [0u8; 16];
    desc[0..8].copy_from_slice(&(RAM_BASE + buf_off).to_le_bytes());
    desc[8..12].copy_from_slice(&buf_len.to_le_bytes());
    desc[12..14].copy_from_slice(&0x0002u16.to_le_bytes());
    assert!(space.write_bytes(GPA::new(RAM_BASE + desc_off), &desc));

    let mut avail = [0u8; 6];
    avail[2..4].copy_from_slice(&1u16.to_le_bytes());
    assert!(space.write_bytes(GPA::new(RAM_BASE + avail_off), &avail));

    assert!(space.write_bytes(GPA::new(RAM_BASE + used_off), &[0u8; 4]));
}

fn read_used_idx(space: &AddressSpace, used_off: u64) -> u16 {
    let mut raw = [0u8; 2];
    assert!(space.read_bytes(GPA::new(RAM_BASE + used_off + 2), &mut raw));
    u16::from_le_bytes(raw)
}

fn read_used_len(space: &AddressSpace, used_off: u64, idx: u16) -> u32 {
    let entry_off = used_off + 4 + (idx as u64) * 8 + 4;
    let mut raw = [0u8; 4];
    assert!(space.read_bytes(GPA::new(RAM_BASE + entry_off), &mut raw));
    u32::from_le_bytes(raw)
}

#[test]
fn test_net_rx_descriptor_payload() {
    let space = make_guest_ram_space();
    let pipe = PipeBackend::new().unwrap();
    let backend = Arc::new(pipe);
    let nb: Arc<dyn NetBackend> = Arc::clone(&backend) as _;
    let net = VirtioNet::new_default(nb);
    let sink = Arc::new(DummySink {
        level: AtomicBool::new(false),
    });
    let irq = IrqLine::new(sink.clone() as Arc<dyn IrqSink>, 1);
    let dev = VirtioMmio::new(Box::new(net), irq, Arc::clone(&space));

    let desc_off: u64 = 0x10000;
    let avail_off: u64 = 0x11000;
    let used_off: u64 = 0x12000;
    let buf_off: u64 = 0x13000;
    let buf_len: u32 = 4096;

    setup_rx_queue(&space, desc_off, avail_off, used_off, buf_off, buf_len);

    dev.write(0x030, 4, 0);
    dev.write(0x038, 4, 16);
    dev.write(0x080, 4, (RAM_BASE + desc_off) & 0xFFFF_FFFF);
    dev.write(0x084, 4, (RAM_BASE + desc_off) >> 32);
    dev.write(0x090, 4, (RAM_BASE + avail_off) & 0xFFFF_FFFF);
    dev.write(0x094, 4, (RAM_BASE + avail_off) >> 32);
    dev.write(0x0a0, 4, (RAM_BASE + used_off) & 0xFFFF_FFFF);
    dev.write(0x0a4, 4, (RAM_BASE + used_off) >> 32);
    dev.write(0x044, 4, 1);
    dev.write(0x070, 4, 0x0f);

    let payload = b"RX_TEST_PAYLOAD";
    backend.inject_packet(payload).unwrap();

    let mut used = 0u16;
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        used = read_used_idx(&space, used_off);
        if used > 0 {
            break;
        }
    }
    assert!(used > 0, "RX worker did not consume packet");

    let hdr = VIRTIO_NET_HDR_SIZE_BASE;
    let used_len = read_used_len(&space, used_off, 0) as usize;
    assert_eq!(used_len, hdr + payload.len(), "used length mismatch");

    let mut frame = vec![0u8; hdr + payload.len()];
    assert!(space.read_bytes(GPA::new(RAM_BASE + buf_off), &mut frame));
    assert!(
        frame[..hdr].iter().all(|&b| b == 0),
        "vnet header should be zeros"
    );
    assert_eq!(&frame[hdr..], payload, "payload mismatch in guest RAM");

    drop(dev);
}

// ── AC-2: negotiated 12-byte MRG_RXBUF RX header ─

#[test]
fn test_net_rx_mrg_rxbuf_12byte_header() {
    let space = make_guest_ram_space();
    let pipe = PipeBackend::new().unwrap();
    let backend = Arc::new(pipe);
    let nb: Arc<dyn NetBackend> = Arc::clone(&backend) as _;
    let net = VirtioNet::new_default(nb);
    let sink = Arc::new(DummySink {
        level: AtomicBool::new(false),
    });
    let irq = IrqLine::new(sink.clone() as Arc<dyn IrqSink>, 1);
    let dev = VirtioMmio::new(Box::new(net), irq, Arc::clone(&space));

    let feat_lo: u32 = (1 << 5) | (1 << 15) | (1 << 16);
    let feat_hi: u32 = 1;
    dev.write(0x024, 4, 0);
    dev.write(0x020, 4, feat_lo as u64);
    dev.write(0x024, 4, 1);
    dev.write(0x020, 4, feat_hi as u64);
    dev.write(0x070, 4, 0x08);

    let desc_off: u64 = 0x40000;
    let avail_off: u64 = 0x41000;
    let used_off: u64 = 0x42000;
    let buf_off: u64 = 0x43000;

    setup_rx_queue(&space, desc_off, avail_off, used_off, buf_off, 4096);

    dev.write(0x030, 4, 0);
    dev.write(0x038, 4, 16);
    dev.write(0x080, 4, (RAM_BASE + desc_off) & 0xFFFF_FFFF);
    dev.write(0x084, 4, (RAM_BASE + desc_off) >> 32);
    dev.write(0x090, 4, (RAM_BASE + avail_off) & 0xFFFF_FFFF);
    dev.write(0x094, 4, (RAM_BASE + avail_off) >> 32);
    dev.write(0x0a0, 4, (RAM_BASE + used_off) & 0xFFFF_FFFF);
    dev.write(0x0a4, 4, (RAM_BASE + used_off) >> 32);
    dev.write(0x044, 4, 1);
    dev.write(0x070, 4, 0x0f);

    let payload = b"MRG_PAYLOAD";
    backend.inject_packet(payload).unwrap();

    let mut used = 0u16;
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        used = read_used_idx(&space, used_off);
        if used > 0 {
            break;
        }
    }
    assert!(
        used > 0,
        "RX worker did not consume packet \
         with MRG_RXBUF"
    );

    let hdr = VIRTIO_NET_HDR_SIZE_MRG;
    let used_len = read_used_len(&space, used_off, 0) as usize;
    assert_eq!(
        used_len,
        hdr + payload.len(),
        "used length should be 12 + payload"
    );

    let mut frame = vec![0u8; hdr + payload.len()];
    assert!(space.read_bytes(GPA::new(RAM_BASE + buf_off), &mut frame));
    assert!(
        frame[..10].iter().all(|&b| b == 0),
        "first 10 header bytes should be zeros"
    );
    let num_buffers = u16::from_le_bytes(frame[10..12].try_into().unwrap());
    assert_eq!(num_buffers, 1, "num_buffers should be 1");
    assert_eq!(
        &frame[hdr..],
        payload,
        "payload after 12-byte header mismatch"
    );

    drop(dev);
}

// ── AC-3: restart-after-reset ────────────────────────

#[test]
fn test_net_restart_after_reset_consumes_packet() {
    let space = make_guest_ram_space();
    let pipe = PipeBackend::new().unwrap();
    let backend = Arc::new(pipe);
    let nb: Arc<dyn NetBackend> = Arc::clone(&backend) as _;
    let net = VirtioNet::new_default(nb);
    let sink = Arc::new(DummySink {
        level: AtomicBool::new(false),
    });
    let irq = IrqLine::new(sink.clone() as Arc<dyn IrqSink>, 1);
    let dev = VirtioMmio::new(Box::new(net), irq, Arc::clone(&space));

    let desc_off: u64 = 0x20000;
    let avail_off: u64 = 0x21000;
    let used_off: u64 = 0x22000;
    let buf_off: u64 = 0x23000;

    setup_rx_queue(&space, desc_off, avail_off, used_off, buf_off, 4096);
    dev.write(0x030, 4, 0);
    dev.write(0x038, 4, 16);
    dev.write(0x080, 4, (RAM_BASE + desc_off) & 0xFFFF_FFFF);
    dev.write(0x084, 4, (RAM_BASE + desc_off) >> 32);
    dev.write(0x090, 4, (RAM_BASE + avail_off) & 0xFFFF_FFFF);
    dev.write(0x094, 4, (RAM_BASE + avail_off) >> 32);
    dev.write(0x0a0, 4, (RAM_BASE + used_off) & 0xFFFF_FFFF);
    dev.write(0x0a4, 4, (RAM_BASE + used_off) >> 32);
    dev.write(0x044, 4, 1);
    dev.write(0x070, 4, 0x0f);

    backend.inject_packet(b"pkt1").unwrap();
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        if read_used_idx(&space, used_off) > 0 {
            break;
        }
    }
    assert!(
        read_used_idx(&space, used_off) > 0,
        "first packet not consumed"
    );

    dev.write(0x070, 4, 0);
    std::thread::sleep(std::time::Duration::from_millis(50));

    let desc2: u64 = 0x30000;
    let avail2: u64 = 0x31000;
    let used2: u64 = 0x32000;
    let buf2: u64 = 0x33000;
    setup_rx_queue(&space, desc2, avail2, used2, buf2, 4096);
    dev.write(0x030, 4, 0);
    dev.write(0x038, 4, 16);
    dev.write(0x080, 4, (RAM_BASE + desc2) & 0xFFFF_FFFF);
    dev.write(0x084, 4, (RAM_BASE + desc2) >> 32);
    dev.write(0x090, 4, (RAM_BASE + avail2) & 0xFFFF_FFFF);
    dev.write(0x094, 4, (RAM_BASE + avail2) >> 32);
    dev.write(0x0a0, 4, (RAM_BASE + used2) & 0xFFFF_FFFF);
    dev.write(0x0a4, 4, (RAM_BASE + used2) >> 32);
    dev.write(0x044, 4, 1);
    dev.write(0x070, 4, 0x0f);

    backend.inject_packet(b"pkt2").unwrap();
    let mut consumed = false;
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        if read_used_idx(&space, used2) > 0 {
            consumed = true;
            break;
        }
    }
    assert!(
        consumed,
        "restarted worker did not consume \
         post-reset packet"
    );

    let hdr = VIRTIO_NET_HDR_SIZE_BASE;
    let mut p = [0u8; 4];
    assert!(space.read_bytes(GPA::new(RAM_BASE + buf2 + hdr as u64), &mut p));
    assert_eq!(&p, b"pkt2");

    drop(dev);
}
