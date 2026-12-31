//! Devicetree compilation, parsing and manipulation for Machina.

#![forbid(unsafe_code)]

mod address;
mod compile;
mod edit;
mod error;
mod irq;
mod tree;

pub use address::RegEntry;
pub use compile::{
    apply_overlays, compile, DtsInput, CPP_ENV_VAR, DTC_ENV_VAR,
};
pub use edit::PropValue;
pub use error::DtError;
pub use irq::IrqSpec;
pub use tree::{DeviceTree, NodeId};
