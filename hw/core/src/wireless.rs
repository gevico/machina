//! Virtual wireless radio mediums and wire protocol helpers for Bluetooth
//! (HCI H4 + virtual BLE/BR-EDR medium) and WiFi (802.11 virtual medium).
//!
//! Both mediums follow the unified [`ClockSource`] facade so wireless
//! controller models over UART, USB, SDIO, or PCIe can exchange packets
//! deterministically without touching `VirtualClock` or `EventQueue`.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};

use crate::clock::ClockSource;
use crate::interconnect::LinkFaultConfig;

// ── Bluetooth HCI H4 & Virtual Radio Medium ─────────────────────────────

/// 6-byte Bluetooth device address (`BD_ADDR`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BtAddress(pub [u8; 6]);

impl BtAddress {
    /// Parse `AA:BB:CC:DD:EE:FF` into a [`BtAddress`].
    ///
    /// # Errors
    ///
    /// Returns an error string when the address format is invalid.
    pub fn parse(s: &str) -> Result<Self, String> {
        crate::net::parse_mac(s).map(Self)
    }
}

impl fmt::Display for BtAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = self.0;
        write!(
            f,
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            b[0], b[1], b[2], b[3], b[4], b[5]
        )
    }
}

/// Bluetooth Core Specification HCI UART (H4) packet indicator byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum HciPacketType {
    Command = 0x01,
    AclData = 0x02,
    ScoData = 0x03,
    Event = 0x04,
    IsoData = 0x05,
}

impl HciPacketType {
    #[must_use]
    pub const fn from_byte(b: u8) -> Option<Self> {
        match b {
            0x01 => Some(Self::Command),
            0x02 => Some(Self::AclData),
            0x03 => Some(Self::ScoData),
            0x04 => Some(Self::Event),
            0x05 => Some(Self::IsoData),
            _ => None,
        }
    }
}

/// One framed Bluetooth HCI packet (Command, ACL, SCO, Event, or ISO).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HciPacket {
    pub kind: HciPacketType,
    pub payload: Vec<u8>,
}

impl HciPacket {
    /// Encode this packet with its 1-byte H4 packet indicator prefix.
    #[must_use]
    pub fn encode_h4(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + self.payload.len());
        out.push(self.kind as u8);
        out.extend_from_slice(&self.payload);
        out
    }

    /// Decode one complete H4 framed packet from the front of `buf`.
    ///
    /// Returns `Some((packet, bytes_consumed))` when a complete packet is
    /// present, or `None` if more bytes are needed or the indicator is invalid.
    #[must_use]
    pub fn decode_h4(buf: &[u8]) -> Option<(Self, usize)> {
        let kind = HciPacketType::from_byte(*buf.first()?)?;
        let body = &buf[1..];
        let total_payload = match kind {
            HciPacketType::Command | HciPacketType::ScoData => {
                if body.len() < 3 {
                    return None;
                }
                3 + usize::from(body[2])
            }
            HciPacketType::AclData => {
                if body.len() < 4 {
                    return None;
                }
                4 + usize::from(u16::from_le_bytes([body[2], body[3]]))
            }
            HciPacketType::Event => {
                if body.len() < 2 {
                    return None;
                }
                2 + usize::from(body[1])
            }
            HciPacketType::IsoData => {
                if body.len() < 4 {
                    return None;
                }
                let raw_len = u16::from_le_bytes([body[2], body[3]]) & 0x3FFF;
                4 + usize::from(raw_len)
            }
        };
        if body.len() < total_payload {
            return None;
        }
        Some((
            Self {
                kind,
                payload: body[..total_payload].to_vec(),
            },
            1 + total_payload,
        ))
    }
}

/// Over the air Bluetooth frame exchanged between [`BtRadioPort`] instances.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtAirFrame {
    pub src: BtAddress,
    /// `None` for broadcast advertising packets; `Some(addr)` for directed
    /// ACL/control packets.
    pub dst: Option<BtAddress>,
    pub rssi_dbm: i8,
    pub payload: Vec<u8>,
}

type BtRxCallback = Arc<dyn Fn(BtAirFrame) + Send + Sync>;

struct BtPortInner {
    id: usize,
    name: String,
    addr: BtAddress,
    fault: LinkFaultConfig,
    rx_queue: VecDeque<BtAirFrame>,
    rx_cb: Option<BtRxCallback>,
}

/// Deterministic virtual Bluetooth radio medium connecting multiple
/// controller models (UART H4, USB BT, SDIO BT).
pub struct VirtualBtMedium {
    ports: RwLock<Vec<Arc<Mutex<BtPortInner>>>>,
    clock: RwLock<Option<(ClockSource, u64)>>,
}

