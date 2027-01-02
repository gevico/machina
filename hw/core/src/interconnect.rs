//! Virtual interconnect models for UART, CAN, and Ethernet links.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use crate::chardev::{ByteCb, Chardev};

/// Callback that schedules a deferred delivery action from `src_endpoint` to
/// `dst_endpoint` after `latency_ps` picoseconds of virtual time.
pub type TimedDeliverFn =
    Arc<dyn Fn(&str, &str, u128, Arc<dyn Fn() + Send + Sync>) + Send + Sync>;

#[derive(Clone, Default)]
struct TimedDelivery {
    latency_ps: u128,
    scheduler: Option<TimedDeliverFn>,
}

fn dispatch_delivery(
    timed: TimedDelivery,
    src_endpoint: &str,
    dst_endpoint: &str,
    deliver: Arc<dyn Fn() + Send + Sync>,
) {
    if timed.latency_ps > 0 {
        if let Some(scheduler) = timed.scheduler {
            scheduler(src_endpoint, dst_endpoint, timed.latency_ps, deliver);
            return;
        }
    }
    deliver();
}

/// Fault injection parameters for a virtual communication link or port.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkFaultConfig {
    pub disconnected: bool,
    pub drop_next: u64,
    pub corrupt_xor: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UartSide {
    A,
    B,
}

struct UartEndpointState {
    rx_queue: VecDeque<u8>,
    rx_cb: Option<ByteCb>,
}

impl UartEndpointState {
    const fn new() -> Self {
        Self {
            rx_queue: VecDeque::new(),
            rx_cb: None,
        }
    }
}

struct UartLinkState {
    side_a: UartEndpointState,
    side_b: UartEndpointState,
    fault_a_to_b: LinkFaultConfig,
    fault_b_to_a: LinkFaultConfig,
    timed_a_to_b: TimedDelivery,
    timed_b_to_a: TimedDelivery,
    bytes_a_to_b: u64,
    bytes_b_to_a: u64,
}

/// Cross wired bidirectional serial link connecting two [`Chardev`] endpoints.
pub struct VirtualUartLink {
    inner: Mutex<UartLinkState>,
}

