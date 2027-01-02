//! Canonical USB bus, Chapter 9 descriptor builders, and endpoint transaction
//! contract shared by USB host controllers (xHCI, EHCI, OHCI, DWC2/DWC3) and
//! USB function devices (HID, Mass Storage, CDC Ethernet, USB Bluetooth, USB
//! WiFi).

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, RwLock};

use crate::bus::MBus;
use crate::mdev::MDeviceState;
use crate::typeinfo::TYPE_USB_BUS;

/// USB standard Chapter 9 request codes.
pub const USB_REQ_GET_STATUS: u8 = 0x00;
pub const USB_REQ_CLEAR_FEATURE: u8 = 0x01;
pub const USB_REQ_SET_FEATURE: u8 = 0x03;
pub const USB_REQ_SET_ADDRESS: u8 = 0x05;
pub const USB_REQ_GET_DESCRIPTOR: u8 = 0x06;
pub const USB_REQ_GET_CONFIGURATION: u8 = 0x08;
pub const USB_REQ_SET_CONFIGURATION: u8 = 0x09;
pub const USB_REQ_GET_INTERFACE: u8 = 0x0A;
pub const USB_REQ_SET_INTERFACE: u8 = 0x0B;

/// USB standard descriptor type codes.
pub const USB_DT_DEVICE: u8 = 0x01;
pub const USB_DT_CONFIGURATION: u8 = 0x02;
pub const USB_DT_STRING: u8 = 0x03;
pub const USB_DT_INTERFACE: u8 = 0x04;
pub const USB_DT_ENDPOINT: u8 = 0x05;
pub const USB_DT_BOS: u8 = 0x0F;

/// USB link speed class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbSpeed {
    Low,
    Full,
    High,
    Super,
}

/// Transfer direction relative to the USB host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbDirection {
    Out,
    In,
}

/// USB endpoint transfer type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbTransferType {
    Control,
    Isochronous,
    Bulk,
    Interrupt,
}

/// Completion status returned by a USB transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbStatus {
    Ack,
    Nak,
    Stall,
    Babble,
    NoDevice,
}

/// Decoded 8-byte USB Control Setup packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbSetupPacket {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl UsbSetupPacket {
    /// Decode an 8-byte wire format setup packet.
    #[must_use]
    pub const fn from_bytes(raw: [u8; 8]) -> Self {
        Self {
            request_type: raw[0],
            request: raw[1],
            value: u16::from_le_bytes([raw[2], raw[3]]),
            index: u16::from_le_bytes([raw[4], raw[5]]),
            length: u16::from_le_bytes([raw[6], raw[7]]),
        }
    }

    /// Encode into an 8-byte wire format setup packet.
    #[must_use]
    pub const fn to_bytes(self) -> [u8; 8] {
        let v = self.value.to_le_bytes();
        let i = self.index.to_le_bytes();
        let l = self.length.to_le_bytes();
        [
            self.request_type,
            self.request,
            v[0],
            v[1],
            i[0],
            i[1],
            l[0],
            l[1],
        ]
    }

    /// Data stage direction (`bit 7` of `bmRequestType`).
    #[must_use]
    pub const fn direction(self) -> UsbDirection {
        if (self.request_type & 0x80) != 0 {
            UsbDirection::In
        } else {
            UsbDirection::Out
        }
    }

    /// Return `true` when `bmRequestType` indicates a standard USB request.
    #[must_use]
    pub const fn is_standard(self) -> bool {
        ((self.request_type >> 5) & 0x3) == 0
    }
}

/// Standard 18-byte USB Device Descriptor.
#[derive(Debug, Clone, Copy)]
pub struct UsbDeviceDescriptor {
    pub bcd_usb: u16,
    pub device_class: u8,
    pub device_subclass: u8,
    pub device_protocol: u8,
    pub max_packet_size0: u8,
    pub vendor_id: u16,
    pub product_id: u16,
    pub bcd_device: u16,
    pub manufacturer_idx: u8,
    pub product_idx: u8,
    pub serial_idx: u8,
    pub num_configurations: u8,
}

impl UsbDeviceDescriptor {
    /// Serialize into exact 18-byte wire format.
    #[must_use]
    pub fn to_bytes(self) -> [u8; 18] {
        let usb = self.bcd_usb.to_le_bytes();
        let vid = self.vendor_id.to_le_bytes();
        let pid = self.product_id.to_le_bytes();
        let dev = self.bcd_device.to_le_bytes();
        [
            18,
            USB_DT_DEVICE,
            usb[0],
            usb[1],
            self.device_class,
            self.device_subclass,
            self.device_protocol,
            self.max_packet_size0,
            vid[0],
            vid[1],
            pid[0],
            pid[1],
            dev[0],
            dev[1],
            self.manufacturer_idx,
            self.product_idx,
            self.serial_idx,
            self.num_configurations,
        ]
    }
}