impl VirtualBtMedium {
    /// Create an empty virtual Bluetooth medium.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            ports: RwLock::new(Vec::new()),
            clock: RwLock::new(None),
        })
    }

    /// Attach a [`ClockSource`] and propagation `latency_ns` so air frames
    /// are delivered deterministically via the unified clock facade.
    pub fn set_timed_delivery(&self, clock: ClockSource, latency_ns: u64) {
        *self.clock.write().unwrap() = Some((clock, latency_ns));
    }

    /// Register a new Bluetooth controller port on this medium.
    #[must_use]
    pub fn add_port(
        self: &Arc<Self>,
        name: impl Into<String>,
        addr: BtAddress,
    ) -> BtRadioPort {
        let mut ports = self.ports.write().unwrap();
        let id = ports.len();
        let inner = Arc::new(Mutex::new(BtPortInner {
            id,
            name: name.into(),
            addr,
            fault: LinkFaultConfig::default(),
            rx_queue: VecDeque::new(),
            rx_cb: None,
        }));
        ports.push(Arc::clone(&inner));
        BtRadioPort {
            medium: Arc::clone(self),
            inner,
        }
    }

    fn deliver_from(&self, src_id: usize, frame: BtAirFrame) {
        let recipients: Vec<Arc<Mutex<BtPortInner>>> = {
            let ports = self.ports.read().unwrap();
            ports
                .iter()
                .filter(|p| {
                    let g = p.lock().unwrap();
                    g.id != src_id
                        && frame.dst.is_none_or(|target| target == g.addr)
                })
                .cloned()
                .collect()
        };
        let timed = self.clock.read().unwrap().clone();
        for dst in recipients {
            let frame_clone = frame.clone();
            if let Some((clk, latency_ns)) = timed.as_ref() {
                let dst_cb = Arc::clone(&dst);
                let _ = clk.schedule_after_ns(*latency_ns, move || {
                    deliver_bt_to_port(&dst_cb, frame_clone);
                });
            } else {
                deliver_bt_to_port(&dst, frame_clone);
            }
        }
    }
}

fn deliver_bt_to_port(port: &Arc<Mutex<BtPortInner>>, frame: BtAirFrame) {
    let cb = {
        let mut g = port.lock().unwrap();
        if let Some(cb) = g.rx_cb.clone() {
            Some(cb)
        } else {
            g.rx_queue.push_back(frame.clone());
            None
        }
    };
    if let Some(cb) = cb {
        cb(frame);
    }
}

/// Endpoint handle connecting one Bluetooth controller model to a
/// [`VirtualBtMedium`].
#[derive(Clone)]
pub struct BtRadioPort {
    medium: Arc<VirtualBtMedium>,
    inner: Arc<Mutex<BtPortInner>>,
}

impl BtRadioPort {
    /// Return this port's human readable name.
    #[must_use]
    pub fn name(&self) -> String {
        self.inner.lock().unwrap().name.clone()
    }

    /// Return this port's `BD_ADDR`.
    #[must_use]
    pub fn address(&self) -> BtAddress {
        self.inner.lock().unwrap().addr
    }

    /// Configure deterministic drop/loss injection on transmitted frames.
    pub fn set_fault(&self, fault: LinkFaultConfig) {
        self.inner.lock().unwrap().fault = fault;
    }

    /// Install a push callback invoked whenever an air frame arrives.
    pub fn set_rx_callback<F>(&self, cb: F)
    where
        F: Fn(BtAirFrame) + Send + Sync + 'static,
    {
        self.inner.lock().unwrap().rx_cb = Some(Arc::new(cb));
    }

    /// Transmit an over the air Bluetooth frame to peers on the medium.
    pub fn send_frame(&self, mut frame: BtAirFrame) {
        let (src_id, drop_frame, corrupt_xor) = {
            let mut g = self.inner.lock().unwrap();
            let drop_it = if g.fault.disconnected {
                true
            } else if g.fault.drop_next > 0 {
                g.fault.drop_next -= 1;
                true
            } else {
                false
            };
            (g.id, drop_it, g.fault.corrupt_xor)
        };
        if drop_frame {
            return;
        }
        if corrupt_xor != 0 {
            if let Some(first) = frame.payload.first_mut() {
                *first ^= corrupt_xor;
            }
        }
        self.medium.deliver_from(src_id, frame);
    }

    /// Pop the next queued incoming air frame when no push callback is set.
    #[must_use]
    pub fn recv_frame(&self) -> Option<BtAirFrame> {
        self.inner.lock().unwrap().rx_queue.pop_front()
    }
}

// ── WiFi (802.11) Virtual Radio Medium ──────────────────────────────────

/// 802.11 wireless channel descriptor (channel number and center frequency).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WifiChannel {
    pub channel: u16,
    pub freq_mhz: u32,
}