impl VirtualUartLink {
    /// Creates a new virtual UART link with empty queues and no faults.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(UartLinkState {
                side_a: UartEndpointState::new(),
                side_b: UartEndpointState::new(),
                fault_a_to_b: LinkFaultConfig::default(),
                fault_b_to_a: LinkFaultConfig::default(),
                timed_a_to_b: TimedDelivery::default(),
                timed_b_to_a: TimedDelivery::default(),
                bytes_a_to_b: 0,
                bytes_b_to_a: 0,
            }),
        })
    }

    /// Creates a boxed [`Chardev`] handle for endpoint A.
    #[must_use]
    pub fn endpoint_a(self: &Arc<Self>) -> Box<dyn Chardev> {
        Box::new(VirtualUartEndpoint {
            link: Arc::clone(self),
            side: UartSide::A,
        })
    }

    /// Creates a boxed [`Chardev`] handle for endpoint B.
    #[must_use]
    pub fn endpoint_b(self: &Arc<Self>) -> Box<dyn Chardev> {
        Box::new(VirtualUartEndpoint {
            link: Arc::clone(self),
            side: UartSide::B,
        })
    }

    /// Configures fault injection for bytes traveling from A to B.
    pub fn set_fault_a_to_b(&self, cfg: LinkFaultConfig) {
        self.inner.lock().unwrap().fault_a_to_b = cfg;
    }

    /// Configures fault injection for bytes traveling from B to A.
    pub fn set_fault_b_to_a(&self, cfg: LinkFaultConfig) {
        self.inner.lock().unwrap().fault_b_to_a = cfg;
    }

    /// Configures timed delivery latency and scheduler for bytes from A to B.
    pub fn set_timed_delivery_a_to_b(
        &self,
        latency_ps: u128,
        scheduler: Option<TimedDeliverFn>,
    ) {
        self.inner.lock().unwrap().timed_a_to_b = TimedDelivery {
            latency_ps,
            scheduler,
        };
    }

    /// Configures timed delivery latency and scheduler for bytes from B to A.
    pub fn set_timed_delivery_b_to_a(
        &self,
        latency_ps: u128,
        scheduler: Option<TimedDeliverFn>,
    ) {
        self.inner.lock().unwrap().timed_b_to_a = TimedDelivery {
            latency_ps,
            scheduler,
        };
    }

    /// Returns the number of bytes delivered from endpoint A to endpoint B.
    #[must_use]
    pub fn bytes_a_to_b(&self) -> u64 {
        self.inner.lock().unwrap().bytes_a_to_b
    }

    /// Returns the number of bytes delivered from endpoint B to endpoint A.
    #[must_use]
    pub fn bytes_b_to_a(&self) -> u64 {
        self.inner.lock().unwrap().bytes_b_to_a
    }

    fn write_from(self: &Arc<Self>, side: UartSide, data: u8) {
        let (out, timed) = {
            let mut guard = self.inner.lock().unwrap();
            let state = &mut *guard;
            let (fault, timed) = match side {
                UartSide::A => (&mut state.fault_a_to_b, &state.timed_a_to_b),
                UartSide::B => (&mut state.fault_b_to_a, &state.timed_b_to_a),
            };

            if fault.disconnected {
                return;
            }
            if fault.drop_next > 0 {
                fault.drop_next -= 1;
                return;
            }

            (data ^ fault.corrupt_xor, timed.clone())
        };

        let link = Arc::clone(self);
        let deliver: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let cb = {
                let mut guard = link.inner.lock().unwrap();
                let state = &mut *guard;
                let (counter, dst) = match side {
                    UartSide::A => (&mut state.bytes_a_to_b, &mut state.side_b),
                    UartSide::B => (&mut state.bytes_b_to_a, &mut state.side_a),
                };
                *counter += 1;
                if let Some(cb) = dst.rx_cb.clone() {
                    Some(cb)
                } else {
                    dst.rx_queue.push_back(out);
                    None
                }
            };

            // Invoke callback outside the link lock so callbacks may write
            // back.
            if let Some(cb) = cb {
                if let Ok(mut f) = cb.lock() {
                    f(out);
                }
            }
        });
        let (src_ep, dst_ep) = match side {
            UartSide::A => ("a", "b"),
            UartSide::B => ("b", "a"),
        };
        dispatch_delivery(timed, src_ep, dst_ep, deliver);
    }

    fn read_for(&self, side: UartSide) -> Option<u8> {
        let mut state = self.inner.lock().unwrap();
        match side {
            UartSide::A => state.side_a.rx_queue.pop_front(),
            UartSide::B => state.side_b.rx_queue.pop_front(),
        }
    }

    fn can_read_for(&self, side: UartSide) -> bool {
        let state = self.inner.lock().unwrap();
        match side {
            UartSide::A => !state.side_a.rx_queue.is_empty(),
            UartSide::B => !state.side_b.rx_queue.is_empty(),
        }
    }

    fn set_input_cb(&self, side: UartSide, cb: ByteCb) {
        let pending: Vec<u8> = {
            let mut state = self.inner.lock().unwrap();
            let slot = match side {
                UartSide::A => &mut state.side_a,
                UartSide::B => &mut state.side_b,
            };
            slot.rx_cb = Some(Arc::clone(&cb));
            slot.rx_queue.drain(..).collect()
        };
        if !pending.is_empty() {
            if let Ok(mut f) = cb.lock() {
                for byte in pending {
                    f(byte);
                }
            }
        }
    }
}

/// One side of a [`VirtualUartLink`] implementing [`Chardev`].
pub struct VirtualUartEndpoint {
    link: Arc<VirtualUartLink>,
    side: UartSide,
}

impl Chardev for VirtualUartEndpoint {
    fn read(&mut self) -> Option<u8> {
        self.link.read_for(self.side)
    }

    fn write(&mut self, data: u8) {
        self.link.write_from(self.side, data);
    }

    fn can_read(&self) -> bool {
        self.link.can_read_for(self.side)
    }

    fn start_input(&mut self, cb: ByteCb) {
        self.link.set_input_cb(self.side, cb);
    }
}

impl Drop for VirtualUartEndpoint {
    fn drop(&mut self) {
        if let Ok(mut state) = self.link.inner.lock() {
            match self.side {
                UartSide::A => state.side_a.rx_cb = None,
                UartSide::B => state.side_b.rx_cb = None,
            }
        }
    }
}

/// Classical CAN frame with standard or extended identifier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CanFrame {
    pub id: u32,
    pub extended: bool,
    pub data: [u8; 8],
    pub len: u8,
}

