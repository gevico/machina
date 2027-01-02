// VirtIO network device with TAP (Linux only) and pipe
// backends.

use std::collections::VecDeque;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use machina_core::address::GPA;
use machina_hw_core::interconnect::EthPort;
use machina_memory::address_space::AddressSpace;

use crate::mmio::VirtioMmioState;
use crate::queue::{VirtQueue, VRING_DESC_F_WRITE};
use crate::VirtioDevice;

// VirtIO net feature bits.
const VIRTIO_NET_F_MAC: u64 = 1 << 5;
const VIRTIO_NET_F_MRG_RXBUF: u64 = 1 << 15;
const VIRTIO_NET_F_STATUS: u64 = 1 << 16;
const VIRTIO_NET_F_MQ: u64 = 1 << 22;
const VIRTIO_F_VERSION_1: u64 = 1 << 32;

// VirtIO net header sizes (bytes).
pub const VIRTIO_NET_HDR_SIZE_BASE: usize = 10;
pub const VIRTIO_NET_HDR_SIZE_MRG: usize = 12;

const VIRTIO_DEVICE_NET: u32 = 1;

/// Default MAC address: 52:54:00:12:34:56.
pub const DEFAULT_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

// ── Backend trait ──────────────────────────────────────

/// Synchronous RX callback invoked directly on frame arrival for push driven
/// virtual time backends.
pub type SyncRxHandler = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// Pluggable network I/O backend.
pub trait NetBackend: Send + Sync {
    fn fd(&self) -> RawFd;
    fn read_packet(&self, buf: &mut [u8]) -> std::io::Result<usize>;
    fn write_packet(&self, buf: &[u8]) -> std::io::Result<usize>;

    /// Install or clear a synchronous RX handler invoked directly when a
    /// timed virtual delivery arrives.
    ///
    /// Returning `true` indicates all incoming frames will be delivered
    /// synchronously through `handler` and no background RX polling thread is
    /// required.
    fn set_sync_rx_handler(&self, _handler: Option<SyncRxHandler>) -> bool {
        false
    }
}

// ── TAP backend ────────────────────────────────────────
//
// The TAP backend depends on Linux-specific APIs
// (/dev/net/tun plus the TUNSETIFF ioctl), so it is only
// compiled on Linux. Other hosts must reject `-netdev tap`
// with a clear error before reaching this code.

/// Linux TAP device backend.
#[cfg(target_os = "linux")]
pub struct TapBackend {
    dev: machina_os::tap::TapDevice,
}

#[cfg(target_os = "linux")]
impl TapBackend {
    /// Open (or create) a TAP device with `ifname`.
    pub fn new(ifname: &str) -> std::io::Result<Self> {
        Ok(Self {
            dev: machina_os::tap::TapDevice::open(ifname)?,
        })
    }
}

#[cfg(target_os = "linux")]
impl NetBackend for TapBackend {
    fn fd(&self) -> RawFd {
        self.dev.raw_fd()
    }

    fn read_packet(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.dev.read(buf)
    }

    fn write_packet(&self, buf: &[u8]) -> std::io::Result<usize> {
        self.dev.write(buf)
    }
}

// ── Pipe backend (for testing) ─────────────────────────

/// Loopback pipe backend for unit tests.
pub struct PipeBackend {
    pipe: machina_os::tap::PipePair,
}

impl PipeBackend {
    pub fn new() -> std::io::Result<Self> {
        Ok(Self {
            pipe: machina_os::tap::PipePair::new()?,
        })
    }

    /// Write a packet that can be received via
    /// `read_packet`.
    pub fn inject_packet(&self, data: &[u8]) -> std::io::Result<usize> {
        self.pipe.write(data)
    }
}

impl NetBackend for PipeBackend {
    fn fd(&self) -> RawFd {
        self.pipe.read_fd()
    }

    fn read_packet(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.pipe.read(buf)
    }

    fn write_packet(&self, buf: &[u8]) -> std::io::Result<usize> {
        self.pipe.write(buf)
    }
}

