#![forbid(unsafe_code)]

pub mod block;
pub mod bus;
pub mod chardev;
pub mod clock;
pub mod display;
pub mod dt;
pub mod fdt;
pub mod input;
pub mod interconnect;
pub mod irq;
pub mod loader;
pub mod mdev;
pub mod net;
pub mod pci;
pub mod property;
pub mod qdev;
pub mod regbank;
pub mod reset;
pub mod typeinfo;
pub mod usb;
pub mod wireless;

pub use machina_core;
pub use machina_hw_core_macros::{
    MDevice, MProperties, Resettable, SysBusDevice,
};
pub use machina_memory;