impl WifiChannel {
    /// Construct a standard 2.4 GHz channel (`1..=14`).
    #[must_use]
    pub const fn band_2g(channel: u16) -> Option<Self> {
        let freq_mhz = match channel {
            1..=13 => 2407 + (channel as u32) * 5,
            14 => 2484,
            _ => return None,
        };
        Some(Self { channel, freq_mhz })
    }

    /// Construct a standard 5 GHz channel (`36..=177`).
    #[must_use]
    pub const fn band_5g(channel: u16) -> Option<Self> {
        if channel < 36 || channel > 177 {
            return None;
        }
        Some(Self {
            channel,
            freq_mhz: 5000 + (channel as u32) * 5,
        })
    }
}

/// One raw 802.11 wireless frame carried across [`VirtualWifiMedium`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiFrame {
    pub src_mac: [u8; 6],
    pub channel: WifiChannel,
    pub rssi_dbm: i8,
    pub payload: Vec<u8>,
}

type WifiRxCallback = Arc<dyn Fn(WifiFrame) + Send + Sync>;

struct WifiPortInner {
    id: usize,
    name: String,
    mac: [u8; 6],
    channel: WifiChannel,
    fault: LinkFaultConfig,
    rx_queue: VecDeque<WifiFrame>,
    rx_cb: Option<WifiRxCallback>,
}

/// Deterministic virtual 802.11 wireless medium connecting WiFi controller
/// models (PCIe, SDIO, or USB SoftMAC/FullMAC) with per channel isolation.
pub struct VirtualWifiMedium {
    ports: RwLock<Vec<Arc<Mutex<WifiPortInner>>>>,
    clock: RwLock<Option<(ClockSource, u64)>>,
}

impl VirtualWifiMedium {
    /// Create an empty virtual 802.11 medium.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            ports: RwLock::new(Vec::new()),
            clock: RwLock::new(None),
        })
    }

    /// Attach a [`ClockSource`] and propagation `latency_ns` for deterministic
    /// virtual time delivery.
    pub fn set_timed_delivery(&self, clock: ClockSource, latency_ns: u64) {
        *self.clock.write().unwrap() = Some((clock, latency_ns));
    }

    /// Register a WiFi station or access point port tuned to `initial_channel`.
    #[must_use]
    pub fn add_port(
        self: &Arc<Self>,
        name: impl Into<String>,
        mac: [u8; 6],
        initial_channel: WifiChannel,
    ) -> WifiRadioPort {
        let mut ports = self.ports.write().unwrap();
        let id = ports.len();
        let inner = Arc::new(Mutex::new(WifiPortInner {
            id,
            name: name.into(),
            mac,
            channel: initial_channel,
            fault: LinkFaultConfig::default(),
            rx_queue: VecDeque::new(),
            rx_cb: None,
        }));
        ports.push(Arc::clone(&inner));
        WifiRadioPort {
            medium: Arc::clone(self),
            inner,
        }
    }

    fn deliver_from(&self, src_id: usize, frame: WifiFrame) {
        let recipients: Vec<Arc<Mutex<WifiPortInner>>> = {
            let ports = self.ports.read().unwrap();
            ports
                .iter()
                .filter(|p| {
                    let g = p.lock().unwrap();
                    g.id != src_id && g.channel == frame.channel
                })
                .cloned()
                .collect()
        };
        let timed = self.clock.read().unwrap().clone();
        for dst in recipients {
            let frame_clone = frame.clone();
            if let Some((clk, latency_ns)) = timed.as_ref() {
                let dst_cb = Arc::clone(&dst);
                let _ = clk.schedule_after_ns(*latency_ns, move || {
                    deliver_wifi_to_port(&dst_cb, frame_clone);
                });
            } else {
                deliver_wifi_to_port(&dst, frame_clone);
            }
        }
    }
}

fn deliver_wifi_to_port(port: &Arc<Mutex<WifiPortInner>>, frame: WifiFrame) {
    let cb = {
        let mut g = port.lock().unwrap();
        if let Some(cb) = g.rx_cb.clone() {
            Some(cb)
        } else {
            g.rx_queue.push_back(frame.clone());
            None
        }
    };
    if let Some(cb) = cb {
        cb(frame);
    }
}

/// Endpoint handle connecting one WiFi device model to [`VirtualWifiMedium`].
#[derive(Clone)]
pub struct WifiRadioPort {
    medium: Arc<VirtualWifiMedium>,
    inner: Arc<Mutex<WifiPortInner>>,
}

impl WifiRadioPort {
    /// Return this port's human readable name.
    #[must_use]
    pub fn name(&self) -> String {
        self.inner.lock().unwrap().name.clone()
    }

    /// Return this port's MAC address.
    #[must_use]
    pub fn mac(&self) -> [u8; 6] {
        self.inner.lock().unwrap().mac
    }

    /// Return the channel this radio is currently tuned to.
    #[must_use]
    pub fn channel(&self) -> WifiChannel {
        self.inner.lock().unwrap().channel
    }