/// Virtual Ethernet hub backend backed by an [`EthPort`] and a Unix wake pipe.
#[cfg(unix)]
pub struct HubNetBackend {
    port: EthPort,
    rx_queue: Arc<Mutex<VecDeque<Vec<u8>>>>,
    wake_pipe: Arc<machina_os::tap::PipePair>,
    wake_armed: Arc<Mutex<bool>>,
    sync_rx: Arc<Mutex<Option<SyncRxHandler>>>,
}

#[cfg(unix)]
impl HubNetBackend {
    /// Wrap `port` in a [`NetBackend`] with synchronous timed event delivery
    /// and a wake pipe fallback for untimed host clock polling.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if creating the wake pipe fails.
    pub fn new(port: EthPort) -> std::io::Result<Self> {
        let rx_queue = Arc::new(Mutex::new(VecDeque::new()));
        let wake_pipe = Arc::new(machina_os::tap::PipePair::new()?);
        let wake_armed = Arc::new(Mutex::new(false));
        let sync_rx: Arc<Mutex<Option<SyncRxHandler>>> =
            Arc::new(Mutex::new(None));
        let hub = port.hub();
        let cb_queue = Arc::clone(&rx_queue);
        let cb_pipe = Arc::clone(&wake_pipe);
        let cb_armed = Arc::clone(&wake_armed);
        let cb_sync = Arc::clone(&sync_rx);
        port.set_rx_callback(move |frame| {
            if hub.is_timed_delivery() {
                let handler = cb_sync
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(handler) = handler {
                    handler(&frame);
                    return;
                }
            }
            cb_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push_back(frame);
            let mut armed = cb_armed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !*armed && cb_pipe.write(&[1u8]).is_ok() {
                *armed = true;
            }
        });
        Ok(Self {
            port,
            rx_queue,
            wake_pipe,
            wake_armed,
            sync_rx,
        })
    }

    /// Return a reference to the underlying [`EthPort`].
    #[must_use]
    pub fn port(&self) -> &EthPort {
        &self.port
    }
}

#[cfg(unix)]
impl NetBackend for HubNetBackend {
    fn fd(&self) -> RawFd {
        self.wake_pipe.read_fd()
    }

    fn read_packet(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        let (frame, empty) = {
            let mut q = self
                .rx_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (q.pop_front(), q.is_empty())
        };
        {
            let mut armed = self
                .wake_armed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *armed && empty {
                let mut byte = [0u8; 1];
                let _ = self.wake_pipe.read(&mut byte);
                *armed = false;
                // Rearm if a frame arrived concurrently before draining.
                let has_more = !self
                    .rx_queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty();
                if has_more && self.wake_pipe.write(&[1u8]).is_ok() {
                    *armed = true;
                }
            }
        }
        let Some(frame) = frame else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "no frame queued on hub port",
            ));
        };
        let n = frame.len().min(buf.len());
        buf[..n].copy_from_slice(&frame[..n]);
        Ok(n)
    }

    fn write_packet(&self, buf: &[u8]) -> std::io::Result<usize> {
        self.port.send_frame(buf);
        Ok(buf.len())
    }

    fn set_sync_rx_handler(&self, handler: Option<SyncRxHandler>) -> bool {
        let enabled = handler.is_some();
        *self
            .sync_rx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = handler;
        enabled && self.port.is_timed_delivery()
    }
}

// ── MAC address parser ─────────────────────────────────

/// Parse a MAC address in "XX:XX:XX:XX:XX:XX" format.
pub fn parse_mac(s: &str) -> Result<[u8; 6], String> {
    if s.is_empty() {
        return Err("empty MAC string".into());
    }
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 6 {
        return Err(format!("expected 6 octets, got {}", parts.len()));
    }
    let mut mac = [0u8; 6];
    for (i, part) in parts.iter().enumerate() {
        mac[i] = u8::from_str_radix(part, 16)
            .map_err(|e| format!("bad octet '{}': {}", part, e))?;
    }
    Ok(mac)
}

// ── VirtIO net device ──────────────────────────────────

/// VirtIO network device.
pub struct VirtioNet {
    pub backend: Arc<dyn NetBackend>,
    pub mac: [u8; 6],
    pub features: u64,
    pub acked_features: u64,
    stop_flag: Arc<AtomicBool>,
    rx_handle: Option<std::thread::JoinHandle<()>>,
    mmio_state: Option<Weak<Mutex<VirtioMmioState>>>,
}

