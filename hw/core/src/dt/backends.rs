//! Host-side resources a devicetree driver may claim.

use std::sync::Arc;

use machina_core::machine::NetdevOpts;

use crate::block::BlockBackend;
use crate::chardev::{ByteCb, CharFrontend};
use crate::clock::ClockRegistry;

/// A request from the guest to change the power state of the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerRequest {
    /// Power the machine off cleanly.
    Shutdown,
    /// Reset the machine.
    Reset,
    /// Power the machine off with a guest-reported failure code.
    Fail(u32),
}

/// Handle a device calls to request a guest power state change.
pub type PowerHandle = Arc<dyn Fn(PowerRequest) + Send + Sync>;

/// Host-side resources the embedder supplies to the drivers.
///
/// The devicetree only names a resource by index or by node; the
/// embedder owns the matching `-drive`, `-netdev` and `-serial`
/// options and hands each one out here. A method returns `None` when
/// the embedder has no such resource, and the framework turns that
/// into an error naming the requesting node.
pub trait DtBackends: Send + Sync {
    /// Returns the block backend of `-drive` number `index`.
    fn drive(&self, index: u32) -> Option<Arc<dyn BlockBackend>>;

    /// Returns the options of `-netdev` number `index`.
    fn netdev(&self, index: u32) -> Option<NetdevOpts>;

    /// Hands out the character backend for the serial node at `path`.
    ///
    /// A backend is handed out once; a second request for the same
    /// node returns `None`.
    fn chardev(&self, path: &str) -> Option<CharFrontend>;

    /// Returns the handle used to request a guest power state change.
    fn power(&self) -> Option<PowerHandle>;

    /// Optional callback invoked when the user presses Ctrl+A X on stdio.
    fn stdio_quit_cb(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        None
    }

    /// Optional byte callback invoked when the user toggles Ctrl+A C monitor
    /// mode on stdio.
    fn stdio_monitor_cb(&self) -> Option<ByteCb> {
        None
    }

    /// Optional shared clock registry for devicetree clock providers and
    /// consumers.
    fn clocks(&self) -> Option<Arc<ClockRegistry>> {
        None
    }
}

/// An embedder with no host-side resources at all.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoBackends;

impl DtBackends for NoBackends {
    fn drive(&self, _index: u32) -> Option<Arc<dyn BlockBackend>> {
        None
    }

    fn netdev(&self, _index: u32) -> Option<NetdevOpts> {
        None
    }

    fn chardev(&self, _path: &str) -> Option<CharFrontend> {
        None
    }

    fn power(&self) -> Option<PowerHandle> {
        None
    }
}