    /// Retune this radio to `channel`.
    pub fn set_channel(&self, channel: WifiChannel) {
        self.inner.lock().unwrap().channel = channel;
    }

    /// Configure deterministic drop/loss injection on transmitted frames.
    pub fn set_fault(&self, fault: LinkFaultConfig) {
        self.inner.lock().unwrap().fault = fault;
    }

    /// Install a push callback invoked whenever an 802.11 frame arrives.
    pub fn set_rx_callback<F>(&self, cb: F)
    where
        F: Fn(WifiFrame) + Send + Sync + 'static,
    {
        self.inner.lock().unwrap().rx_cb = Some(Arc::new(cb));
    }

    /// Transmit an 802.11 frame to all peers currently tuned to `frame.channel`.
    pub fn send_frame(&self, mut frame: WifiFrame) {
        let (src_id, drop_frame, corrupt_xor) = {
            let mut g = self.inner.lock().unwrap();
            let drop_it = if g.fault.disconnected {
                true
            } else if g.fault.drop_next > 0 {
                g.fault.drop_next -= 1;
                true
            } else {
                false
            };
            (g.id, drop_it, g.fault.corrupt_xor)
        };
        if drop_frame {
            return;
        }
        if corrupt_xor != 0 {
            if let Some(first) = frame.payload.first_mut() {
                *first ^= corrupt_xor;
            }
        }
        self.medium.deliver_from(src_id, frame);
    }

    /// Pop the next queued incoming 802.11 frame when no push callback is set.
    #[must_use]
    pub fn recv_frame(&self) -> Option<WifiFrame> {
        self.inner.lock().unwrap().rx_queue.pop_front()
    }
}

// ── Bluetooth Controller Parent Base Class (`TYPE_BT_DEVICE`) ───────────

/// Standard Bluetooth Core Specification HCI command opcodes.
pub const HCI_OP_DISCONNECT: u16 = 0x0406;
pub const HCI_OP_SET_EVENT_MASK: u16 = 0x0C01;
pub const HCI_OP_RESET: u16 = 0x0C03;
pub const HCI_OP_READ_LOCAL_VERSION: u16 = 0x1001;
pub const HCI_OP_READ_LOCAL_COMMANDS: u16 = 0x1002;
pub const HCI_OP_READ_LOCAL_FEATURES: u16 = 0x1003;
pub const HCI_OP_READ_BUFFER_SIZE: u16 = 0x1005;
pub const HCI_OP_READ_BD_ADDR: u16 = 0x1009;
pub const HCI_OP_LE_SET_EVENT_MASK: u16 = 0x2001;
pub const HCI_OP_LE_READ_BUFFER_SIZE: u16 = 0x2002;
pub const HCI_OP_LE_SET_ADV_PARAMS: u16 = 0x2006;
pub const HCI_OP_LE_SET_ADV_DATA: u16 = 0x2008;
pub const HCI_OP_LE_SET_ADV_ENABLE: u16 = 0x200A;
pub const HCI_OP_LE_SET_SCAN_PARAMS: u16 = 0x200B;
pub const HCI_OP_LE_SET_SCAN_ENABLE: u16 = 0x200C;
pub const HCI_OP_LE_CREATE_CONN: u16 = 0x200D;

/// Standard HCI event codes.
pub const HCI_EVT_DISCONN_COMPLETE: u8 = 0x05;
pub const HCI_EVT_CMD_COMPLETE: u8 = 0x0E;
pub const HCI_EVT_CMD_STATUS: u8 = 0x0F;
pub const HCI_EVT_LE_META: u8 = 0x3E;

const HCI_OGF_VENDOR: u8 = 0x3F;
const HCI_ERR_SUCCESS: u8 = 0x00;
const HCI_ERR_UNKNOWN_CMD: u8 = 0x01;

/// Vendor specific HCI extension hook implemented by concrete Bluetooth chips
/// (for example Broadcom, Intel, Realtek firmware download and vendor opcodes).
pub trait BtVendorExt: Send + Sync {
    /// Handle an HCI vendor specific command (`OGF == 0x3F`, `ocf` in
    /// `0..0x400`).
    ///
    /// Return `Some(return_params)` (starting with the HCI status byte) to
    /// emit a `Command Complete` event, or `None` to report Unknown Command.
    fn handle_vendor_command(&self, ocf: u16, params: &[u8])
        -> Option<Vec<u8>>;

    /// Reset any chip specific vendor state.
    fn reset(&self) {}
}

struct BtControllerState {
    advertising: bool,
    adv_data: Vec<u8>,
    scanning: bool,
    conn_handle: Option<u16>,
    peer_addr: Option<BtAddress>,
    events: VecDeque<HciPacket>,
    rx_acl: VecDeque<HciPacket>,
}