impl VirtioNet {
    pub fn new(backend: Arc<dyn NetBackend>, mac: [u8; 6]) -> Self {
        Self {
            backend,
            mac,
            features: VIRTIO_F_VERSION_1
                | VIRTIO_NET_F_MAC
                | VIRTIO_NET_F_STATUS
                | VIRTIO_NET_F_MRG_RXBUF,
            acked_features: 0,
            stop_flag: Arc::new(AtomicBool::new(false)),
            rx_handle: None,
            mmio_state: None,
        }
    }

    pub fn new_default(backend: Arc<dyn NetBackend>) -> Self {
        Self::new(backend, DEFAULT_MAC)
    }

    /// Virtio-net header size based on negotiated
    /// features.
    pub fn hdr_size(&self) -> usize {
        if self.acked_features & VIRTIO_NET_F_MRG_RXBUF != 0 {
            VIRTIO_NET_HDR_SIZE_MRG
        } else {
            VIRTIO_NET_HDR_SIZE_BASE
        }
    }
}

impl VirtioDevice for VirtioNet {
    fn device_id(&self) -> u32 {
        VIRTIO_DEVICE_NET
    }

    fn features(&self) -> u64 {
        self.features
    }

    fn ack_features(&mut self, features: u64) {
        self.acked_features = features;
    }

    fn num_queues(&self) -> usize {
        2 // 0 = RX, 1 = TX
    }

    fn config_read(&self, offset: u64, size: u32) -> u64 {
        // Config space layout:
        //   0-5   : mac[6]
        //   6-7   : status (u16, 1 = link up)
        //   8-9   : max_virtqueue_pairs (u16, 1) if MQ is advertised
        let mut buf = [0u8; 10];
        buf[..6].copy_from_slice(&self.mac);
        buf[6..8].copy_from_slice(&1u16.to_le_bytes());
        buf[8..10].copy_from_slice(&1u16.to_le_bytes());

        let config_size = if self.features & VIRTIO_NET_F_MQ != 0 {
            10
        } else {
            8
        };
        read_sub(&buf[..config_size], offset as usize, size)
    }

    fn reset(&mut self) {
        let weak = self.mmio_state.take();
        self.stop_rx_worker();
        self.acked_features = 0;
        self.stop_flag = Arc::new(AtomicBool::new(false));
        if let Some(w) = weak {
            if let Some(arc) = w.upgrade() {
                self.start_rx_worker(arc);
            }
        }
    }

    fn start_io(&mut self, mmio: Arc<Mutex<VirtioMmioState>>) {
        self.start_rx_worker(mmio);
    }

    fn handle_queue_space(
        &mut self,
        idx: u32,
        queue: &mut VirtQueue,
        space: &AddressSpace,
    ) -> u32 {
        match idx {
            0 => 0,
            1 => self.tx_process_space(queue, space),
            _ => 0,
        }
    }
}

impl VirtioNet {
    fn tx_process_space(
        &mut self,
        queue: &mut VirtQueue,
        space: &AddressSpace,
    ) -> u32 {
        const MAX_NET_FRAME_BYTES: usize = 65536 + VIRTIO_NET_HDR_SIZE_MRG;
        const CHUNK: usize = 4096;
        let Some(avail_idx) = queue.read_avail_idx_space(space) else {
            return 0;
        };
        let mut processed = 0u32;
        let Some(mut used_idx) = queue.read_used_idx_space(space) else {
            return 0;
        };
        let hdr_size = self.hdr_size();
        let mut chunk = [0u8; CHUNK];
        while queue.last_avail_idx != avail_idx {
            let Some(desc_head) =
                queue.read_avail_ring_space(queue.last_avail_idx, space)
            else {
                break;
            };
            let Some(chain) = queue.walk_chain_space(desc_head, space) else {
                break;
            };
            let mut pkt = Vec::new();
            let mut ok = true;
            for desc in &chain {
                let len = desc.len as usize;
                if pkt
                    .len()
                    .checked_add(len)
                    .is_none_or(|t| t > MAX_NET_FRAME_BYTES)
                {
                    ok = false;
                    break;
                }
                let mut copied = 0usize;
                while copied < len {
                    let step = (len - copied).min(CHUNK);
                    let Some(addr) = desc.addr.checked_add(copied as u64)
                    else {
                        ok = false;
                        break;
                    };
                    if !space.read_bytes(GPA::new(addr), &mut chunk[..step]) {
                        ok = false;
                        break;
                    }
                    pkt.extend_from_slice(&chunk[..step]);
                    copied += step;
                }
                if !ok {
                    break;
                }
            }
            if ok && pkt.len() > hdr_size {
                let _ = self.backend.write_packet(&pkt[hdr_size..]);
            }
            if !queue.write_used_space(used_idx, u32::from(desc_head), 0, space)
            {
                break;
            }
            used_idx = used_idx.wrapping_add(1);
            queue.last_avail_idx = queue.last_avail_idx.wrapping_add(1);
            processed += 1;
        }
        if processed > 0 {
            let _ = queue.write_used_idx_space(used_idx, space);
        }
        processed
    }
}

