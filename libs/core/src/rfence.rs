//! Per-vCPU remote fence mailbox for cross-hart SBI RFENCE synchronization.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

type WakeCallback = Arc<dyn Fn() + Send + Sync>;

/// Fence operations requested on a target vCPU.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemoteFenceOps {
    /// Synchronize instruction fetch / translation blocks (`fence.i`).
    pub fence_i: bool,
    /// Flush address-translation caches (`sfence.vma`).
    pub sfence_vma: bool,
}

impl RemoteFenceOps {
    fn merge(&mut self, other: Self) {
        self.fence_i |= other.fence_i;
        self.sfence_vma |= other.sfence_vma;
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        !self.fence_i && !self.sfence_vma
    }
}

struct Inner {
    active: bool,
    req_gen: u64,
    ack_gen: u64,
    pending_ops: RemoteFenceOps,
    wake_cb: Option<WakeCallback>,
}

/// Synchronizes remote fence requests (`fence.i` / `sfence.vma`) between
/// an initiating vCPU and one target vCPU.
///
/// The target vCPU marks itself active while executing and inactive when
/// powered off, paused, or stopped. Requests targeting an inactive vCPU are
/// folded into `pending_ops` and applied before that vCPU executes again, so
/// callers never block on powered-off or exited harts.
pub struct RemoteFenceSlot {
    pending: AtomicBool,
    inner: Mutex<Inner>,
    done_cv: Condvar,
}

impl RemoteFenceSlot {
    /// Creates an inactive remote fence slot.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
            inner: Mutex::new(Inner {
                active: false,
                req_gen: 0,
                ack_gen: 0,
                pending_ops: RemoteFenceOps::default(),
                wake_cb: None,
            }),
            done_cv: Condvar::new(),
        }
    }

    /// Attaches the callback used to interrupt JIT execution and wake WFI
    /// on the target vCPU.
    pub fn attach_waker(&self, wake_cb: WakeCallback) {
        let mut g = self.inner.lock().expect("rfence lock");
        g.wake_cb = Some(wake_cb);
    }

    /// Detaches the wake callback during runtime teardown.
    pub fn detach_waker(&self) {
        let mut g = self.inner.lock().expect("rfence lock");
        g.wake_cb = None;
        g.active = false;
        self.pending.store(false, Ordering::SeqCst);
        self.done_cv.notify_all();
    }

    /// Fast lock-free check for pending fence work on the target vCPU.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }

    /// Marks the target vCPU active and drains any fences requested while it
    /// was inactive. Callers must flush local caches before entering execution
    /// (and apply any returned ops if non-empty).
    pub fn enter_active(&self) -> RemoteFenceOps {
        let mut g = self.inner.lock().expect("rfence lock");
        g.active = true;
        let ops = std::mem::take(&mut g.pending_ops);
        g.ack_gen = g.req_gen;
        self.pending.store(false, Ordering::SeqCst);
        self.done_cv.notify_all();
        ops
    }

    /// Marks the target vCPU inactive (powered off, paused, or stopped) and
    /// wakes any initiating vCPU waiting on it.
    pub fn leave_active(&self) {
        let mut g = self.inner.lock().expect("rfence lock");
        g.active = false;
        self.done_cv.notify_all();
    }

    /// Enqueues `ops` for the target vCPU and returns a completion ticket if
    /// the target is currently active and must be awaited.
    pub fn request(&self, ops: RemoteFenceOps) -> Option<u64> {
        let (ticket, wake_cb) = {
            let mut g = self.inner.lock().expect("rfence lock");
            g.req_gen = g.req_gen.wrapping_add(1);
            g.pending_ops.merge(ops);
            if !g.active {
                return None;
            }
            self.pending.store(true, Ordering::SeqCst);
            (g.req_gen, g.wake_cb.clone())
        };
        if let Some(cb) = wake_cb {
            cb();
        }
        Some(ticket)
    }

    /// Re-fires the wake callback if one is attached.
    pub fn poke(&self) {
        let wake_cb = {
            let g = self.inner.lock().expect("rfence lock");
            g.wake_cb.clone()
        };
        if let Some(cb) = wake_cb {
            cb();
        }
    }

    /// Returns `true` if `ticket` has completed or the target became inactive.
    #[must_use]
    pub fn is_done(&self, ticket: u64) -> bool {
        let g = self.inner.lock().expect("rfence lock");
        !g.active || Self::gen_reached(g.ack_gen, ticket)
    }

    /// Waits up to `timeout` for `ticket` to complete or the target to become
    /// inactive, returning `true` once satisfied.
    pub fn wait_step(&self, ticket: u64, timeout: Duration) -> bool {
        let g = self.inner.lock().expect("rfence lock");
        if !g.active || Self::gen_reached(g.ack_gen, ticket) {
            return true;
        }
        let (g, _) = self
            .done_cv
            .wait_timeout(g, timeout)
            .expect("rfence condvar");
        !g.active || Self::gen_reached(g.ack_gen, ticket)
    }

    /// Executes any pending fence operations on the owning vCPU thread and
    /// acknowledges completion only after `apply` finishes.
    pub fn service<F>(&self, mut apply: F)
    where
        F: FnMut(RemoteFenceOps),
    {
        if !self.pending.load(Ordering::Acquire) {
            return;
        }
        loop {
            let (seen_gen, ops) = {
                let mut g = self.inner.lock().expect("rfence lock");
                if g.ack_gen == g.req_gen {
                    self.pending.store(false, Ordering::SeqCst);
                    return;
                }
                let ops = std::mem::take(&mut g.pending_ops);
                (g.req_gen, ops)
            };
            apply(ops);
            let mut g = self.inner.lock().expect("rfence lock");
            g.ack_gen = seen_gen;
            let more = g.req_gen != seen_gen;
            self.pending.store(more, Ordering::SeqCst);
            self.done_cv.notify_all();
            if !more {
                return;
            }
        }
    }

    const fn gen_reached(ack_gen: u64, ticket: u64) -> bool {
        ack_gen.wrapping_sub(ticket) < (u64::MAX / 2)
    }
}

impl Default for RemoteFenceSlot {
    fn default() -> Self {
        Self::new()
    }
}