/// Standard 9-byte USB Interface Descriptor.
#[derive(Debug, Clone, Copy)]
pub struct UsbInterfaceDescriptor {
    pub interface_number: u8,
    pub alternate_setting: u8,
    pub num_endpoints: u8,
    pub interface_class: u8,
    pub interface_subclass: u8,
    pub interface_protocol: u8,
    pub interface_idx: u8,
}

impl UsbInterfaceDescriptor {
    /// Serialize into exact 9-byte wire format.
    #[must_use]
    pub const fn to_bytes(self) -> [u8; 9] {
        [
            9,
            USB_DT_INTERFACE,
            self.interface_number,
            self.alternate_setting,
            self.num_endpoints,
            self.interface_class,
            self.interface_subclass,
            self.interface_protocol,
            self.interface_idx,
        ]
    }
}

/// Standard 7-byte USB Endpoint Descriptor.
#[derive(Debug, Clone, Copy)]
pub struct UsbEndpointDescriptor {
    pub endpoint_address: u8,
    pub attributes: u8,
    pub max_packet_size: u16,
    pub interval: u8,
}

impl UsbEndpointDescriptor {
    /// Serialize into exact 7-byte wire format.
    #[must_use]
    pub const fn to_bytes(self) -> [u8; 7] {
        let mps = self.max_packet_size.to_le_bytes();
        [
            7,
            USB_DT_ENDPOINT,
            self.endpoint_address,
            self.attributes,
            mps[0],
            mps[1],
            self.interval,
        ]
    }
}

/// Build a complete USB Configuration Descriptor blob wrapping `interfaces`
/// and `endpoints` (plus optional class specific descriptor bytes).
#[must_use]
pub fn build_usb_config_descriptor(
    configuration_value: u8,
    attributes: u8,
    max_power_2ma: u8,
    num_interfaces: u8,
    body: &[u8],
) -> Vec<u8> {
    let total_len = (9 + body.len()) as u16;
    let len_bytes = total_len.to_le_bytes();
    let mut out = Vec::with_capacity(usize::from(total_len));
    out.extend_from_slice(&[
        9,
        USB_DT_CONFIGURATION,
        len_bytes[0],
        len_bytes[1],
        num_interfaces,
        configuration_value,
        0,
        attributes,
        max_power_2ma,
    ]);
    out.extend_from_slice(body);
    out
}