// ── RX worker lifecycle ──────────────────────────────

impl VirtioNet {
    /// Spawn the RX worker thread or register synchronous virtual time RX
    /// delivery for timed push backends.
    pub fn start_rx_worker(&mut self, mmio_state: Arc<Mutex<VirtioMmioState>>) {
        self.stop_rx_worker();
        self.mmio_state = Some(Arc::downgrade(&mmio_state));

        let weak_mmio = Arc::downgrade(&mmio_state);
        let sync_mmio = Weak::clone(&weak_mmio);
        let sync_only =
            self.backend.set_sync_rx_handler(Some(Arc::new(move |pkt| {
                inject_rx_packet(&sync_mmio, pkt);
            })));
        if sync_only {
            return;
        }

        self.stop_flag.store(false, Ordering::SeqCst);
        let stop = Arc::clone(&self.stop_flag);
        let backend = Arc::clone(&self.backend);

        let handle = std::thread::Builder::new()
            .name("virtio-net-rx".into())
            .spawn(move || {
                rx_worker_loop(&stop, &*backend, weak_mmio);
            })
            .expect("failed to spawn rx thread");

        self.rx_handle = Some(handle);
    }

    /// Signal the RX worker to stop and join it.
    fn stop_rx_worker(&mut self) {
        self.backend.set_sync_rx_handler(None);
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(handle) = self.rx_handle.take() {
            let _ = handle.join();
        }
    }
}

fn inject_rx_packet(mmio_weak: &Weak<Mutex<VirtioMmioState>>, packet: &[u8]) {
    let Some(mmio_arc) = mmio_weak.upgrade() else {
        return;
    };
    let mut state = mmio_arc
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    deliver_rx_locked(&mut state, packet);
}

fn deliver_rx_locked(state: &mut VirtioMmioState, packet: &[u8]) {
    if !state.is_driver_ok() {
        return;
    }
    let Some(space) = state.dma_space() else {
        return;
    };
    let feats = state.negotiated_features();
    let hdr_size = if feats & VIRTIO_NET_F_MRG_RXBUF != 0 {
        VIRTIO_NET_HDR_SIZE_MRG
    } else {
        VIRTIO_NET_HDR_SIZE_BASE
    };
    let queue = match state.queue_mut(0) {
        Some(q) if q.ready && q.num > 0 => q,
        _ => return,
    };
    let total_len = hdr_size + packet.len();
    let used = fill_rx_queue_space(hdr_size, queue, &space, packet, total_len);
    state.inject_rx(0, used);
}

