//! Architecture-neutral CPU reset/power controller (`machina,cpu-reset-ctrl`).
//!
//! Allows any guest cluster (for example a RISC-V boot core) to release or
//! park target CPUs listed in its `cpus = <&cpuA &cpuB ...>` property.
//!
//! Register map (32-bit little-endian MMIO):
//! - `0x00` `CPU_SEL`: index into the `cpus` phandle list.
//! - `0x04` `ENTRY_LO`: low 32 bits of the entry PC for the selected CPU.
//! - `0x08` `ENTRY_HI`: high 32 bits of the entry PC for the selected CPU.
//! - `0x0C` `CTRL`: write `1` to power on at `(ENTRY_HI << 32) | ENTRY_LO`,
//!   write `0` to power off; read returns `1` if powered on, `0` otherwise.

use std::sync::{Arc, Mutex};

use machina_hw_core::bus::SysBusDeviceState;
use machina_hw_core::dt::CpuResetSlot;
use machina_memory::region::MmioOps;

/// Minimum MMIO window size in bytes.
pub const CPU_RESET_CTRL_SIZE: u64 = 0x10;

const REG_CPU_SEL: u64 = 0x00;
const REG_ENTRY_LO: u64 = 0x04;
const REG_ENTRY_HI: u64 = 0x08;
const REG_CTRL: u64 = 0x0c;

struct CpuResetCtrlInner {
    cpu_sel: u32,
    entry_lo: Vec<u32>,
    entry_hi: Vec<u32>,
}

/// MMIO controller driving [`CpuResetSlot`] handles for one or more CPUs.
#[derive(machina_hw_core::SysBusDevice)]
#[mom(state = device, lock = "parking_lot")]
pub struct CpuResetCtrl {
    device: parking_lot::Mutex<SysBusDeviceState>,
    slots: Vec<Option<Arc<CpuResetSlot>>>,
    inner: Mutex<CpuResetCtrlInner>,
}

impl CpuResetCtrl {
    /// Creates a new CPU reset controller for `slots` (indexed by `CPU_SEL`).
    #[must_use]
    pub fn new_named(
        local_id: &str,
        slots: Vec<Option<Arc<CpuResetSlot>>>,
    ) -> Arc<Self> {
        let count = slots.len();
        Arc::new(Self {
            device: parking_lot::Mutex::new(SysBusDeviceState::new(local_id)),
            slots,
            inner: Mutex::new(CpuResetCtrlInner {
                cpu_sel: 0,
                entry_lo: vec![0; count],
                entry_hi: vec![0; count],
            }),
        })
    }

    /// Resets register state to power-on defaults.
    pub fn reset_runtime(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.cpu_sel = 0;
        inner.entry_lo.fill(0);
        inner.entry_hi.fill(0);
    }

    /// Returns the number of CPU slots managed by this controller.
    #[must_use]
    pub fn cpu_count(&self) -> usize {
        self.slots.len()
    }
}

/// `MmioOps` adapter for [`CpuResetCtrl`].
pub struct CpuResetCtrlMmio(pub Arc<CpuResetCtrl>);

impl MmioOps for CpuResetCtrlMmio {
    fn read(&self, offset: u64, size: u32) -> u64 {
        if size != 4 || !offset.is_multiple_of(4) {
            return 0;
        }
        let inner = self.0.inner.lock().unwrap();
        let idx = inner.cpu_sel as usize;
        match offset {
            REG_CPU_SEL => u64::from(inner.cpu_sel),
            REG_ENTRY_LO => {
                u64::from(inner.entry_lo.get(idx).copied().unwrap_or(0))
            }
            REG_ENTRY_HI => {
                u64::from(inner.entry_hi.get(idx).copied().unwrap_or(0))
            }
            REG_CTRL => {
                let slot = self.0.slots.get(idx).and_then(|s| s.clone());
                drop(inner);
                u64::from(slot.is_some_and(|s| s.is_powered_on()))
            }
            _ => 0,
        }
    }

    fn write(&self, offset: u64, size: u32, val: u64) {
        if size != 4 || !offset.is_multiple_of(4) {
            return;
        }
        let mut inner = self.0.inner.lock().unwrap();
        let idx = inner.cpu_sel as usize;
        match offset {
            REG_CPU_SEL => {
                inner.cpu_sel = val as u32;
            }
            REG_ENTRY_LO => {
                if let Some(slot) = inner.entry_lo.get_mut(idx) {
                    *slot = val as u32;
                }
            }
            REG_ENTRY_HI => {
                if let Some(slot) = inner.entry_hi.get_mut(idx) {
                    *slot = val as u32;
                }
            }
            REG_CTRL => {
                let Some(Some(slot)) = self.0.slots.get(idx).cloned() else {
                    return;
                };
                let entry_pc = (u64::from(inner.entry_hi[idx]) << 32)
                    | u64::from(inner.entry_lo[idx]);
                drop(inner);
                if val & 1 != 0 {
                    slot.power_on(entry_pc);
                } else {
                    slot.power_off();
                }
            }
            _ => {}
        }
    }
}