/// Encode `text` as a standard UTF-16LE USB String Descriptor.
#[must_use]
pub fn encode_usb_string_descriptor(text: &str) -> Vec<u8> {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    let total_len = (2 + utf16.len() * 2).min(254);
    let mut out = Vec::with_capacity(total_len);
    out.push(total_len as u8);
    out.push(USB_DT_STRING);
    for unit in utf16.into_iter().take((total_len - 2) / 2) {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// Reusable Chapter 9 control request state machine for USB function models.
pub struct UsbStandardState {
    pub device_desc: UsbDeviceDescriptor,
    pub config_desc: Vec<u8>,
    /// String descriptors indexed from 1 (`strings[0]` corresponds to index 1).
    pub strings: Vec<String>,
    pub address: u8,
    pub configuration: u8,
    pub remote_wakeup: bool,
    pub self_powered: bool,
}

impl UsbStandardState {
    /// Construct a fresh Chapter 9 state starting at default address 0.
    #[must_use]
    pub fn new(
        device_desc: UsbDeviceDescriptor,
        config_desc: Vec<u8>,
        strings: Vec<String>,
    ) -> Self {
        Self {
            device_desc,
            config_desc,
            strings,
            address: 0,
            configuration: 0,
            remote_wakeup: false,
            self_powered: true,
        }
    }

    /// Reset USB address and configuration back to unaddressed defaults.
    pub fn reset(&mut self) {
        self.address = 0;
        self.configuration = 0;
        self.remote_wakeup = false;
    }

    /// Handle standard Chapter 9 requests.
    ///
    /// Returns `None` for non standard (class or vendor) requests so the
    /// concrete device model can process them.
    pub fn handle_standard_control(
        &mut self,
        setup: &UsbSetupPacket,
    ) -> Option<Result<Vec<u8>, UsbStatus>> {
        if !setup.is_standard() {
            return None;
        }
        let res = match setup.request {
            USB_REQ_GET_STATUS => {
                let mut status = 0u16;
                if self.self_powered {
                    status |= 1 << 0;
                }
                if self.remote_wakeup {
                    status |= 1 << 1;
                }
                let mut data = status.to_le_bytes().to_vec();
                data.truncate(usize::from(setup.length));
                Ok(data)
            }
            USB_REQ_CLEAR_FEATURE => {
                if setup.value == 1 {
                    self.remote_wakeup = false;
                    Ok(Vec::new())
                } else {
                    Err(UsbStatus::Stall)
                }
            }
            USB_REQ_SET_FEATURE => {
                if setup.value == 1 {
                    self.remote_wakeup = true;
                    Ok(Vec::new())
                } else {
                    Err(UsbStatus::Stall)
                }
            }
            USB_REQ_SET_ADDRESS => {
                if setup.value > 127 {
                    Err(UsbStatus::Stall)
                } else {
                    self.address = setup.value as u8;
                    Ok(Vec::new())
                }
            }
            USB_REQ_GET_DESCRIPTOR => self.get_descriptor(setup),
            USB_REQ_GET_CONFIGURATION => {
                let mut data = vec![self.configuration];
                data.truncate(usize::from(setup.length));
                Ok(data)
            }
            USB_REQ_SET_CONFIGURATION => {
                let cfg = (setup.value & 0xFF) as u8;
                if cfg == 0 || cfg == 1 {
                    self.configuration = cfg;
                    Ok(Vec::new())
                } else {
                    Err(UsbStatus::Stall)
                }
            }
            USB_REQ_GET_INTERFACE => {
                let mut data = vec![0u8];
                data.truncate(usize::from(setup.length));
                Ok(data)
            }
            USB_REQ_SET_INTERFACE => {
                if setup.value == 0 {
                    Ok(Vec::new())
                } else {
                    Err(UsbStatus::Stall)
                }
            }
            _ => Err(UsbStatus::Stall),
        };
        Some(res)
    }

    fn get_descriptor(
        &self,
        setup: &UsbSetupPacket,
    ) -> Result<Vec<u8>, UsbStatus> {
        let desc_type = (setup.value >> 8) as u8;
        let desc_index = (setup.value & 0xFF) as u8;
        let mut data = match desc_type {
            USB_DT_DEVICE if desc_index == 0 => {
                self.device_desc.to_bytes().to_vec()
            }
            USB_DT_CONFIGURATION if desc_index == 0 => self.config_desc.clone(),
            USB_DT_STRING => {
                if desc_index == 0 {
                    // Language ID descriptor: English (United States) 0x0409.
                    vec![4, USB_DT_STRING, 0x09, 0x04]
                } else {
                    let s = self
                        .strings
                        .get(usize::from(desc_index - 1))
                        .ok_or(UsbStatus::Stall)?;
                    encode_usb_string_descriptor(s)
                }
            }
            _ => return Err(UsbStatus::Stall),
        };
        data.truncate(usize::from(setup.length));
        Ok(data)
    }
}

/// Trait implemented by every USB function device model (HID, Mass Storage,
/// CDC Ethernet, USB Bluetooth HCI, USB WiFi).
pub trait UsbDevice: Send + Sync {
    /// Human readable device identifier.
    fn name(&self) -> &str;

    /// Operating speed advertised to the host controller port.
    fn speed(&self) -> UsbSpeed;

    /// Currently assigned USB bus address (`0..=127`).
    fn address(&self) -> u8;

    /// Process a control transfer on endpoint 0.
    ///
    /// For IN transfers, returns the payload bytes to send to the host.
    /// For OUT transfers, consumes `out_data` and returns an empty vector.
    fn handle_control(
        &self,
        setup: &UsbSetupPacket,
        out_data: &[u8],
    ) -> Result<Vec<u8>, UsbStatus>;

    /// Process a bulk, interrupt, or isochronous transfer on `endpoint`.
    ///
    /// For IN transfers, fills `data` and returns the number of bytes written.
    /// For OUT transfers, consumes `data` and returns bytes accepted.
    fn handle_data(
        &self,
        endpoint: u8,
        direction: UsbDirection,
        xfer: UsbTransferType,
        data: &mut [u8],
    ) -> Result<usize, UsbStatus>;

    /// Reset device address, configuration, and endpoint queues.
    fn reset(&self);
}

/// Snapshot of one root hub port's physical state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbPortStatus {
    pub connected: bool,
    pub enabled: bool,
    pub powered: bool,
    pub speed: Option<UsbSpeed>,
}

struct UsbPortSlot {
    device: Option<Arc<dyn UsbDevice>>,
    enabled: bool,
    powered: bool,
}

/// Multi-port USB bus connecting a host controller (xHCI/EHCI/DWC2) to
/// attached [`UsbDevice`] functions.
pub struct UsbBus {
    name: String,
    ports: RwLock<Vec<UsbPortSlot>>,
}

impl UsbBus {
    /// Create a USB bus with `num_ports` powered root hub ports.
    #[must_use]
    pub fn new(name: impl Into<String>, num_ports: usize) -> Arc<Self> {
        let mut ports = Vec::with_capacity(num_ports);
        for _ in 0..num_ports {
            ports.push(UsbPortSlot {
                device: None,
                enabled: false,
                powered: true,
            });
        }
        Arc::new(Self {
            name: name.into(),
            ports: RwLock::new(ports),
        })
    }

    /// Return the bus name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Return the total number of ports on this bus.
    #[must_use]
    pub fn num_ports(&self) -> usize {
        self.ports.read().unwrap().len()
    }

    /// Attach `device` to 0-indexed `port`.
    ///
    /// # Errors
    ///
    /// Returns an error if `port` is out of range or already occupied.
    pub fn attach(
        &self,
        port: usize,
        device: Arc<dyn UsbDevice>,
    ) -> Result<(), String> {
        let mut ports = self.ports.write().unwrap();
        let slot = ports
            .get_mut(port)
            .ok_or_else(|| format!("USB port {port} out of range"))?;
        if slot.device.is_some() {
            return Err(format!("USB port {port} already has a device"));
        }
        device.reset();
        slot.device = Some(device);
        slot.enabled = true;
        Ok(())
    }

    /// Detach any device connected to `port`.
    pub fn detach(&self, port: usize) -> Option<Arc<dyn UsbDevice>> {
        let mut ports = self.ports.write().unwrap();
        let slot = ports.get_mut(port)?;
        slot.enabled = false;
        slot.device.take()
    }

    /// Perform a USB port reset, returning the connected device to address 0.
    pub fn reset_port(&self, port: usize) -> bool {
        let mut ports = self.ports.write().unwrap();
        let Some(slot) = ports.get_mut(port) else {
            return false;
        };
        if let Some(dev) = &slot.device {
            dev.reset();
            slot.enabled = true;
            true
        } else {
            slot.enabled = false;
            false
        }
    }

    /// Return the current status of `port`.
    #[must_use]
    pub fn port_status(&self, port: usize) -> Option<UsbPortStatus> {
        let ports = self.ports.read().unwrap();
        let slot = ports.get(port)?;
        Some(UsbPortStatus {
            connected: slot.device.is_some(),
            enabled: slot.enabled,
            powered: slot.powered,
            speed: slot.device.as_ref().map(|d| d.speed()),
        })
    }

    /// Find the enabled device matching USB bus `address`.
    #[must_use]
    pub fn find_device(&self, address: u8) -> Option<Arc<dyn UsbDevice>> {
        let ports = self.ports.read().unwrap();
        for slot in ports.iter() {
            if slot.enabled {
                if let Some(dev) = &slot.device {
                    if dev.address() == address {
                        return Some(Arc::clone(dev));
                    }
                }
            }
        }
        None
    }

    /// Submit a control transfer to the device at `address`.
    pub fn submit_control(
        &self,
        address: u8,
        setup: &UsbSetupPacket,
        out_data: &[u8],
    ) -> Result<Vec<u8>, UsbStatus> {
        let dev = self.find_device(address).ok_or(UsbStatus::NoDevice)?;
        dev.handle_control(setup, out_data)
    }

    /// Submit a data endpoint transfer to the device at `address`.
    pub fn submit_data(
        &self,
        address: u8,
        endpoint: u8,
        direction: UsbDirection,
        xfer: UsbTransferType,
        data: &mut [u8],
    ) -> Result<usize, UsbStatus> {
        let dev = self.find_device(address).ok_or(UsbStatus::NoDevice)?;
        dev.handle_data(endpoint, direction, xfer, data)
    }

    /// Reset all ports and attached devices.
    pub fn reset_all(&self) {
        let mut ports = self.ports.write().unwrap();
        for slot in ports.iter_mut() {
            if let Some(dev) = &slot.device {
                dev.reset();
                slot.enabled = true;
            } else {
                slot.enabled = false;
            }
        }
    }
}

impl MBus for UsbBus {
    fn bus_name(&self) -> &str {
        &self.name
    }

    fn bus_type(&self) -> &'static str {
        TYPE_USB_BUS
    }

    fn child_count(&self) -> usize {
        self.ports
            .read()
            .unwrap()
            .iter()
            .filter(|slot| slot.device.is_some())
            .count()
    }

    fn reset_bus(&self) {
        self.reset_all();
    }
}