/// RX worker loop: poll backend fd, read packets, and
/// inject into the RX virtqueue via the MMIO state.
fn rx_worker_loop(
    stop: &AtomicBool,
    backend: &dyn NetBackend,
    mmio_weak: Weak<Mutex<VirtioMmioState>>,
) {
    let mut buf = vec![0u8; 65535];

    'outer: while !stop.load(Ordering::SeqCst) {
        if !matches!(
            machina_os::tap::poll_readable(backend.fd(), 100),
            Ok(true)
        ) {
            continue;
        }

        // Read the packet while NOT holding the lock.
        let n = match backend.read_packet(&mut buf) {
            Ok(0) | Err(_) => continue,
            Ok(n) => n,
        };
        let packet = &buf[..n];

        // Upgrade weak ref; if MMIO was dropped, exit.
        let mmio_arc = match mmio_weak.upgrade() {
            Some(a) => a,
            None => break,
        };
        // Retry the lock briefly so transient MMIO
        // contention does not drop the frame.
        let mut state = loop {
            match mmio_arc.try_lock() {
                Ok(s) => break s,
                Err(_) => {
                    if stop.load(Ordering::SeqCst) {
                        break match mmio_arc.try_lock() {
                            Ok(s) => s,
                            Err(_) => continue 'outer,
                        };
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        };
        deliver_rx_locked(&mut state, packet);
    }
}

impl Drop for VirtioNet {
    fn drop(&mut self) {
        self.stop_rx_worker();
    }
}

// ── RX path (host-initiated) ──────────────────────────

/// Fill the RX virtqueue with a received packet via the guest [`AddressSpace`].
pub fn fill_rx_queue(
    net: &VirtioNet,
    queue: &mut VirtQueue,
    space: &AddressSpace,
    packet: &[u8],
) -> u32 {
    let hdr_size = net.hdr_size();
    let total_len = hdr_size + packet.len();
    fill_rx_queue_space(hdr_size, queue, space, packet, total_len)
}

/// Inner RX fill logic backed by a multi-range guest [`AddressSpace`].
fn fill_rx_queue_space(
    hdr_size: usize,
    queue: &mut VirtQueue,
    space: &AddressSpace,
    packet: &[u8],
    total_len: usize,
) -> u32 {
    let Some(avail_idx) = queue.read_avail_idx_space(space) else {
        return 0;
    };
    if queue.last_avail_idx == avail_idx {
        return 0;
    }
    let Some(mut used_idx) = queue.read_used_idx_space(space) else {
        return 0;
    };

    let mut frame = vec![0u8; total_len];
    if hdr_size == VIRTIO_NET_HDR_SIZE_MRG {
        frame[10..12].copy_from_slice(&1u16.to_le_bytes());
    }
    frame[hdr_size..].copy_from_slice(packet);

    let Some(desc_head) =
        queue.read_avail_ring_space(queue.last_avail_idx, space)
    else {
        return 0;
    };
    let Some(chain) = queue.walk_chain_space(desc_head, space) else {
        return 0;
    };

    let mut remaining = &frame[..];
    for desc in &chain {
        if remaining.is_empty() {
            break;
        }
        if desc.flags & VRING_DESC_F_WRITE == 0 {
            continue;
        }
        let copy_len = remaining.len().min(desc.len as usize);
        if space.write_bytes(GPA::new(desc.addr), &remaining[..copy_len]) {
            remaining = &remaining[copy_len..];
        }
    }

    let written = if !remaining.is_empty() {
        0u32
    } else {
        total_len as u32
    };
    if !queue.write_used_space(used_idx, u32::from(desc_head), written, space) {
        return 0;
    }
    used_idx = used_idx.wrapping_add(1);
    queue.last_avail_idx = queue.last_avail_idx.wrapping_add(1);
    let _ = queue.write_used_idx_space(used_idx, space);
    1
}

// ── Helpers ────────────────────────────────────────────

fn read_sub(bytes: &[u8], off: usize, size: u32) -> u64 {
    match size {
        1 => bytes.get(off).copied().unwrap_or(0) as u64,
        2 => {
            let b = [
                bytes.get(off).copied().unwrap_or(0),
                bytes.get(off + 1).copied().unwrap_or(0),
            ];
            u16::from_le_bytes(b) as u64
        }
        4 => {
            let mut b = [0u8; 4];
            for (i, item) in b.iter_mut().enumerate() {
                *item = bytes.get(off + i).copied().unwrap_or(0);
            }
            u32::from_le_bytes(b) as u64
        }
        8 => {
            let mut b = [0u8; 8];
            for (i, item) in b.iter_mut().enumerate() {
                *item = bytes.get(off + i).copied().unwrap_or(0);
            }
            u64::from_le_bytes(b)
        }
        _ => 0,
    }
}
