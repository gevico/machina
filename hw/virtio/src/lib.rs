#![forbid(unsafe_code)]

pub mod block;
pub mod dt;
pub mod input;
pub mod mmio;
#[cfg(unix)]
pub mod net;
pub mod pci;
pub mod queue;

use machina_memory::address_space::AddressSpace;

use crate::queue::VirtQueue;

/// Backend-agnostic VirtIO device interface.
///
/// Each concrete device (block, net, ...) implements this
/// trait. The MMIO transport delegates device-specific
/// operations through it.
pub trait VirtioDevice: Send {
    fn device_id(&self) -> u32;
    fn features(&self) -> u64;
    fn ack_features(&mut self, features: u64);
    fn num_queues(&self) -> usize;
    fn config_read(&self, offset: u64, size: u32) -> u64;
    fn config_write(&mut self, _offset: u64, _size: u32, _val: u64) {}
    fn reset(&mut self) {}
    /// Called after the MMIO transport is fully constructed.
    /// Devices that need the shared transport state (e.g.
    /// for background I/O threads) implement this.
    fn start_io(
        &mut self,
        _mmio: std::sync::Arc<std::sync::Mutex<crate::mmio::VirtioMmioState>>,
    ) {
    }
    /// Process pending requests in the given queue against the guest
    /// [`AddressSpace`].
    fn handle_queue_space(
        &mut self,
        idx: u32,
        queue: &mut VirtQueue,
        space: &AddressSpace,
    ) -> u32;
}
