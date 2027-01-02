//! PCIe host bridge (`pci-host-ecam-generic`) and endpoint device models
//! built on [`machina_hw_core::pci`].

#![forbid(unsafe_code)]

pub mod dt;
pub mod ecam;
pub mod nic;

pub use ecam::PciEcamHost;
pub use nic::PciNic;
