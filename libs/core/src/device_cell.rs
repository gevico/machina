// Interior-mutable cell types for device state.
// Provides per-device locking granularity instead of
// wrapping entire device in Mutex.

// ---- DeviceCell<T>: for Copy scalars ----

/// Thread-safe interior-mutable cell for `Copy` device register values.
pub struct DeviceCell<T: Copy> {
    value: parking_lot::Mutex<T>,
}

impl<T: Copy> DeviceCell<T> {
    pub const fn new(val: T) -> Self {
        Self {
            value: parking_lot::Mutex::new(val),
        }
    }

    pub fn get(&self) -> T {
        *self.value.lock()
    }

    pub fn set(&self, val: T) {
        *self.value.lock() = val;
    }
}

// ---- DeviceRefCell<T>: for complex mutable state ----

/// Lightweight mutex wrapper for complex device state.
/// Uses parking_lot::Mutex (no poisoning, 1 byte,
/// zero-cost uncontended).
pub struct DeviceRefCell<T> {
    inner: parking_lot::Mutex<T>,
}

impl<T> DeviceRefCell<T> {
    pub fn new(val: T) -> Self {
        Self {
            inner: parking_lot::Mutex::new(val),
        }
    }

    pub fn borrow(&self) -> parking_lot::MutexGuard<'_, T> {
        self.inner.lock()
    }

    pub fn try_borrow(&self) -> Option<parking_lot::MutexGuard<'_, T>> {
        self.inner.try_lock()
    }
}

impl<T: Default> Default for DeviceRefCell<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

// ---- DeviceRegs<T>: for guest-visible register banks ----

/// Interior-mutable container for guest-visible device registers.
///
/// Device models should keep register banks private and expose register
/// behavior through MMIO or bus callbacks instead of returning raw register
/// references to callers. This mirrors Rust-in-QEMU's BqlRefCell register
/// pattern while using Machina's per-device locking primitive.
// COUPLED: scripts/gdb/helper/layout.py, scripts/gdb/helper/printers.py
pub struct DeviceRegs<T> {
    inner: DeviceRefCell<T>,
}

impl<T> DeviceRegs<T> {
    pub fn new(regs: T) -> Self {
        Self {
            inner: DeviceRefCell::new(regs),
        }
    }

    pub fn borrow(&self) -> parking_lot::MutexGuard<'_, T> {
        self.inner.borrow()
    }

    pub fn borrow_mut(&self) -> parking_lot::MutexGuard<'_, T> {
        self.inner.borrow()
    }

    pub fn lock(&self) -> parking_lot::MutexGuard<'_, T> {
        self.inner.borrow()
    }

    pub fn try_borrow(&self) -> Option<parking_lot::MutexGuard<'_, T>> {
        self.inner.try_borrow()
    }
}

impl<T: Default> Default for DeviceRegs<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}