/// Reusable parent base class (`TYPE_USB_DEVICE`) for USB function models
/// (HID, Mass Storage, CDC Ethernet, USB Bluetooth HCI, USB WiFi).
///
/// Subclass USB devices embed `UsbFunctionBase` to inherit standard Chapter 9
/// enumeration, USB descriptors, address/configuration state, and per endpoint
/// IN/OUT packet queues, implementing only class/vendor control requests and
/// endpoint payload handlers.
pub struct UsbFunctionBase {
    name: String,
    device: Mutex<MDeviceState>,
    speed: UsbSpeed,
    standard: Mutex<UsbStandardState>,
    in_fifos: Mutex<BTreeMap<u8, VecDeque<Vec<u8>>>>,
    out_fifos: Mutex<BTreeMap<u8, VecDeque<Vec<u8>>>>,
}

impl UsbFunctionBase {
    /// Construct a fresh USB function base class with standard descriptors.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        speed: UsbSpeed,
        device_desc: UsbDeviceDescriptor,
        config_desc: Vec<u8>,
        strings: Vec<String>,
    ) -> Self {
        let name = name.into();
        Self {
            device: Mutex::new(MDeviceState::new(&name)),
            name,
            speed,
            standard: Mutex::new(UsbStandardState::new(
                device_desc,
                config_desc,
                strings,
            )),
            in_fifos: Mutex::new(BTreeMap::new()),
            out_fifos: Mutex::new(BTreeMap::new()),
        }
    }

    /// Return the USB function instance name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Borrow the underlying MOM device state under lock.
    pub fn with_device_state<T>(
        &self,
        f: impl FnOnce(&MDeviceState) -> T,
    ) -> T {
        f(&self.device.lock().unwrap())
    }

    /// Return advertised USB link speed.
    #[must_use]
    pub const fn speed(&self) -> UsbSpeed {
        self.speed
    }

    /// Return the currently assigned USB address (`0..=127`).
    #[must_use]
    pub fn address(&self) -> u8 {
        self.standard.lock().unwrap().address
    }

    /// Return the currently active configuration value.
    #[must_use]
    pub fn configuration(&self) -> u8 {
        self.standard.lock().unwrap().configuration
    }

    /// Process standard Chapter 9 control requests; returns `None` for
    /// class/vendor requests so the concrete subclass handles them.
    pub fn handle_standard_control(
        &self,
        setup: &UsbSetupPacket,
    ) -> Option<Result<Vec<u8>, UsbStatus>> {
        self.standard.lock().unwrap().handle_standard_control(setup)
    }

    /// Enqueue one IN packet for the host to read from `endpoint`.
    pub fn queue_in_packet(&self, endpoint: u8, payload: Vec<u8>) {
        self.in_fifos
            .lock()
            .unwrap()
            .entry(endpoint & 0x0F)
            .or_default()
            .push_back(payload);
    }

    /// Serve a host IN read from `endpoint`; returns `Err(UsbStatus::Nak)`
    /// when no packet is queued yet.
    pub fn read_in_packet(
        &self,
        endpoint: u8,
        dst: &mut [u8],
    ) -> Result<usize, UsbStatus> {
        let mut fifos = self.in_fifos.lock().unwrap();
        let Some(pkt) = fifos
            .get_mut(&(endpoint & 0x0F))
            .and_then(VecDeque::pop_front)
        else {
            return Err(UsbStatus::Nak);
        };
        let n = pkt.len().min(dst.len());
        dst[..n].copy_from_slice(&pkt[..n]);
        Ok(n)
    }

    /// Accept one host OUT packet on `endpoint` and buffer it for the subclass.
    pub fn write_out_packet(&self, endpoint: u8, src: &[u8]) -> usize {
        self.out_fifos
            .lock()
            .unwrap()
            .entry(endpoint & 0x0F)
            .or_default()
            .push_back(src.to_vec());
        src.len()
    }

    /// Pop the next host OUT packet queued on `endpoint`.
    #[must_use]
    pub fn pop_out_packet(&self, endpoint: u8) -> Option<Vec<u8>> {
        self.out_fifos
            .lock()
            .unwrap()
            .get_mut(&(endpoint & 0x0F))
            .and_then(VecDeque::pop_front)
    }

    /// Reset USB address, configuration, and all endpoint FIFOs.
    pub fn reset(&self) {
        self.standard.lock().unwrap().reset();
        self.in_fifos.lock().unwrap().clear();
        self.out_fifos.lock().unwrap().clear();
    }
}