impl CanFrame {
    /// Creates a CAN frame from a payload slice truncated to eight bytes.
    #[must_use]
    pub fn new(id: u32, extended: bool, payload: &[u8]) -> Self {
        let len = payload.len().min(8);
        let mut data = [0u8; 8];
        data[..len].copy_from_slice(&payload[..len]);
        Self {
            id,
            extended,
            data,
            len: len as u8,
        }
    }
}

type CanRxCallback = Arc<Mutex<dyn FnMut(CanFrame) + Send>>;

struct CanSlot {
    id: usize,
    name: String,
    rx_queue: VecDeque<CanFrame>,
    rx_cb: Option<CanRxCallback>,
}

struct CanBusState {
    next_id: usize,
    slots: Vec<CanSlot>,
    fault: LinkFaultConfig,
    timed: TimedDelivery,
    frames_sent: u64,
}

/// Broadcast virtual CAN bus connecting multiple [`CanEndpoint`] nodes.
pub struct VirtualCanBus {
    inner: Mutex<CanBusState>,
}

impl VirtualCanBus {
    /// Creates an empty virtual CAN bus with no fault injection active.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(CanBusState {
                next_id: 0,
                slots: Vec::new(),
                fault: LinkFaultConfig::default(),
                timed: TimedDelivery::default(),
                frames_sent: 0,
            }),
        })
    }

    /// Attaches a new named endpoint to the CAN bus.
    #[must_use]
    pub fn attach(self: &Arc<Self>, name: impl Into<String>) -> CanEndpoint {
        let name = name.into();
        let id = {
            let mut state = self.inner.lock().unwrap();
            let id = state.next_id;
            state.next_id += 1;
            state.slots.push(CanSlot {
                id,
                name: name.clone(),
                rx_queue: VecDeque::new(),
                rx_cb: None,
            });
            id
        };
        CanEndpoint {
            bus: Arc::clone(self),
            id,
            name,
        }
    }

    /// Configures fault injection applied to transmitted CAN frames.
    pub fn set_fault(&self, cfg: LinkFaultConfig) {
        self.inner.lock().unwrap().fault = cfg;
    }

    /// Configures timed delivery latency and scheduler for CAN broadcasts.
    pub fn set_timed_delivery(
        &self,
        latency_ps: u128,
        scheduler: Option<TimedDeliverFn>,
    ) {
        self.inner.lock().unwrap().timed = TimedDelivery {
            latency_ps,
            scheduler,
        };
    }

    /// Returns the total number of frames broadcast on this bus.
    #[must_use]
    pub fn frames_sent(&self) -> u64 {
        self.inner.lock().unwrap().frames_sent
    }
}

/// Endpoint attached to a [`VirtualCanBus`].
pub struct CanEndpoint {
    bus: Arc<VirtualCanBus>,
    id: usize,
    name: String,
}

impl CanEndpoint {
    /// Returns the endpoint name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Broadcasts `frame` to every other attached endpoint on the bus.
    pub fn send(&self, mut frame: CanFrame) {
        let (timed, targets) = {
            let mut state = self.bus.inner.lock().unwrap();
            if state.fault.disconnected {
                return;
            }
            if state.fault.drop_next > 0 {
                state.fault.drop_next -= 1;
                return;
            }
            if state.fault.corrupt_xor != 0 {
                let len = usize::from(frame.len).min(8);
                for byte in &mut frame.data[..len] {
                    *byte ^= state.fault.corrupt_xor;
                }
            }
            let timed = state.timed.clone();
            if timed.latency_ps > 0 && timed.scheduler.is_some() {
                state.frames_sent += 1;
                let targets: Vec<(usize, String)> = state
                    .slots
                    .iter()
                    .filter(|slot| slot.id != self.id)
                    .map(|slot| (slot.id, slot.name.clone()))
                    .collect();
                (Some(timed), targets)
            } else {
                (None, Vec::new())
            }
        };

        if let Some(timed) = timed {
            for (dst_id, dst_name) in targets {
                let bus = Arc::clone(&self.bus);
                let deliver: Arc<dyn Fn() + Send + Sync> =
                    Arc::new(move || {
                        let cb = {
                            let mut state = bus.inner.lock().unwrap();
                            state
                                .slots
                                .iter_mut()
                                .find(|slot| slot.id == dst_id)
                                .and_then(|slot| {
                                    slot.rx_queue.push_back(frame);
                                    slot.rx_cb.clone()
                                })
                        };
                        if let Some(cb) = cb {
                            if let Ok(mut f) = cb.lock() {
                                f(frame);
                            }
                        }
                    });
                dispatch_delivery(
                    timed.clone(),
                    &self.name,
                    &dst_name,
                    deliver,
                );
            }
            return;
        }

        let callbacks = {
            let mut state = self.bus.inner.lock().unwrap();
            state.frames_sent += 1;
            let mut cbs = Vec::new();
            for slot in &mut state.slots {
                if slot.id == self.id {
                    continue;
                }
                slot.rx_queue.push_back(frame);
                if let Some(ref cb) = slot.rx_cb {
                    cbs.push(Arc::clone(cb));
                }
            }
            cbs
        };

        for cb in callbacks {
            if let Ok(mut f) = cb.lock() {
                f(frame);
            }
        }
    }

