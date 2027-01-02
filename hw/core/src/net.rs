//! Unified network backend abstraction shared by all Ethernet NIC models
//! (VirtIO, PCIe NICs, SoC MACs, and USB CDC Ethernet devices).

#[cfg(unix)]
use std::collections::VecDeque;
#[cfg(unix)]
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::bus::MBus;
#[cfg(unix)]
use crate::interconnect::EthPort;
use crate::typeinfo::TYPE_MDIO_BUS;

/// Default locally administered MAC address (`52:54:00:12:34:56`).
pub const DEFAULT_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

/// Synchronous RX callback invoked directly on frame arrival for push driven
/// virtual time backends.
pub type SyncRxHandler = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// Parse a MAC address in `XX:XX:XX:XX:XX:XX` format.
///
/// # Errors
///
/// Returns an error string when the input is empty, does not contain six
/// colon separated hex octets, or contains a non hexadecimal octet.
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
            .map_err(|e| format!("bad octet '{part}': {e}"))?;
    }
    Ok(mac)
}

/// Pluggable network I/O backend shared across Ethernet controller models.
#[cfg(unix)]
pub trait NetBackend: Send + Sync {
    /// Host file descriptor signalled when incoming frames are ready.
    fn fd(&self) -> RawFd;

    /// Read one incoming Ethernet frame into `buf`.
    fn read_packet(&self, buf: &mut [u8]) -> std::io::Result<usize>;

    /// Transmit one outgoing Ethernet frame from `buf`.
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

/// Linux TAP device backend backed by `/dev/net/tun`.
#[cfg(target_os = "linux")]
pub struct TapBackend {
    dev: machina_os::tap::TapDevice,
}

#[cfg(target_os = "linux")]
impl TapBackend {
    /// Open or create a Linux TAP interface named `ifname`.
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

/// Loopback pipe network backend for unit and integration testing.
#[cfg(unix)]
pub struct PipeBackend {
    pipe: machina_os::tap::PipePair,
}

#[cfg(unix)]
impl PipeBackend {
    /// Create a fresh loopback pipe pair.
    pub fn new() -> std::io::Result<Self> {
        Ok(Self {
            pipe: machina_os::tap::PipePair::new()?,
        })
    }

    /// Inject a raw Ethernet frame into the receive side of the pipe.
    pub fn inject_packet(&self, data: &[u8]) -> std::io::Result<usize> {
        self.pipe.write(data)
    }
}

#[cfg(unix)]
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

// ── IEEE 802.3 Clause 22 MDIO Bus & Generic PHY Base Class ──────────────

/// Standard IEEE 802.3 Clause 22 MDIO PHY register indices.
pub const MII_BMCR: u8 = 0x00;
pub const MII_BMSR: u8 = 0x01;
pub const MII_PHYSID1: u8 = 0x02;
pub const MII_PHYSID2: u8 = 0x03;
pub const MII_ADVERTISE: u8 = 0x04;
pub const MII_LPA: u8 = 0x05;
pub const MII_CTRL1000: u8 = 0x09;
pub const MII_STAT1000: u8 = 0x0A;
pub const MII_ESTATUS: u8 = 0x0F;

/// BMCR bits.
pub const BMCR_RESET: u16 = 1 << 15;
pub const BMCR_LOOPBACK: u16 = 1 << 14;
pub const BMCR_ANENABLE: u16 = 1 << 12;
pub const BMCR_ANRESTART: u16 = 1 << 9;
pub const BMCR_FULLDPLX: u16 = 1 << 8;
pub const BMCR_SPEED1000: u16 = 1 << 6;

/// BMSR bits.
pub const BMSR_LSTATUS: u16 = 1 << 2;
pub const BMSR_ANEGCAPABLE: u16 = 1 << 3;
pub const BMSR_ANEGCOMPLETE: u16 = 1 << 5;
pub const BMSR_ESTATEN: u16 = 1 << 8;
pub const BMSR_100FULL: u16 = 1 << 14;

/// Trait implemented by any MDIO Ethernet PHY attached to [`MdioBus`].
pub trait MdioPhy: Send + Sync {
    /// 5-bit MDIO PHY address (`0..32`).
    fn phy_addr(&self) -> u8;

