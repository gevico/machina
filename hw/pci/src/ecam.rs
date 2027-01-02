//! Generic PCIe ECAM Host Bridge (`pci-host-ecam-generic`).

use std::sync::Arc;

use machina_hw_core::bus::SysBusDeviceState;
use machina_hw_core::irq::InterruptSource;
use machina_hw_core::pci::{
    MsiSink, PciBarWindowMmio, PciEcamMmio, PciHostBridge,
};
use machina_memory::address_space::AddressSpace;

/// Minimum ECAM window size (1 bus = 1 MiB, or 4 KiB single function for
/// compact test trees).
pub const MIN_ECAM_SIZE: u64 = 0x1000;

/// SysBus wrapper around [`PciHostBridge`] providing ECAM config space and
/// dynamic outbound BAR MMIO window routing.
#[derive(machina_hw_core::SysBusDevice)]
#[mom(state = state, lock = "parking_lot", irq = "manual")]
pub struct PciEcamHost {
    state: parking_lot::Mutex<SysBusDeviceState>,
    bridge: Arc<PciHostBridge>,
}

impl PciEcamHost {
    /// Construct a new ECAM host bridge with MOM local id `name`.
    #[must_use]
    pub fn new(name: &str) -> Arc<Self> {
        Arc::new(Self {
            state: parking_lot::Mutex::new(SysBusDeviceState::new(name)),
            bridge: PciHostBridge::new(name),
        })
    }

    /// Return the underlying [`PciHostBridge`] shared by PCIe child endpoints.
    #[must_use]
    pub fn bridge(&self) -> &Arc<PciHostBridge> {
        &self.bridge
    }

    /// Create the ECAM configuration space [`machina_memory::region::MmioOps`].
    #[must_use]
    pub fn ecam_mmio(&self) -> PciEcamMmio {
        self.bridge.ecam_mmio()
    }

    /// Create an outbound BAR MMIO window starting at `window_base`.
    #[must_use]
    pub fn mmio_window(&self, window_base: u64) -> PciBarWindowMmio {
        self.bridge.mmio_window(window_base)
    }

    /// Connect host bridge INTx line `slot` (`0..4`).
    pub fn connect_intx(&self, slot: usize, irq: InterruptSource) {
        self.bridge.connect_intx(slot, irq);
    }

    /// Connect host bridge MSI doorbell sink.
    pub fn connect_msi(&self, sink: MsiSink) {
        self.bridge.connect_msi(sink);
    }

    /// Attach machine DMA address space to all PCIe endpoints on this bridge.
    pub fn attach_dma_space(&self, space: Arc<AddressSpace>) {
        self.bridge.attach_dma_space(space);
    }

    /// Reset all PCIe endpoints attached to this host bridge.
    pub fn reset_runtime(&self) {
        self.bridge.reset_all();
    }
}