impl BtControllerState {
    fn new() -> Self {
        Self {
            advertising: false,
            adv_data: Vec::new(),
            scanning: false,
            conn_handle: None,
            peer_addr: None,
            events: VecDeque::new(),
            rx_acl: VecDeque::new(),
        }
    }

    fn reset(&mut self) {
        self.advertising = false;
        self.adv_data.clear();
        self.scanning = false;
        self.conn_handle = None;
        self.peer_addr = None;
        self.events.clear();
        self.rx_acl.clear();
    }
}

/// Reusable parent base class (`TYPE_BT_DEVICE`) for Bluetooth HCI controllers
/// over UART H4, USB, or SDIO.
///
/// Implements standard Bluetooth Core Spec HCI command handling, event
/// framing, and over the air BLE/ACL exchange through [`BtRadioPort`]. Vendor
/// chips supply only [`BtVendorExt`] plus their bus transport binding.
pub struct BtControllerBase {
    name: String,
    addr: BtAddress,
    manufacturer_id: u16,
    hci_version: u8,
    state: Mutex<BtControllerState>,
    port: Mutex<Option<BtRadioPort>>,
    vendor: Mutex<Option<Arc<dyn BtVendorExt>>>,
}

impl BtControllerBase {
    /// Create a Bluetooth HCI controller base with `addr` and vendor metadata.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        addr: BtAddress,
        manufacturer_id: u16,
    ) -> Self {
        Self {
            name: name.into(),
            addr,
            manufacturer_id,
            hci_version: 0x0C, // Bluetooth 5.3
            state: Mutex::new(BtControllerState::new()),
            port: Mutex::new(None),
            vendor: Mutex::new(None),
        }
    }

    /// Return the controller instance name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Return the controller's `BD_ADDR`.
    #[must_use]
    pub const fn address(&self) -> BtAddress {
        self.addr
    }

    /// Attach a [`BtRadioPort`] backed by [`VirtualBtMedium`].
    pub fn attach_port(&self, port: BtRadioPort) {
        *self.port.lock().unwrap() = Some(port);
    }

    /// Install a chip specific [`BtVendorExt`] handler for `OGF == 0x3F`.
    pub fn set_vendor_ext(&self, ext: Arc<dyn BtVendorExt>) {
        *self.vendor.lock().unwrap() = Some(ext);
    }

    /// Process one HCI packet received from the guest host (Command or ACL).
    pub fn handle_host_packet(&self, pkt: &HciPacket) {
        match pkt.kind {
            HciPacketType::Command => self.handle_hci_command(&pkt.payload),
            HciPacketType::AclData => self.handle_host_acl(&pkt.payload),
            _ => {}
        }
    }

    fn handle_hci_command(&self, payload: &[u8]) {
        if payload.len() < 3 {
            return;
        }
        let opcode = u16::from_le_bytes([payload[0], payload[1]]);
        let param_len = usize::from(payload[2]);
        let params = payload.get(3..3 + param_len).unwrap_or(&[]);
        let ogf = (opcode >> 10) as u8;
        let ocf = opcode & 0x03FF;

        if ogf == HCI_OGF_VENDOR {
            let vendor = self.vendor.lock().unwrap().clone();
            let ret = vendor
                .and_then(|v| v.handle_vendor_command(ocf, params))
                .unwrap_or_else(|| vec![HCI_ERR_UNKNOWN_CMD]);
            self.push_cmd_complete(opcode, &ret);
            return;
        }

        match opcode {
            HCI_OP_RESET => {
                self.state.lock().unwrap().reset();
                if let Some(v) = self.vendor.lock().unwrap().clone() {
                    v.reset();
                }
                self.push_cmd_complete(opcode, &[HCI_ERR_SUCCESS]);
            }
            HCI_OP_SET_EVENT_MASK
            | HCI_OP_LE_SET_EVENT_MASK
            | HCI_OP_LE_SET_ADV_PARAMS
            | HCI_OP_LE_SET_SCAN_PARAMS => {
                self.push_cmd_complete(opcode, &[HCI_ERR_SUCCESS]);
            }
            HCI_OP_READ_LOCAL_VERSION => {
                let mfg = self.manufacturer_id.to_le_bytes();
                self.push_cmd_complete(
                    opcode,
                    &[
                        HCI_ERR_SUCCESS,
                        self.hci_version,
                        0x00,
                        0x00,
                        self.hci_version,
                        mfg[0],
                        mfg[1],
                        0x00,
                        0x00,
                    ],
                );
            }
            HCI_OP_READ_LOCAL_COMMANDS => {
                let mut ret = vec![0u8; 65];
                ret[0] = HCI_ERR_SUCCESS;
                ret[1] = 0xFF;
                self.push_cmd_complete(opcode, &ret);
            }
            HCI_OP_READ_LOCAL_FEATURES => {
                // LE Supported (Controller) bit set in byte 4.
                self.push_cmd_complete(
                    opcode,
                    &[HCI_ERR_SUCCESS, 0, 0, 0, 0, 0x40, 0, 0, 0],
                );
            }
            HCI_OP_READ_BUFFER_SIZE => {
                self.push_cmd_complete(
                    opcode,
                    &[
                        HCI_ERR_SUCCESS,
                        0xFB,
                        0x00,
                        0x40,
                        0x08,
                        0x00,
                        0x04,
                        0x00,
                    ],
                );
            }
            HCI_OP_READ_BD_ADDR => {
                let mut ret = vec![HCI_ERR_SUCCESS];
                ret.extend_from_slice(&self.addr.0);
                self.push_cmd_complete(opcode, &ret);
            }
            HCI_OP_LE_READ_BUFFER_SIZE => {
                self.push_cmd_complete(
                    opcode,
                    &[HCI_ERR_SUCCESS, 0xFB, 0x00, 0x08],
                );
            }
            HCI_OP_LE_SET_ADV_DATA => {
                let len =
                    usize::from(params.first().copied().unwrap_or(0)).min(31);
                let data = params.get(1..1 + len).unwrap_or(&[]).to_vec();
                self.state.lock().unwrap().adv_data = data;
                self.push_cmd_complete(opcode, &[HCI_ERR_SUCCESS]);
            }
            HCI_OP_LE_SET_ADV_ENABLE => {
                let enable = params.first().copied().unwrap_or(0) != 0;
                let adv_data = {
                    let mut st = self.state.lock().unwrap();
                    st.advertising = enable;
                    st.adv_data.clone()
                };
                self.push_cmd_complete(opcode, &[HCI_ERR_SUCCESS]);
                if enable {
                    if let Some(port) = self.port.lock().unwrap().clone() {
                        port.send_frame(BtAirFrame {
                            src: self.addr,
                            dst: None,
                            rssi_dbm: -45,
                            payload: adv_data,
                        });
                    }
                }
            }
            HCI_OP_LE_SET_SCAN_ENABLE => {
                let enable = params.first().copied().unwrap_or(0) != 0;
                self.state.lock().unwrap().scanning = enable;
                self.push_cmd_complete(opcode, &[HCI_ERR_SUCCESS]);
            }
            HCI_OP_LE_CREATE_CONN => {
                if params.len() >= 12 {
                    let mut peer = [0u8; 6];
                    peer.copy_from_slice(&params[6..12]);
                    let handle = 0x0040u16;
                    {
                        let mut st = self.state.lock().unwrap();
                        st.conn_handle = Some(handle);
                        st.peer_addr = Some(BtAddress(peer));
                    }
                    self.push_cmd_status(HCI_ERR_SUCCESS, opcode);
                    // LE Connection Complete meta event (subevent 0x01).
                    let h = handle.to_le_bytes();
                    let mut ev =
                        vec![0x01, HCI_ERR_SUCCESS, h[0], h[1], 0x00, 0x00];
                    ev.extend_from_slice(&peer);
                    ev.extend_from_slice(&[
                        0x18, 0x00, 0x00, 0x00, 0x2A, 0x00, 0x00,
                    ]);
                    self.push_event(HCI_EVT_LE_META, &ev);
                } else {
                    self.push_cmd_status(0x12, opcode);
                }
            }
            HCI_OP_DISCONNECT => {
                let handle = if params.len() >= 2 {
                    u16::from_le_bytes([params[0], params[1]])
                } else {
                    0
                };
                {
                    let mut st = self.state.lock().unwrap();
                    st.conn_handle = None;
                    st.peer_addr = None;
                }
                self.push_cmd_status(HCI_ERR_SUCCESS, opcode);
                let h = handle.to_le_bytes();
                self.push_event(
                    HCI_EVT_DISCONN_COMPLETE,
                    &[HCI_ERR_SUCCESS, h[0], h[1], 0x16],
                );
            }
            _ => {
                self.push_cmd_complete(opcode, &[HCI_ERR_UNKNOWN_CMD]);
            }
        }
    }

    fn handle_host_acl(&self, payload: &[u8]) {
        let peer = self.state.lock().unwrap().peer_addr;
        if let Some(port) = self.port.lock().unwrap().clone() {
            port.send_frame(BtAirFrame {
                src: self.addr,
                dst: peer,
                rssi_dbm: -40,
                payload: payload.to_vec(),
            });
        }
    }

    /// Drain incoming air frames from [`BtRadioPort`] into HCI LE Advertising
    /// Report events or incoming ACL data packets.
    pub fn poll_air(&self) {
        let Some(port) = self.port.lock().unwrap().clone() else {
            return;
        };
        while let Some(frame) = port.recv_frame() {
            if frame.dst.is_none() {
                let scanning = self.state.lock().unwrap().scanning;
                if scanning {
                    // LE Advertising Report (subevent 0x02, num_reports = 1).
                    let mut ev = vec![0x02, 0x01, 0x00, 0x00];
                    ev.extend_from_slice(&frame.src.0);
                    let len = frame.payload.len().min(31);
                    ev.push(len as u8);
                    ev.extend_from_slice(&frame.payload[..len]);
                    ev.push(frame.rssi_dbm as u8);
                    self.push_event(HCI_EVT_LE_META, &ev);
                }
            } else {
                self.state.lock().unwrap().rx_acl.push_back(HciPacket {
                    kind: HciPacketType::AclData,
                    payload: frame.payload,
                });
            }
        }
    }

    /// Pop the next queued HCI Event packet for delivery to the guest.
    #[must_use]
    pub fn pop_event(&self) -> Option<HciPacket> {
        self.state.lock().unwrap().events.pop_front()
    }

    /// Pop the next queued incoming ACL data packet.
    #[must_use]
    pub fn pop_acl(&self) -> Option<HciPacket> {
        self.state.lock().unwrap().rx_acl.pop_front()
    }

    /// Pop the next HCI packet (preferring events, then ACL) for serial H4
    /// delivery.
    #[must_use]
    pub fn pop_h4_packet(&self) -> Option<HciPacket> {
        self.pop_event().or_else(|| self.pop_acl())
    }

    fn push_cmd_complete(&self, opcode: u16, ret_params: &[u8]) {
        let op = opcode.to_le_bytes();
        let mut body = Vec::with_capacity(3 + ret_params.len());
        body.push(1); // Num_HCI_Command_Packets
        body.push(op[0]);
        body.push(op[1]);
        body.extend_from_slice(ret_params);
        self.push_event(HCI_EVT_CMD_COMPLETE, &body);
    }

    fn push_cmd_status(&self, status: u8, opcode: u16) {
        let op = opcode.to_le_bytes();
        self.push_event(HCI_EVT_CMD_STATUS, &[status, 1, op[0], op[1]]);
    }

    fn push_event(&self, event_code: u8, params: &[u8]) {
        let mut payload = Vec::with_capacity(2 + params.len());
        payload.push(event_code);
        payload.push(params.len() as u8);
        payload.extend_from_slice(params);
        self.state.lock().unwrap().events.push_back(HciPacket {
            kind: HciPacketType::Event,
            payload,
        });
    }

    /// Reset controller and vendor extension state.
    pub fn reset(&self) {
        self.state.lock().unwrap().reset();
        if let Some(v) = self.vendor.lock().unwrap().clone() {
            v.reset();
        }
    }
}