    /// Read a 16-bit Clause 22 register (`0..32`).
    fn read_reg(&self, reg: u8) -> u16;

    /// Write a 16-bit Clause 22 register (`0..32`).
    fn write_reg(&self, reg: u8, val: u16);

    /// Reset the PHY registers back to power on defaults.
    fn reset(&self);
}

struct GenericPhyRegs {
    bmcr: u16,
    advertise: u16,
    ctrl1000: u16,
    link_up: bool,
}

impl GenericPhyRegs {
    fn reset(&mut self) {
        self.bmcr = BMCR_ANENABLE | BMCR_FULLDPLX | BMCR_SPEED1000;
        self.advertise = 0x01E1;
        self.ctrl1000 = 0x0300;
    }
}

/// Standard Gigabit IEEE 802.3 Clause 22 Ethernet PHY (`TYPE_PHY_DEVICE`).
pub struct GenericPhy {
    addr: u8,
    phy_id: u32,
    regs: Mutex<GenericPhyRegs>,
}

impl GenericPhy {
    /// Create a Clause 22 PHY at `addr` (`0..32`) with 32-bit OUI/model `phy_id`.
    #[must_use]
    pub fn new(addr: u8, phy_id: u32) -> Arc<Self> {
        let mut regs = GenericPhyRegs {
            bmcr: 0,
            advertise: 0,
            ctrl1000: 0,
            link_up: true,
        };
        regs.reset();
        Arc::new(Self {
            addr: addr & 0x1F,
            phy_id,
            regs: Mutex::new(regs),
        })
    }

    /// Update carrier link state reported in `BMSR.LSTATUS`.
    pub fn set_link_up(&self, up: bool) {
        self.regs.lock().unwrap().link_up = up;
    }

    /// Return current carrier link state.
    #[must_use]
    pub fn link_up(&self) -> bool {
        self.regs.lock().unwrap().link_up
    }

    /// Return `true` when PHY loopback (`BMCR_LOOPBACK`) is enabled.
    #[must_use]
    pub fn loopback(&self) -> bool {
        (self.regs.lock().unwrap().bmcr & BMCR_LOOPBACK) != 0
    }
}

impl MdioPhy for GenericPhy {
    fn phy_addr(&self) -> u8 {
        self.addr
    }

    fn read_reg(&self, reg: u8) -> u16 {
        let g = self.regs.lock().unwrap();
        match reg & 0x1F {
            MII_BMCR => g.bmcr,
            MII_BMSR => {
                let mut v = BMSR_100FULL | BMSR_ESTATEN | BMSR_ANEGCAPABLE;
                if g.link_up {
                    v |= BMSR_LSTATUS | BMSR_ANEGCOMPLETE;
                }
                v
            }
            MII_PHYSID1 => (self.phy_id >> 16) as u16,
            MII_PHYSID2 => (self.phy_id & 0xFFFF) as u16,
            MII_ADVERTISE => g.advertise,
            MII_LPA => {
                if g.link_up {
                    0x45E1
                } else {
                    0
                }
            }
            MII_CTRL1000 => g.ctrl1000,
            MII_STAT1000 => {
                if g.link_up {
                    0x3800
                } else {
                    0
                }
            }
            MII_ESTATUS => 0x3000,
            _ => 0,
        }
    }

