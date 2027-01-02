//! Reference USB Bluetooth HCI controller subclass (`machina,usb-bt-hci`)
//! composing [`UsbFunctionBase`] and [`BtControllerBase`].
//!
//! Exposes a standard Bluetooth Class `0xE0` / Subclass `0x01` / Protocol
//! `0x01` USB function:
//! - Control EP0 Class OUT (`bmRequestType == 0x20`): HCI Command
//! - Interrupt EP1 IN (`0x81`): HCI Event
//! - Bulk EP2 OUT (`0x02`) / EP2 IN (`0x82`): HCI ACL Data

use std::sync::Arc;

use machina_hw_core::usb::{
    build_usb_config_descriptor, UsbDevice, UsbDeviceDescriptor, UsbDirection,
    UsbEndpointDescriptor, UsbFunctionBase, UsbInterfaceDescriptor,
    UsbSetupPacket, UsbSpeed, UsbStatus, UsbTransferType,
};
use machina_hw_core::wireless::{
    BtAddress, BtControllerBase, BtRadioPort, BtVendorExt, HciPacket,
    HciPacketType,
};

/// Standard USB Vendor/Product ID for the Machina USB Bluetooth HCI model.
pub const USB_BT_VID: u16 = 0x0A12;
pub const USB_BT_PID: u16 = 0x0001;

/// Concrete USB Bluetooth HCI function subclass.
pub struct UsbBtHci {
    usb: UsbFunctionBase,
    bt: BtControllerBase,
}

impl UsbBtHci {
    /// Construct a new USB Bluetooth HCI device with `name` and `addr`.
    #[must_use]
    pub fn new(name: &str, addr: BtAddress) -> Arc<Self> {
        let iface = UsbInterfaceDescriptor {
            interface_number: 0,
            alternate_setting: 0,
            num_endpoints: 3,
            interface_class: 0xE0,
            interface_subclass: 0x01,
            interface_protocol: 0x01,
            interface_idx: 0,
        };
        let ep_evt_in = UsbEndpointDescriptor {
            endpoint_address: 0x81,
            attributes: 0x03, // Interrupt
            max_packet_size: 64,
            interval: 1,
        };
        let ep_acl_out = UsbEndpointDescriptor {
            endpoint_address: 0x02,
            attributes: 0x02, // Bulk
            max_packet_size: 64,
            interval: 0,
        };
        let ep_acl_in = UsbEndpointDescriptor {
            endpoint_address: 0x82,
            attributes: 0x02, // Bulk
            max_packet_size: 64,
            interval: 0,
        };
        let mut body = Vec::new();
        body.extend_from_slice(&iface.to_bytes());
        body.extend_from_slice(&ep_evt_in.to_bytes());
        body.extend_from_slice(&ep_acl_out.to_bytes());
        body.extend_from_slice(&ep_acl_in.to_bytes());
        let cfg = build_usb_config_descriptor(1, 0xC0, 50, 1, &body);
        let dev_desc = UsbDeviceDescriptor {
            bcd_usb: 0x0200,
            device_class: 0xE0,
            device_subclass: 0x01,
            device_protocol: 0x01,
            max_packet_size0: 64,
            vendor_id: USB_BT_VID,
            product_id: USB_BT_PID,
            bcd_device: 0x0100,
            manufacturer_idx: 1,
            product_idx: 2,
            serial_idx: 0,
            num_configurations: 1,
        };
        let usb = UsbFunctionBase::new(
            name,
            UsbSpeed::High,
            dev_desc,
            cfg,
            vec!["Machina".into(), "USB Bluetooth HCI".into()],
        );
        let bt = BtControllerBase::new(name, addr, 0x000A);
        Arc::new(Self { usb, bt })
    }

    /// Attach a [`BtRadioPort`] backed by `VirtualBtMedium`.
    pub fn attach_radio(&self, port: BtRadioPort) {
        self.bt.attach_port(port);
    }

    /// Install an optional chip specific [`BtVendorExt`].
    pub fn set_vendor_ext(&self, ext: Arc<dyn BtVendorExt>) {
        self.bt.set_vendor_ext(ext);
    }

    /// Return the underlying [`BtControllerBase`].
    #[must_use]
    pub fn bt(&self) -> &BtControllerBase {
        &self.bt
    }
}

impl UsbDevice for UsbBtHci {
    fn name(&self) -> &str {
        self.usb.name()
    }

    fn speed(&self) -> UsbSpeed {
        self.usb.speed()
    }

    fn address(&self) -> u8 {
        self.usb.address()
    }

    fn handle_control(
        &self,
        setup: &UsbSetupPacket,
        out_data: &[u8],
    ) -> Result<Vec<u8>, UsbStatus> {
        if let Some(res) = self.usb.handle_standard_control(setup) {
            return res;
        }
        // Bluetooth USB Class Request (bmRequestType == 0x20, bRequest == 0):
        // carries one raw HCI Command packet in out_data.
        if setup.request_type == 0x20 && setup.request == 0 {
            self.bt.handle_host_packet(&HciPacket {
                kind: HciPacketType::Command,
                payload: out_data.to_vec(),
            });
            return Ok(Vec::new());
        }
        Err(UsbStatus::Stall)
    }

    fn handle_data(
        &self,
        endpoint: u8,
        direction: UsbDirection,
        _xfer: UsbTransferType,
        data: &mut [u8],
    ) -> Result<usize, UsbStatus> {
        self.bt.poll_air();
        match (endpoint & 0x0F, direction) {
            // Interrupt EP1 IN: HCI Events.
            (1, UsbDirection::In) => {
                let Some(ev) = self.bt.pop_event() else {
                    return Err(UsbStatus::Nak);
                };
                let n = ev.payload.len().min(data.len());
                data[..n].copy_from_slice(&ev.payload[..n]);
                Ok(n)
            }
            // Bulk EP2 OUT: host -> controller ACL Data.
            (2, UsbDirection::Out) => {
                self.bt.handle_host_packet(&HciPacket {
                    kind: HciPacketType::AclData,
                    payload: data.to_vec(),
                });
                Ok(data.len())
            }
            // Bulk EP2 IN: controller -> host ACL Data.
            (2, UsbDirection::In) => {
                let Some(acl) = self.bt.pop_acl() else {
                    return Err(UsbStatus::Nak);
                };
                let n = acl.payload.len().min(data.len());
                data[..n].copy_from_slice(&acl.payload[..n]);
                Ok(n)
            }
            _ => Err(UsbStatus::Stall),
        }
    }

    fn reset(&self) {
        self.usb.reset();
        self.bt.reset();
    }
}
