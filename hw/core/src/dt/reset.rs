//! Cross-cluster CPU power/reset control bridge for devicetree devices.
//!
//! CPU devicetree devices expose a [`CpuResetSlot`] via
//! [`DtDevice::cpu_reset_slot`](super::DtDevice::cpu_reset_slot). Platform
//! runtimes attach a live [`CpuResetTarget`] (wrapping the vCPU's
//! `CpuPowerState`) before execution begins and detach it during teardown,
//! allowing architecture-neutral controllers like `machina,cpu-reset-ctrl`
//! to power on or park CPUs across heterogeneous clusters without depending
//! on execution engine crates.

use std::sync::{Arc, Mutex};

/// Runtime power/reset endpoint for one enabled CPU.
pub trait CpuResetTarget: Send + Sync {
    /// Power the CPU on and begin execution at `entry_pc`.
    fn power_on(&self, entry_pc: u64);

    /// Atomically transition a powered-off CPU to powered-on with an entry PC
    /// and opaque argument (for SBI HSM `HART_START`). Returns `false` if the
    /// CPU is already powered on.
    fn try_power_on_with_arg(&self, entry_pc: u64, _opaque: u64) -> bool {
        if self.is_powered_on() {
            return false;
        }
        self.power_on(entry_pc);
        true
    }

    /// Park the CPU in powered-off wait state.
    fn power_off(&self);

    /// Returns whether the CPU is currently powered on.
    fn is_powered_on(&self) -> bool;
}

/// Shareable slot owned by a probed CPU device and referenced by reset
/// controllers such as `machina,cpu-reset-ctrl`.
#[derive(Default)]
pub struct CpuResetSlot {
    target: Mutex<Option<Arc<dyn CpuResetTarget>>>,
}

impl CpuResetSlot {
    /// Creates an empty slot with no runtime target attached.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Attaches the live runtime target before CPU threads start.
    pub fn attach(&self, target: Arc<dyn CpuResetTarget>) {
        *self.target.lock().expect("CpuResetSlot mutex poisoned") =
            Some(target);
    }

    /// Detaches the runtime target during runtime teardown.
    pub fn detach(&self) {
        *self.target.lock().expect("CpuResetSlot mutex poisoned") = None;
    }

    /// Powers on the attached target at `entry_pc`, if attached.
    pub fn power_on(&self, entry_pc: u64) {
        let target = self
            .target
            .lock()
            .expect("CpuResetSlot mutex poisoned")
            .clone();
        if let Some(target) = target {
            target.power_on(entry_pc);
        }
    }

    /// Atomically powers on a powered-off attached target with `(entry_pc,
    /// opaque)`, returning `false` if detached or already powered on.
    #[must_use]
    pub fn try_power_on_with_arg(&self, entry_pc: u64, opaque: u64) -> bool {
        let target = self
            .target
            .lock()
            .expect("CpuResetSlot mutex poisoned")
            .clone();
        target.is_some_and(|t| t.try_power_on_with_arg(entry_pc, opaque))
    }

    /// Powers off the attached target, if attached.
    pub fn power_off(&self) {
        let target = self
            .target
            .lock()
            .expect("CpuResetSlot mutex poisoned")
            .clone();
        if let Some(target) = target {
            target.power_off();
        }
    }

    /// Returns whether an attached target is currently powered on.
    #[must_use]
    pub fn is_powered_on(&self) -> bool {
        let target = self
            .target
            .lock()
            .expect("CpuResetSlot mutex poisoned")
            .clone();
        target.is_some_and(|t| t.is_powered_on())
    }
}