    fn write_reg(&self, reg: u8, val: u16) {
        let mut g = self.regs.lock().unwrap();
        match reg & 0x1F {
            MII_BMCR => {
                if (val & BMCR_RESET) != 0 {
                    g.reset();
                } else {
                    // Self clearing reset and auto-negotiation restart bits.
                    g.bmcr = val & !(BMCR_RESET | BMCR_ANRESTART);
                }
            }
            MII_ADVERTISE => g.advertise = val,
            MII_CTRL1000 => g.ctrl1000 = val,
            _ => {}
        }
    }

    fn reset(&self) {
        self.regs.lock().unwrap().reset();
    }
}

/// Standard MDIO management bus (`TYPE_MDIO_BUS`) connecting Ethernet MACs to
/// up to 32 Clause 22 PHYs.
pub struct MdioBus {
    name: String,
    phys: RwLock<[Option<Arc<dyn MdioPhy>>; 32]>,
}

impl MdioBus {
    /// Create an empty MDIO bus named `name`.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            phys: RwLock::new([const { None }; 32]),
        })
    }

    /// Attach a PHY at its declared `phy_addr()`.
    ///
    /// # Errors
    ///
    /// Returns an error if the address is out of range or already occupied.
    pub fn attach_phy(&self, phy: Arc<dyn MdioPhy>) -> Result<(), String> {
        let addr = usize::from(phy.phy_addr());
        if addr >= 32 {
            return Err(format!("MDIO PHY address {addr} out of range"));
        }
        let mut phys = self.phys.write().unwrap();
        if phys[addr].is_some() {
            return Err(format!("MDIO PHY address {addr} already occupied"));
        }
        phys[addr] = Some(phy);
        Ok(())
    }

    /// Read Clause 22 register `reg` from `phy_addr`; returns `0xFFFF` if
    /// no PHY responds at that address.
    #[must_use]
    pub fn read(&self, phy_addr: u8, reg: u8) -> u16 {
        let Some(phy) = self
            .phys
            .read()
            .unwrap()
            .get(usize::from(phy_addr & 0x1F))
            .and_then(Option::as_ref)
            .cloned()
        else {
            return 0xFFFF;
        };
        phy.read_reg(reg)
    }

    /// Write Clause 22 register `reg` on `phy_addr`.
    pub fn write(&self, phy_addr: u8, reg: u8, val: u16) {
        if let Some(phy) = self
            .phys
            .read()
            .unwrap()
            .get(usize::from(phy_addr & 0x1F))
            .and_then(Option::as_ref)
            .cloned()
        {
            phy.write_reg(reg, val);
        }
    }
}

impl MBus for MdioBus {
    fn bus_name(&self) -> &str {
        &self.name
    }

    fn bus_type(&self) -> &'static str {
        TYPE_MDIO_BUS
    }

    fn child_count(&self) -> usize {
        self.phys
            .read()
            .unwrap()
            .iter()
            .filter(|slot| slot.is_some())
            .count()
    }

    fn reset_bus(&self) {
        for phy in self.phys.read().unwrap().iter().flatten() {
            phy.reset();
        }
    }
}

// ── Network Device Parent Base Class (`TYPE_NET_DEVICE`) ────────────────

/// Packet and byte counters maintained by [`NetDeviceBase`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NetStats {
    pub tx_packets: u64,
    pub tx_bytes: u64,
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub rx_dropped: u64,
}

/// Reusable parent base class (`TYPE_NET_DEVICE`) for Ethernet NIC models
/// (PCIe NICs, SoC MACs, VirtIO Net, USB CDC Ethernet).
///
/// Subclass NIC models embed `NetDeviceBase` for MAC filtering, link state,
/// counters, and backend I/O, implementing only chip specific registers and
/// DMA descriptor ring formats.
pub struct NetDeviceBase {
    name: String,
    mac: Mutex<[u8; 6]>,
    link_up: AtomicBool,
    promiscuous: AtomicBool,
    stats: Mutex<NetStats>,
    #[cfg(unix)]
    backend: Mutex<Option<Arc<dyn NetBackend>>>,
}