// ── WiFi (802.11) Controller Parent Base Class (`TYPE_WIFI_DEVICE`) ─────

/// 802.11 station/AP connection lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WifiLinkState {
    Idle,
    Scanning,
    Authenticated,
    Associated,
}

/// Vendor specific WiFi firmware/register extension hook implemented by
/// concrete WiFi chips (for example `iwlwifi`, `ath10k`, `brcmfmac`, `mt76`).
pub trait WifiVendorExt: Send + Sync {
    /// Handle a chip specific firmware or management command.
    ///
    /// # Errors
    ///
    /// Returns a chip specific status code when the command is rejected.
    fn handle_vendor_cmd(
        &self,
        cmd_id: u32,
        payload: &[u8],
    ) -> Result<Vec<u8>, u32>;

    /// Reset vendor specific firmware/mailbox state.
    fn reset(&self) {}
}

struct WifiControllerState {
    mac: [u8; 6],
    channel: WifiChannel,
    link_state: WifiLinkState,
    bssid: Option<[u8; 6]>,
    ssid: Option<String>,
    rx_frames: VecDeque<WifiFrame>,
    scan_results: Vec<WifiFrame>,
}

/// Reusable parent base class (`TYPE_WIFI_DEVICE`) for 802.11 WiFi controllers
/// over PCIe, SDIO, or USB.
///
/// Subclass WiFi chips embed `WifiControllerBase` to inherit channel tuning,
/// scan/association state, 802.11 frame queues over [`WifiRadioPort`], and a
/// [`WifiVendorExt`] command hook, implementing only chip specific registers,
/// DMA rings, and vendor firmware protocols.
pub struct WifiControllerBase {
    name: String,
    state: Mutex<WifiControllerState>,
    port: Mutex<Option<WifiRadioPort>>,
    vendor: Mutex<Option<Arc<dyn WifiVendorExt>>>,
}

