//! Configurable fault injection MMIO stub device.

use std::collections::BTreeMap;
use std::sync::Arc;

use machina_hw_core::bus::SysBusDeviceState;
use machina_hw_core::regbank::{
    FieldAccess, RegWidth, RegisterBank, RegisterSpec,
};
use machina_memory::region::{MemoryRegion, MmioOps};

/// Default read value returned by a fault stub when no write override exists.
pub const DEFAULT_FAULT_READ_VALUE: u32 = 0xffff_ffff;

const BANK_REG_NAMES: [&str; 16] = [
    "REG0", "REG1", "REG2", "REG3", "REG4", "REG5", "REG6", "REG7", "REG8",
    "REG9", "REG10", "REG11", "REG12", "REG13", "REG14", "REG15",
];

/// Configuration controlling how [`FaultStubDevice`] responds to MMIO traffic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultStubConfig {
    /// Fixed value returned on reads unless overridden by a prior write.
    pub read_value: u32,
    /// When true, reads always return `read_value` even after writes.
    pub sticky_read: bool,
    /// When true, writes are counted and recorded but never stored.
    pub ignore_writes: bool,
    /// When true, every read and write emits a register diagnostic event.
    pub log_access: bool,
}

impl Default for FaultStubConfig {
    fn default() -> Self {
        Self {
            read_value: DEFAULT_FAULT_READ_VALUE,
            sticky_read: false,
            ignore_writes: false,
            log_access: true,
        }
    }
}

struct FaultStubState {
    bank: RegisterBank,
    overrides: BTreeMap<u64, u64>,
    read_count: u64,
    write_count: u64,
    last_write: Option<(u64, u64)>,
}

impl FaultStubState {
    fn new(name: &str, config: FaultStubConfig) -> Self {
        let access = if config.ignore_writes {
            FieldAccess::Ro
        } else {
            FieldAccess::Rw
        };
        let reset = u64::from(config.read_value);
        let specs = BANK_REG_NAMES
            .iter()
            .enumerate()
            .map(|(idx, reg_name)| {
                RegisterSpec::new(reg_name, (idx as u64) * 4, RegWidth::U32)
                    .reset(reset)
                    .access(access)
                    .allow_sizes(&[1, 2, 4, 8])
            })
            .collect();
        Self {
            bank: RegisterBank::new(name, specs),
            overrides: BTreeMap::new(),
            read_count: 0,
            write_count: 0,
            last_write: None,
        }
    }

    fn reset(&mut self) {
        self.bank.reset();
        self.overrides.clear();
        self.read_count = 0;
        self.write_count = 0;
        self.last_write = None;
    }
}

/// MMIO fault injection stub that can replace any board device via overlay.
#[derive(machina_hw_core::SysBusDevice)]
#[mom(state = state, lock = "parking_lot")]
pub struct FaultStubDevice {
    state: parking_lot::Mutex<SysBusDeviceState>,
    name: String,
    size: u64,
    config: FaultStubConfig,
    inner: parking_lot::Mutex<FaultStubState>,
}

impl FaultStubDevice {
    /// Creates a new fault stub device with `name`, MMIO `size`, and `config`.
    #[must_use]
    pub fn new(name: &str, size: u64, config: FaultStubConfig) -> Arc<Self> {
        Arc::new(Self {
            state: parking_lot::Mutex::new(SysBusDeviceState::new(name)),
            name: name.to_string(),
            size,
            config,
            inner: parking_lot::Mutex::new(FaultStubState::new(name, config)),
        })
    }

    /// Returns the configured device name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the configured MMIO region size in bytes.
    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// Returns the active fault stub configuration.
    #[must_use]
    pub const fn config(&self) -> FaultStubConfig {
        self.config
    }

    /// Returns the total number of MMIO reads observed since creation or reset.
    #[must_use]
    pub fn read_count(&self) -> u64 {
        self.inner.lock().read_count
    }

    /// Returns the total number of MMIO writes observed since reset.
    #[must_use]
    pub fn write_count(&self) -> u64 {
        self.inner.lock().write_count
    }

    /// Returns `(offset, value)` of the most recent MMIO write, if any.
    #[must_use]
    pub fn last_write(&self) -> Option<(u64, u64)> {
        self.inner.lock().last_write
    }

    /// Builds an MMIO [`MemoryRegion`] backed by this fault stub device.
    #[must_use]
    pub fn memory_region(self: &Arc<Self>) -> MemoryRegion {
        MemoryRegion::io(
            &self.name,
            self.size,
            Arc::new(FaultStubMmio(Arc::clone(self))),
        )
    }

    /// Restores registers, overrides, and access counters to reset state.
    pub fn reset_runtime(&self) {
        self.inner.lock().reset();
    }

    /// Handles a guest MMIO read at `offset` with access width `size`.
    pub fn do_read(&self, offset: u64, size: u32) -> u64 {
        let mask = access_mask(size);
        let default_val = u64::from(self.config.read_value) & mask;
        let val = {
            let mut inner = self.inner.lock();
            inner.read_count += 1;
            if self.config.sticky_read {
                default_val
            } else if inner.bank.has_offset(offset) {
                inner.bank.read(offset, size).unwrap_or(default_val)
            } else {
                inner
                    .overrides
                    .get(&offset)
                    .map_or(default_val, |&stored| stored & mask)
            }
        };

        if self.config.log_access {
            machina_util::trace::trace_reg_diag(
                &self.name,
                offset,
                size,
                val,
                false,
                "fault_stub",
            );
        }
        val
    }

    /// Handles a guest MMIO write at `offset` with access width `size`.
    pub fn do_write(&self, offset: u64, size: u32, val: u64) {
        let mask = access_mask(size);
        {
            let mut inner = self.inner.lock();
            inner.write_count += 1;
            inner.last_write = Some((offset, val));
            if !self.config.ignore_writes {
                if inner.bank.has_offset(offset) {
                    let _ = inner.bank.write(offset, size, val);
                } else {
                    inner.overrides.insert(offset, val & mask);
                }
            }
        }

        if self.config.log_access {
            machina_util::trace::trace_reg_diag(
                &self.name,
                offset,
                size,
                val,
                true,
                "fault_stub",
            );
        }
    }
}

/// [`MmioOps`] adapter forwarding MMIO accesses to a [`FaultStubDevice`].
pub struct FaultStubMmio(pub Arc<FaultStubDevice>);

impl MmioOps for FaultStubMmio {
    fn read(&self, offset: u64, size: u32) -> u64 {
        self.0.do_read(offset, size)
    }

    fn write(&self, offset: u64, size: u32, val: u64) {
        self.0.do_write(offset, size, val);
    }
}

const fn access_mask(size: u32) -> u64 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        4 => 0xffff_ffff,
        _ => u64::MAX,
    }
}
