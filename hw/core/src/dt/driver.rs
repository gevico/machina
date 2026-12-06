//! Driver and device traits of the devicetree driver framework.

use std::sync::Arc;

use machina_core::mobject::MObjectInfo;
use machina_dt::{DeviceTree, NodeId};

use super::{DtBinding, DtError};
use crate::irq::IrqLine;

/// Context handed to a driver during the probe phase.
pub struct DtProbeCtx<'a> {
    /// Device tree being instantiated from.
    pub tree: &'a DeviceTree,
    /// Node currently being probed.
    pub node: NodeId,
}

/// Context handed to a device during the connect phase.
pub struct DtConnectCtx<'a> {
    /// Device tree the device was instantiated from.
    pub tree: &'a DeviceTree,
    /// Node the device was instantiated from.
    pub node: NodeId,
}

/// Context handed to a device during the post-build phase.
pub struct DtPostBuildCtx<'a> {
    /// Device tree the device was instantiated from.
    pub tree: &'a DeviceTree,
    /// Node the device was instantiated from.
    pub node: NodeId,
}

/// A device type that can be instantiated from a device tree node.
pub trait DtDriver: Send + Sync {
    /// Static binding describing the properties this driver accepts.
    fn binding(&self) -> &'static DtBinding;

    /// Validate the node's properties and build the device instance.
    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError>;
}

/// A device instantiated from a device tree node.
pub trait DtDevice: Send + Sync + std::any::Any {
    /// Wire the device into buses, clocks, and interrupt domains.
    fn connect(&self, _ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        Ok(())
    }

    /// Finalize the device once the whole machine is built.
    fn post_build(&self, _ctx: &DtPostBuildCtx<'_>) -> Result<(), DtError> {
        Ok(())
    }

    /// Reset the device to its power-on state.
    fn reset(&self) {}

    /// MObject metadata for introspection, if the device has one.
    fn object_info(&self) -> Option<MObjectInfo> {
        None
    }
}

/// A device instance produced by probing a device tree node.
pub struct DtInstance {
    /// Node the instance was instantiated from.
    pub node: NodeId,
    /// The instantiated device.
    pub device: Arc<dyn DtDevice>,
}

/// Maps interrupt controller cells to a concrete IRQ line.
pub trait IrqDomain: Send + Sync {
    /// Translate raw controller cells into an IRQ line.
    fn map(&self, cells: &[u32]) -> Result<IrqLine, DtError>;
}