    /// Pops the next queued frame for this endpoint, if any.
    #[must_use]
    pub fn recv(&self) -> Option<CanFrame> {
        let mut state = self.bus.inner.lock().unwrap();
        state
            .slots
            .iter_mut()
            .find(|slot| slot.id == self.id)
            .and_then(|slot| slot.rx_queue.pop_front())
    }

    /// Returns the number of queued frames waiting on this endpoint.
    #[must_use]
    pub fn pending(&self) -> usize {
        let state = self.bus.inner.lock().unwrap();
        state
            .slots
            .iter()
            .find(|slot| slot.id == self.id)
            .map_or(0, |slot| slot.rx_queue.len())
    }

    /// Registers a callback invoked whenever a frame is delivered here.
    pub fn set_rx_callback(&self, cb: impl FnMut(CanFrame) + Send + 'static) {
        let mut state = self.bus.inner.lock().unwrap();
        if let Some(slot) =
            state.slots.iter_mut().find(|slot| slot.id == self.id)
        {
            slot.rx_cb = Some(Arc::new(Mutex::new(cb)));
        }
    }
}

impl Drop for CanEndpoint {
    fn drop(&mut self) {
        if let Ok(mut state) = self.bus.inner.lock() {
            state.slots.retain(|slot| slot.id != self.id);
        }
    }
}

type EthRxCallback = Arc<Mutex<dyn FnMut(Vec<u8>) + Send>>;

const ETH_HEADER_LEN: usize = 14;
const BROADCAST_MAC: [u8; 6] = [0xff; 6];

struct EthPortState {
    name: String,
    active: bool,
    fault: LinkFaultConfig,
    rx_queue: VecDeque<Vec<u8>>,
    rx_cb: Option<EthRxCallback>,
}

struct EthHubState {
    ports: Vec<EthPortState>,
    mac_table: HashMap<[u8; 6], usize>,
    timed: TimedDelivery,
}

/// Multiport Layer 2 Ethernet switch with MAC learning and fault injection.
pub struct VirtualEthernetHub {
    inner: Mutex<EthHubState>,
}

impl VirtualEthernetHub {
    /// Creates a new empty Ethernet hub with an empty forwarding table.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(EthHubState {
                ports: Vec::new(),
                mac_table: HashMap::new(),
                timed: TimedDelivery::default(),
            }),
        })
    }

    /// Adds a new named port to the hub and returns its handle.
    #[must_use]
    pub fn add_port(self: &Arc<Self>, name: impl Into<String>) -> EthPort {
        let name = name.into();
        let port_id = {
            let mut state = self.inner.lock().unwrap();
            let id = state.ports.len();
            state.ports.push(EthPortState {
                name: name.clone(),
                active: true,
                fault: LinkFaultConfig::default(),
                rx_queue: VecDeque::new(),
                rx_cb: None,
            });
            id
        };
        EthPort {
            hub: Arc::clone(self),
            port_id,
            name,
        }
    }

    /// Configures fault injection on `port_id`.
    pub fn set_port_fault(&self, port_id: usize, cfg: LinkFaultConfig) {
        let mut state = self.inner.lock().unwrap();
        if let Some(port) = state.ports.get_mut(port_id) {
            port.fault = cfg;
        }
    }

    /// Configures timed delivery latency and scheduler for forwarded frames.
    pub fn set_timed_delivery(
        &self,
        latency_ps: u128,
        scheduler: Option<TimedDeliverFn>,
    ) {
        self.inner.lock().unwrap().timed = TimedDelivery {
            latency_ps,
            scheduler,
        };
    }

    /// Returns `true` when forwarded frames are scheduled via a timed delivery
    /// callback rather than delivered inline on the sender thread.
    #[must_use]
    pub fn is_timed_delivery(&self) -> bool {
        let state = self.inner.lock().unwrap();
        state.timed.latency_ps > 0 && state.timed.scheduler.is_some()
    }

    /// Returns the learned port identifier for `mac`, if known.
    #[must_use]
    pub fn learned_port(&self, mac: [u8; 6]) -> Option<usize> {
        self.inner.lock().unwrap().mac_table.get(&mac).copied()
    }
}

