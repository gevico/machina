//! USB host controller (`machina,usb-host`) and reference USB function
//! subclasses (`machina,usb-bt-hci`) built on [`machina_hw_core::usb`].

#![forbid(unsafe_code)]

pub mod bt_hci;
pub mod dt;
pub mod host;

pub use bt_hci::UsbBtHci;
pub use host::GenericUsbHost;
