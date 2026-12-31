//! Safe cross-thread exit-request flag bound to an inline CPU `AtomicI32`.
//!
//! JIT-generated `goto_tb` loops poll an inline `neg_align: AtomicI32` inside
//! the guest CPU struct with a single load. `ExitFlagSlot` lets external
//! devices (timers, monitor, GDB, stop signals) request an exit through a safe
//! `Arc`-backed handle without ever storing raw pointers outside `accel`:
//! the inline `AtomicI32` is bound only for the duration of a `cpu_exec_loop`
//! call (while `&mut C` is pinned by the exclusive borrow) and unbound via an
//! RAII guard before the loop returns.

use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

struct ExitFlagInner {
    pending: AtomicBool,
    target: Mutex<Option<NonNull<AtomicI32>>>,
}

// SAFETY: `NonNull<AtomicI32>` points to a `Sync` `AtomicI32` accessed only
// under `target` mutex while the owning CPU is exclusively borrowed in
// `cpu_exec_loop`, and cleared before the borrow ends.
unsafe impl Send for ExitFlagInner {}
unsafe impl Sync for ExitFlagInner {}

/// Shareable handle that signals an execution-loop exit request.
#[derive(Clone, Default)]
pub struct ExitFlagSlot {
    inner: Arc<ExitFlagInner>,
}

impl Default for ExitFlagInner {
    fn default() -> Self {
        Self {
            pending: AtomicBool::new(false),
            target: Mutex::new(None),
        }
    }
}

impl ExitFlagSlot {
    /// Create a new unbound exit-flag slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Request the owning CPU to break out of chained `goto_tb` loops.
    ///
    /// Safe to call before, during, or after execution even if the CPU has
    /// moved or been dropped.
    pub fn request_exit(&self) {
        let guard = self.inner.target.lock().expect("exit_flag target lock");
        if let Some(ptr) = *guard {
            // SAFETY: `ptr` was bound by `ExitFlagGuard` for an active
            // `&AtomicI32` and cannot be invalidated until this mutex is
            // released and `ExitFlagGuard::drop` clears `*guard = None`.
            unsafe { ptr.as_ref().store(-1, Ordering::SeqCst) };
        } else {
            self.inner.pending.store(true, Ordering::Release);
        }
    }

    /// Create a shareable closure invoking [`Self::request_exit`].
    #[must_use]
    pub fn callback(&self) -> Arc<dyn Fn() + Send + Sync> {
        let slot = self.clone();
        Arc::new(move || slot.request_exit())
    }

    /// Returns whether an unbound exit request is currently latched.
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.inner.pending.load(Ordering::Acquire)
    }

    /// Bind this slot to a raw `AtomicI32` pointer for the lifetime of the
    /// returned guard.
    ///
    /// # Safety
    /// `flag` must point to a live, pinned `AtomicI32` that is not moved or
    /// dropped until the returned [`ExitFlagGuard`] is dropped.
    pub(crate) unsafe fn bind_raw(
        &self,
        flag: NonNull<AtomicI32>,
    ) -> ExitFlagGuard {
        let mut guard =
            self.inner.target.lock().expect("exit_flag target lock");
        *guard = Some(flag);
        if self.inner.pending.swap(false, Ordering::AcqRel) {
            flag.as_ref().store(-1, Ordering::SeqCst);
        }
        ExitFlagGuard {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// RAII guard that unbinds the target `AtomicI32` on drop.
pub(crate) struct ExitFlagGuard {
    inner: Arc<ExitFlagInner>,
}

impl Drop for ExitFlagGuard {
    fn drop(&mut self) {
        let mut guard =
            self.inner.target.lock().expect("exit_flag target lock");
        *guard = None;
    }
}