/// Port handle connected to a [`VirtualEthernetHub`].
pub struct EthPort {
    hub: Arc<VirtualEthernetHub>,
    port_id: usize,
    name: String,
}

impl EthPort {
    /// Returns the numeric port identifier within the hub.
    #[must_use]
    pub const fn port_id(&self) -> usize {
        self.port_id
    }

    /// Returns the port name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the parent [`VirtualEthernetHub`].
    #[must_use]
    pub fn hub(&self) -> Arc<VirtualEthernetHub> {
        Arc::clone(&self.hub)
    }

    /// Returns `true` when the parent hub delivers frames through a scheduled
    /// virtual time callback.
    #[must_use]
    pub fn is_timed_delivery(&self) -> bool {
        self.hub.is_timed_delivery()
    }

    /// Transmits an Ethernet frame into the hub from this port.
    pub fn send_frame(&self, frame: &[u8]) {
        let (tx_corrupt, timed, targets) = {
            let mut state = self.hub.inner.lock().unwrap();
            let tx_corrupt = {
                let Some(src_port) = state.ports.get_mut(self.port_id) else {
                    return;
                };
                if !src_port.active || src_port.fault.disconnected {
                    return;
                }
                if src_port.fault.drop_next > 0 {
                    src_port.fault.drop_next -= 1;
                    return;
                }
                src_port.fault.corrupt_xor
            };
            let timed = state.timed.clone();
            if timed.latency_ps > 0 && timed.scheduler.is_some() {
                let target_ids =
                    select_eth_targets(&mut state, self.port_id, frame);
                let targets: Vec<(usize, String)> = target_ids
                    .into_iter()
                    .filter_map(|id| {
                        state.ports.get(id).map(|p| (id, p.name.clone()))
                    })
                    .collect();
                (tx_corrupt, Some(timed), targets)
            } else {
                (tx_corrupt, None, Vec::new())
            }
        };

        if let Some(timed) = timed {
            let mut base_frame = frame.to_vec();
            apply_eth_corrupt(&mut base_frame, tx_corrupt);
            let base_frame = Arc::new(base_frame);
            for (dst_id, dst_name) in targets {
                let hub = Arc::clone(&self.hub);
                let frame_ref = Arc::clone(&base_frame);
                let deliver: Arc<dyn Fn() + Send + Sync> =
                    Arc::new(move || {
                        let delivery = {
                            let mut state = hub.inner.lock().unwrap();
                            let Some(dst_port) = state.ports.get_mut(dst_id)
                            else {
                                return;
                            };
                            if !dst_port.active || dst_port.fault.disconnected {
                                return;
                            }
                            if dst_port.fault.drop_next > 0 {
                                dst_port.fault.drop_next -= 1;
                                return;
                            }
                            let mut delivered = (*frame_ref).clone();
                            apply_eth_corrupt(
                                &mut delivered,
                                dst_port.fault.corrupt_xor,
                            );
                            if let Some(ref cb) = dst_port.rx_cb {
                                Some((Arc::clone(cb), delivered))
                            } else {
                                dst_port.rx_queue.push_back(delivered);
                                None
                            }
                        };
                        if let Some((cb, delivered)) = delivery {
                            if let Ok(mut f) = cb.lock() {
                                f(delivered);
                            }
                        }
                    });
                dispatch_delivery(
                    timed.clone(),
                    &self.name,
                    &dst_name,
                    deliver,
                );
            }
            return;
        }

        let deliveries = {
            let mut state = self.hub.inner.lock().unwrap();
            let target_ids =
                select_eth_targets(&mut state, self.port_id, frame);
            let mut base_frame = frame.to_vec();
            apply_eth_corrupt(&mut base_frame, tx_corrupt);

            let mut out = Vec::new();
            for dst_id in target_ids {
                let Some(dst_port) = state.ports.get_mut(dst_id) else {
                    continue;
                };
                if !dst_port.active || dst_port.fault.disconnected {
                    continue;
                }
                if dst_port.fault.drop_next > 0 {
                    dst_port.fault.drop_next -= 1;
                    continue;
                }
                let mut delivered = base_frame.clone();
                apply_eth_corrupt(&mut delivered, dst_port.fault.corrupt_xor);
                if let Some(ref cb) = dst_port.rx_cb {
                    out.push((Arc::clone(cb), delivered));
                } else {
                    dst_port.rx_queue.push_back(delivered);
                }
            }
            out
        };

        for (cb, delivered) in deliveries {
            if let Ok(mut f) = cb.lock() {
                f(delivered);
            }
        }
    }

