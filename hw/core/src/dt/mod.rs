//! Devicetree driver framework types.
//!
//! Devices described by a flattened device tree go through three phases:
//! `probe` turns a tree node into a [`DtInstance`] by validating its
//! properties against a [`DtBinding`], `connect` wires the instantiated
//! device into buses, clocks, and interrupt domains, and `post_build`
//! runs after every device is built, once the whole machine is linked.

mod backends;
mod binding;
mod build;
mod driver;
mod error;
mod plan;
mod registry;
mod reset;

pub use backends::{DtBackends, NoBackends, PowerHandle, PowerRequest};
pub use binding::{DtBinding, DtPropKind, DtPropSpec};
pub use build::DtBuild;
pub use driver::{
    BusMap, DtConnectCtx, DtDevice, DtDriver, DtInstance, DtPostBuildCtx,
    DtProbeCtx, IrqDomain, IrqDomainMap,
};
pub use error::DtError;
pub use plan::{plan_build, BuildPlan};
pub use registry::{validate, DriverRegistry};
pub use reset::{CpuResetSlot, CpuResetTarget};