impl WifiControllerBase {
    /// Create a WiFi controller base tuned to `initial_channel`.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        mac: [u8; 6],
        initial_channel: WifiChannel,
    ) -> Self {
        Self {
            name: name.into(),
            state: Mutex::new(WifiControllerState {
                mac,
                channel: initial_channel,
                link_state: WifiLinkState::Idle,
                bssid: None,
                ssid: None,
                rx_frames: VecDeque::new(),
                scan_results: Vec::new(),
            }),
            port: Mutex::new(None),
            vendor: Mutex::new(None),
        }
    }

    /// Return the controller instance name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Return the station/AP MAC address.
    #[must_use]
    pub fn mac(&self) -> [u8; 6] {
        self.state.lock().unwrap().mac
    }

    /// Return the active wireless channel.
    #[must_use]
    pub fn channel(&self) -> WifiChannel {
        self.state.lock().unwrap().channel
    }

    /// Return current 802.11 link state.
    #[must_use]
    pub fn link_state(&self) -> WifiLinkState {
        self.state.lock().unwrap().link_state
    }

    /// Attach a [`WifiRadioPort`] backed by [`VirtualWifiMedium`].
    pub fn attach_port(&self, port: WifiRadioPort) {
        let ch = self.state.lock().unwrap().channel;
        port.set_channel(ch);
        *self.port.lock().unwrap() = Some(port);
    }

    /// Install a chip specific [`WifiVendorExt`] handler.
    pub fn set_vendor_ext(&self, ext: Arc<dyn WifiVendorExt>) {
        *self.vendor.lock().unwrap() = Some(ext);
    }

    /// Tune both the controller state and attached [`WifiRadioPort`] to `ch`.
    pub fn set_channel(&self, ch: WifiChannel) {
        self.state.lock().unwrap().channel = ch;
        if let Some(port) = self.port.lock().unwrap().clone() {
            port.set_channel(ch);
        }
    }

    /// Transition into scanning mode and clear previous scan cache.
    pub fn start_scan(&self) {
        let mut st = self.state.lock().unwrap();
        st.link_state = WifiLinkState::Scanning;
        st.scan_results.clear();
    }

    /// Record association with `bssid` and `ssid`.
    pub fn associate(&self, bssid: [u8; 6], ssid: impl Into<String>) {
        let mut st = self.state.lock().unwrap();
        st.link_state = WifiLinkState::Associated;
        st.bssid = Some(bssid);
        st.ssid = Some(ssid.into());
    }

    /// Disassociate and return to idle state.
    pub fn disassociate(&self) {
        let mut st = self.state.lock().unwrap();
        st.link_state = WifiLinkState::Idle;
        st.bssid = None;
        st.ssid = None;
    }

    /// Transmit an 802.11 payload frame on the currently tuned channel.
    pub fn transmit_frame(&self, payload: Vec<u8>) {
        let (mac, channel) = {
            let st = self.state.lock().unwrap();
            (st.mac, st.channel)
        };
        if let Some(port) = self.port.lock().unwrap().clone() {
            port.send_frame(WifiFrame {
                src_mac: mac,
                channel,
                rssi_dbm: -40,
                payload,
            });
        }
    }

    /// Drain incoming frames from [`WifiRadioPort`] into RX and scan queues.
    pub fn poll_air(&self) {
        let Some(port) = self.port.lock().unwrap().clone() else {
            return;
        };
        while let Some(frame) = port.recv_frame() {
            let mut st = self.state.lock().unwrap();
            if st.link_state == WifiLinkState::Scanning {
                st.scan_results.push(frame.clone());
            }
            st.rx_frames.push_back(frame);
        }
    }

    /// Pop the next received 802.11 frame.
    #[must_use]
    pub fn pop_rx_frame(&self) -> Option<WifiFrame> {
        self.state.lock().unwrap().rx_frames.pop_front()
    }

    /// Return cached frames captured during the latest scan.
    #[must_use]
    pub fn scan_results(&self) -> Vec<WifiFrame> {
        self.state.lock().unwrap().scan_results.clone()
    }

    /// Dispatch a chip specific firmware/management command through
    /// [`WifiVendorExt`].
    ///
    /// # Errors
    ///
    /// Returns `Err(u32::MAX)` when no vendor extension is installed or
    /// propagates the vendor error code.
    pub fn vendor_command(
        &self,
        cmd_id: u32,
        payload: &[u8],
    ) -> Result<Vec<u8>, u32> {
        let Some(ext) = self.vendor.lock().unwrap().clone() else {
            return Err(u32::MAX);
        };
        ext.handle_vendor_cmd(cmd_id, payload)
    }

    /// Reset 802.11 radio state, queues, and vendor extension.
    pub fn reset(&self) {
        {
            let mut st = self.state.lock().unwrap();
            st.link_state = WifiLinkState::Idle;
            st.bssid = None;
            st.ssid = None;
            st.rx_frames.clear();
            st.scan_results.clear();
        }
        if let Some(ext) = self.vendor.lock().unwrap().clone() {
            ext.reset();
        }
    }
}
