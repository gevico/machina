//! Safe heap-pinned cross-thread exit-request flag.
//!
//! JIT-generated `goto_tb` loops and self-loop back-edges load the address of
//! this `Arc<AtomicI32>` from the CPU struct and poll the flag atomically.
//! Because the `AtomicI32` lives in its own heap allocation outside the CPU
//! struct, cross-thread writers never alias an `&mut Cpu` borrow and remain
//! valid even if the CPU struct moves.

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

/// Shareable handle to a heap-pinned atomic exit-request flag.
#[derive(Clone, Default)]
pub struct ExitFlagSlot {
    flag: Arc<AtomicI32>,
}

impl ExitFlagSlot {
    /// Create a new exit-flag slot initialized to `0` (not requested).
    #[must_use]
    pub fn new() -> Self {
        Self {
            flag: Arc::new(AtomicI32::new(0)),
        }
    }

    /// Request the owning CPU to break out of chained `goto_tb` loops.
    pub fn request_exit(&self) {
        self.flag.store(-1, Ordering::SeqCst);
    }

    /// Clear any pending exit request.
    pub fn reset(&self) {
        self.flag.store(0, Ordering::SeqCst);
    }

    /// Returns whether an exit request is currently latched.
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.flag.load(Ordering::Acquire) < 0
    }

    /// Create a shareable closure invoking [`Self::request_exit`].
    #[must_use]
    pub fn callback(&self) -> Arc<dyn Fn() + Send + Sync> {
        let slot = self.clone();
        Arc::new(move || slot.request_exit())
    }

    /// Stable host address of the underlying heap-pinned `AtomicI32` for JIT
    /// indirect polling (`exit_flag_ptr_off`).
    #[must_use]
    pub fn as_addr(&self) -> u64 {
        Arc::as_ptr(&self.flag) as u64
    }
}