    /// Pops the next queued Ethernet frame received on this port.
    #[must_use]
    pub fn recv_frame(&self) -> Option<Vec<u8>> {
        let mut state = self.hub.inner.lock().unwrap();
        state
            .ports
            .get_mut(self.port_id)
            .and_then(|port| port.rx_queue.pop_front())
    }

    /// Registers a callback invoked when a frame arrives on this port.
    ///
    /// Any frames already buffered in the port queue are drained into `cb`
    /// immediately outside the hub lock.
    pub fn set_rx_callback(&self, cb: impl FnMut(Vec<u8>) + Send + 'static) {
        let cb: EthRxCallback = Arc::new(Mutex::new(cb));
        let drained: Vec<Vec<u8>> = {
            let mut state = self.hub.inner.lock().unwrap();
            if let Some(port) = state.ports.get_mut(self.port_id) {
                port.rx_cb = Some(Arc::clone(&cb));
                port.rx_queue.drain(..).collect()
            } else {
                Vec::new()
            }
        };
        if !drained.is_empty() {
            if let Ok(mut f) = cb.lock() {
                for frame in drained {
                    f(frame);
                }
            }
        }
    }

    /// Returns the number of queued frames waiting on this port.
    #[must_use]
    pub fn pending(&self) -> usize {
        let state = self.hub.inner.lock().unwrap();
        state
            .ports
            .get(self.port_id)
            .map_or(0, |port| port.rx_queue.len())
    }
}

impl Drop for EthPort {
    fn drop(&mut self) {
        if let Ok(mut state) = self.hub.inner.lock() {
            if let Some(port) = state.ports.get_mut(self.port_id) {
                port.active = false;
                port.rx_cb = None;
                port.rx_queue.clear();
            }
            let id = self.port_id;
            state.mac_table.retain(|_, &mut port_id| port_id != id);
        }
    }
}

fn select_eth_targets(
    state: &mut EthHubState,
    src_port: usize,
    frame: &[u8],
) -> Vec<usize> {
    if frame.len() >= ETH_HEADER_LEN {
        let mut dst_mac = [0u8; 6];
        let mut src_mac = [0u8; 6];
        dst_mac.copy_from_slice(&frame[0..6]);
        src_mac.copy_from_slice(&frame[6..12]);

        // Learn unicast source MAC addresses on an active ingress port.
        if (src_mac[0] & 1) == 0
            && state.ports.get(src_port).is_some_and(|port| port.active)
        {
            state.mac_table.insert(src_mac, src_port);
        }

        let is_broadcast = dst_mac == BROADCAST_MAC;
        let is_multicast = (dst_mac[0] & 1) != 0;
        if !is_broadcast && !is_multicast {
            if let Some(&dst_port) = state.mac_table.get(&dst_mac) {
                if dst_port == src_port {
                    return Vec::new();
                }
                if state.ports.get(dst_port).is_some_and(|port| port.active) {
                    return vec![dst_port];
                }
            }
        }
    }

    state
        .ports
        .iter()
        .enumerate()
        .filter_map(|(id, port)| (id != src_port && port.active).then_some(id))
        .collect()
}

fn apply_eth_corrupt(frame: &mut [u8], xor_mask: u8) {
    if xor_mask == 0 || frame.is_empty() {
        return;
    }
    let slice = if frame.len() > ETH_HEADER_LEN {
        &mut frame[ETH_HEADER_LEN..]
    } else {
        frame
    };
    for byte in slice {
        *byte ^= xor_mask;
    }
}
