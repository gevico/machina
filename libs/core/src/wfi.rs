// WFI wakeup primitive: Condvar-based notification for
// halted CPU wakeup by device IRQ, timer deadline, or
// manager stop.
//
// All state is protected by a single mutex to prevent
// lost-wakeup races between wake/stop and wait.

use std::sync::{Condvar, Mutex};
use std::time::Instant;

struct WfiState {
    irq_pending: bool,
    stopped: bool,
    /// Set by monitor pause to wake without IRQ.
    monitor_wake: bool,
    /// Nearest machine timer deadline (ACLINT mtimecmp).
    deadline: Option<Instant>,
    /// Nearest supervisor timer deadline (Sstc stimecmp).
    sstc_deadline: Option<Instant>,
}

/// Wakeup signal for WFI (Wait For Interrupt).
///
/// - Device IRQ sinks call `wake()` to unblock WFI.
/// - Timer code calls `set_deadline()` + `wake()` when
///   mtimecmp changes.
/// - CpuManager calls `stop()` to force-unblock WFI.
/// - `wait()` blocks until IRQ, deadline, or stop.
pub struct WfiWaker {
    state: Mutex<WfiState>,
    cv: Condvar,
}

impl WfiWaker {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(WfiState {
                irq_pending: false,
                stopped: false,
                monitor_wake: false,
                deadline: None,
                sstc_deadline: None,
            }),
            cv: Condvar::new(),
        }
    }

    /// Wake halted CPU (device IRQ arrived).
    pub fn wake(&self) {
        let mut s =
            self.state.lock().expect("WFI state mutex poisoned in wake");
        s.irq_pending = true;
        self.cv.notify_all();
    }

    /// Wake for monitor pause (no spurious IRQ).
    pub fn monitor_wake(&self) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in monitor_wake");
        s.monitor_wake = true;
        self.cv.notify_all();
    }

    /// Clear latched monitor_wake flag. Called after
    /// monitor cont to prevent a stale flag from
    /// waking a future WFI.
    pub fn clear_monitor_wake(&self) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in clear_monitor_wake");
        s.monitor_wake = false;
    }

    /// Force-unblock any waiting CPU (manager stop).
    pub fn stop(&self) {
        let mut s =
            self.state.lock().expect("WFI state mutex poisoned in stop");
        s.stopped = true;
        self.cv.notify_all();
    }

    /// Re-arm this waker across guest reboot/reset so subsequent WFI
    /// instructions wait normally instead of returning stopped immediately.
    pub fn reset(&self) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in reset");
        s.irq_pending = false;
        s.stopped = false;
        s.monitor_wake = false;
        s.deadline = None;
        s.sstc_deadline = None;
    }

    /// Wake waiting CPUs transiently (e.g. for `run_gate` pause or
    /// `power_off`) without latching `irq_pending` or permanently
    /// setting `stopped`.
    pub fn notify(&self) {
        let _s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in notify");
        self.cv.notify_all();
    }

    /// Set the nearest timer deadline. Notifies the
    /// condvar so an ongoing wait() recalculates its
    /// timeout, but does NOT set irq_pending.
    pub fn set_deadline(&self, deadline: Instant) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in set_deadline");
        s.deadline = Some(deadline);
        self.cv.notify_all();
    }

    /// Clear the timer deadline.
    pub fn clear_deadline(&self) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in clear_deadline");
        s.deadline = None;
    }

    /// Set the supervisor Sstc timer deadline without clobbering ACLINT.
    pub fn set_sstc_deadline(&self, deadline: Instant) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in set_sstc_deadline");
        s.sstc_deadline = Some(deadline);
        self.cv.notify_all();
    }

    /// Clear the supervisor Sstc timer deadline.
    pub fn clear_sstc_deadline(&self) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in clear_sstc_deadline");
        s.sstc_deadline = None;
    }

    /// Block until woken by `wake()`, `stop()`,
    /// `monitor_wake()`, or timer deadline expiry.
    /// Returns true if woken by IRQ or timer, false if
    /// stopped.
    pub fn wait(&self) -> bool {
        self.wait_until(|| false)
    }

    /// Block until woken by `wake()`, `stop()`, `monitor_wake()`,
    /// timer deadline expiry, or `should_abort()` returning true.
    /// Returns true if woken by IRQ, timer, or monitor wake; false if
    /// stopped or aborted by `should_abort`.
    pub fn wait_until<F>(&self, should_abort: F) -> bool
    where
        F: Fn() -> bool,
    {
        let mut s =
            self.state.lock().expect("WFI state mutex poisoned in wait");
        loop {
            if s.irq_pending {
                s.irq_pending = false;
                return true;
            }
            if s.stopped || should_abort() {
                return false;
            }
            if s.monitor_wake {
                s.monitor_wake = false;
                // Return true (woken) but the exec
                // loop's WFI handler will see that
                // check_monitor_pause returns true,
                // parking at the barrier instead of
                // continuing past WFI.
                return true;
            }
            let nearest = match (s.deadline, s.sstc_deadline) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            if let Some(deadline) = nearest {
                let now = Instant::now();
                if now >= deadline {
                    if s.deadline.is_some_and(|d| now >= d) {
                        s.deadline = None;
                    }
                    if s.sstc_deadline.is_some_and(|d| now >= d) {
                        s.sstc_deadline = None;
                    }
                    return true;
                }
                let remaining = deadline - now;
                let (new_s, result) = self
                    .cv
                    .wait_timeout(s, remaining)
                    .expect("WFI condvar wait_timeout failed (mutex poisoned)");
                s = new_s;
                if result.timed_out() {
                    let after = Instant::now();
                    if s.deadline.is_some_and(|d| after >= d) {
                        s.deadline = None;
                    }
                    if s.sstc_deadline.is_some_and(|d| after >= d) {
                        s.sstc_deadline = None;
                    }
                    return true;
                }
            } else {
                s = self
                    .cv
                    .wait(s)
                    .expect("WFI condvar wait failed (mutex poisoned)");
            }
        }
    }
}

impl Default for WfiWaker {
    fn default() -> Self {
        Self::new()
    }
}
