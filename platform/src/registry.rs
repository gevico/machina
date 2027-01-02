//! Aggregation of the devicetree drivers of every device crate.

use machina_hw_core::dt::{DriverRegistry, DtDriver, DtError};
use serde::Serialize;

/// One crate's list of devicetree drivers.
type DriverSource = fn() -> &'static [&'static dyn DtDriver];

/// Every crate that provides devicetree drivers.
///
/// Add the `dt_drivers` function of each new device crate here, together
/// with the crate dependency in `Cargo.toml`; nothing else needs to change.
const SOURCES: &[DriverSource] = &[
    machina_hw_arm::dt::dt_drivers,
    machina_hw_char::dt::dt_drivers,
    machina_hw_display::dt::dt_drivers,
    machina_hw_dma::dt::dt_drivers,
    machina_hw_firmware::dt::dt_drivers,
    machina_hw_gpio::dt::dt_drivers,
    machina_hw_i2c::dt::dt_drivers,
    machina_hw_intc::dt::dt_drivers,
    machina_hw_loongarch::dt::dt_drivers,
    machina_hw_misc::dt::dt_drivers,
    machina_hw_pci::dt::dt_drivers,
    machina_hw_riscv::dt::dt_drivers,
    machina_hw_rtc::dt::dt_drivers,
    machina_hw_sd::dt::dt_drivers,
    machina_hw_sensor::dt::dt_drivers,
    machina_hw_ssi::dt::dt_drivers,
    machina_hw_storage::dt::dt_drivers,
    machina_hw_timer::dt::dt_drivers,
    machina_hw_usb::dt::dt_drivers,
    machina_hw_virtio::dt::dt_drivers,
    machina_hw_watchdog::dt::dt_drivers,
];

/// A compatible string with the binding of the driver that claims it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompatibleEntry {
    /// The compatible string.
    pub compatible: &'static str,
    /// Description of the device the driver models.
    pub description: &'static str,
    /// Names of the properties the node must carry.
    pub required: Vec<&'static str>,
    /// Names of the properties the node may carry.
    pub optional: Vec<&'static str>,
}

/// Builds the registry holding the drivers of every device crate.
///
/// # Errors
///
/// Returns [`DtError::DuplicateCompatible`] when two drivers claim the same
/// compatible string.
pub fn driver_registry() -> Result<DriverRegistry, DtError> {
    let mut registry = DriverRegistry::new();
    for source in SOURCES {
        registry.add(source())?;
    }
    Ok(registry)
}

/// Lists every claimed compatible string, sorted by compatible, with the
/// binding description and property names of its driver.
pub fn list_compatibles() -> Vec<CompatibleEntry> {
    let mut entries = Vec::new();
    for driver in SOURCES.iter().flat_map(|source| source()) {
        let binding = driver.binding();
        let names = |required: bool| -> Vec<&'static str> {
            binding
                .properties
                .iter()
                .filter(|spec| spec.required == required)
                .map(|spec| spec.name)
                .collect()
        };
        for compatible in binding.compatible {
            entries.push(CompatibleEntry {
                compatible,
                description: binding.description,
                required: names(true),
                optional: names(false),
            });
        }
    }
    entries.sort_by_key(|entry| entry.compatible);
    entries
}