impl NetDeviceBase {
    /// Create a fresh NIC base with initial `mac` and link up.
    #[must_use]
    pub fn new(name: impl Into<String>, mac: [u8; 6]) -> Self {
        Self {
            name: name.into(),
            mac: Mutex::new(mac),
            link_up: AtomicBool::new(true),
            promiscuous: AtomicBool::new(false),
            stats: Mutex::new(NetStats::default()),
            #[cfg(unix)]
            backend: Mutex::new(None),
        }
    }

    /// Return the NIC instance name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Return the configured 6-byte MAC address.
    #[must_use]
    pub fn mac(&self) -> [u8; 6] {
        *self.mac.lock().unwrap()
    }

    /// Update the station MAC address.
    pub fn set_mac(&self, mac: [u8; 6]) {
        *self.mac.lock().unwrap() = mac;
    }

    /// Return `true` when the link carrier is up.
    #[must_use]
    pub fn link_up(&self) -> bool {
        self.link_up.load(Ordering::Acquire)
    }

    /// Set link carrier status.
    pub fn set_link_up(&self, up: bool) {
        self.link_up.store(up, Ordering::Release);
    }

    /// Return `true` when promiscuous receive mode is enabled.
    #[must_use]
    pub fn promiscuous(&self) -> bool {
        self.promiscuous.load(Ordering::Acquire)
    }

    /// Enable or disable promiscuous receive mode.
    pub fn set_promiscuous(&self, enabled: bool) {
        self.promiscuous.store(enabled, Ordering::Release);
    }

    /// Return `true` when an Ethernet frame's destination MAC passes this
    /// interface's L2 receive filter (unicast match, broadcast, or
    /// promiscuous).
    #[must_use]
    pub fn accepts_frame(&self, frame: &[u8]) -> bool {
        if frame.len() < 6 {
            return false;
        }
        if self.promiscuous() {
            return true;
        }
        let dst = &frame[..6];
        dst == [0xFF; 6] || dst == self.mac().as_slice()
    }

    /// Return a snapshot of TX/RX packet and byte counters.
    #[must_use]
    pub fn stats(&self) -> NetStats {
        *self.stats.lock().unwrap()
    }

    /// Attach a host or virtual hub [`NetBackend`].
    #[cfg(unix)]
    pub fn attach_backend(&self, backend: Arc<dyn NetBackend>) {
        *self.backend.lock().unwrap() = Some(backend);
    }

    /// Transmit one raw Ethernet frame through the attached [`NetBackend`]
    /// and update TX counters.
    #[cfg(unix)]
    pub fn tx_frame(&self, frame: &[u8]) -> std::io::Result<usize> {
        if !self.link_up() {
            return Ok(0);
        }
        let Some(backend) = self.backend.lock().unwrap().clone() else {
            return Ok(frame.len());
        };
        let n = backend.write_packet(frame)?;
        let mut st = self.stats.lock().unwrap();
        st.tx_packets += 1;
        st.tx_bytes += n as u64;
        Ok(n)
    }

    /// Receive one raw Ethernet frame from the attached [`NetBackend`],
    /// enforcing the L2 destination MAC filter and updating RX counters.
    #[cfg(unix)]
    pub fn rx_frame(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        let Some(backend) = self.backend.lock().unwrap().clone() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "no network backend attached",
            ));
        };
        let n = backend.read_packet(buf)?;
        if !self.accepts_frame(&buf[..n]) {
            self.stats.lock().unwrap().rx_dropped += 1;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "frame filtered by L2 MAC address",
            ));
        }
        let mut st = self.stats.lock().unwrap();
        st.rx_packets += 1;
        st.rx_bytes += n as u64;
        Ok(n)
    }

    /// Reset dynamic filter mode and statistics while keeping configured MAC
    /// and backend wiring.
    pub fn reset(&self) {
        self.promiscuous.store(false, Ordering::Release);
        *self.stats.lock().unwrap() = NetStats::default();
    }
}
