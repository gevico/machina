// WFI wakeup primitive: Condvar based notification for
// halted CPU wakeup by device IRQ, timer deadline, or
// manager stop.
//
// All state is protected by a single mutex to prevent
// lost wakeup races between wake or stop and wait.

use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use crate::vtime::VirtualClock;

/// Wake hook invoked outside internal locks when a WFI wakeup occurs.
pub type WfiWakeHook = Arc<dyn Fn() + Send + Sync>;

struct WfiState {
    irq_pending: bool,
    stopped: bool,
    /// Set by monitor pause to wake without IRQ.
    monitor_wake: bool,
    /// Nearest machine timer deadline (ACLINT mtimecmp) in host mode.
    deadline: Option<Instant>,
    /// Nearest supervisor timer deadline (Sstc stimecmp) in host mode.
    sstc_deadline: Option<Instant>,
    /// Optional deterministic virtual clock attached to this waker.
    vclock: Option<Arc<VirtualClock>>,
    /// Nearest machine timer deadline in virtual picoseconds.
    v_deadline_ps: Option<u128>,
    /// Nearest supervisor Sstc timer deadline in virtual picoseconds.
    v_sstc_deadline_ps: Option<u128>,
    /// Optional external wake hook (for example to wake a QuantumScheduler).
    wake_hook: Option<WfiWakeHook>,
}

/// Wakeup signal for WFI (Wait For Interrupt).
///
/// * Device IRQ sinks call `wake()` to unblock WFI.
/// * Timer code calls `set_deadline()` and `wake()` when mtimecmp changes.
/// * CpuManager calls `stop()` to force unblock WFI.
/// * `wait()` blocks until IRQ, deadline, or stop.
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
                vclock: None,
                v_deadline_ps: None,
                v_sstc_deadline_ps: None,
                wake_hook: None,
            }),
            cv: Condvar::new(),
        }
    }

    /// Attach or clear an external wake hook invoked outside internal locks
    /// whenever `wake`, `monitor_wake`, `notify`, or `stop` fires.
    pub fn set_wake_hook(&self, hook: Option<WfiWakeHook>) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in set_wake_hook");
        s.wake_hook = hook;
    }

    /// Wake halted CPU (device IRQ arrived).
    pub fn wake(&self) {
        let hook = {
            let mut s =
                self.state.lock().expect("WFI state mutex poisoned in wake");
            s.irq_pending = true;
            self.cv.notify_all();
            s.wake_hook.clone()
        };
        if let Some(cb) = hook {
            cb();
        }
    }

    /// Wake for monitor pause (no spurious IRQ).
    pub fn monitor_wake(&self) {
        let hook = {
            let mut s = self
                .state
                .lock()
                .expect("WFI state mutex poisoned in monitor_wake");
            s.monitor_wake = true;
            self.cv.notify_all();
            s.wake_hook.clone()
        };
        if let Some(cb) = hook {
            cb();
        }
    }

    /// Clear latched monitor_wake flag. Called after monitor cont to prevent a
    /// stale flag from waking a future WFI.
    pub fn clear_monitor_wake(&self) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in clear_monitor_wake");
        s.monitor_wake = false;
    }

    /// Force unblock any waiting CPU (manager stop).
    pub fn stop(&self) {
        let hook = {
            let mut s =
                self.state.lock().expect("WFI state mutex poisoned in stop");
            s.stopped = true;
            self.cv.notify_all();
            s.wake_hook.clone()
        };
        if let Some(cb) = hook {
            cb();
        }
    }

    /// Rearm this waker across guest reboot or reset so subsequent WFI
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
        s.v_deadline_ps = None;
        s.v_sstc_deadline_ps = None;
    }

    /// Wake waiting CPUs transiently (for example for `run_gate` pause or
    /// `power_off`) without latching `irq_pending` or permanently setting
    /// `stopped`.
    pub fn notify(&self) {
        let hook = {
            let s = self
                .state
                .lock()
                .expect("WFI state mutex poisoned in notify");
            self.cv.notify_all();
            s.wake_hook.clone()
        };
        if let Some(cb) = hook {
            cb();
        }
    }

    /// Set the nearest host timer deadline. Notifies the condvar so an ongoing
    /// `wait()` recalculates its timeout, without setting `irq_pending`.
    pub fn set_deadline(&self, deadline: Instant) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in set_deadline");
        s.deadline = Some(deadline);
        self.cv.notify_all();
    }

    /// Clear the host timer deadline.
    pub fn clear_deadline(&self) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in clear_deadline");
        s.deadline = None;
    }

    /// Set the supervisor Sstc host timer deadline without clobbering ACLINT.
    pub fn set_sstc_deadline(&self, deadline: Instant) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in set_sstc_deadline");
        s.sstc_deadline = Some(deadline);
        self.cv.notify_all();
    }

    /// Clear the supervisor Sstc host timer deadline.
    pub fn clear_sstc_deadline(&self) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in clear_sstc_deadline");
        s.sstc_deadline = None;
    }

    /// Attach a virtual clock so WFI deadlines are evaluated in picoseconds.
    pub fn set_virtual_clock(&self, clock: Arc<VirtualClock>) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in set_virtual_clock");
        s.vclock = Some(clock);
        self.cv.notify_all();
    }

    /// Detach any attached virtual clock and clear virtual timer deadlines so
    /// subsequent WFI waits evaluate host clock deadlines normally.
    pub fn clear_virtual_clock(&self) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in clear_virtual_clock");
        s.vclock = None;
        s.v_deadline_ps = None;
        s.v_sstc_deadline_ps = None;
        self.cv.notify_all();
    }

    /// Return the attached virtual clock, if any.
    pub fn virtual_clock(&self) -> Option<Arc<VirtualClock>> {
        let s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in virtual_clock");
        s.vclock.clone()
    }

    /// Set the machine timer deadline in virtual picoseconds.
    pub fn set_virtual_deadline_ps(&self, at_ps: u128) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in set_virtual_deadline_ps");
        s.v_deadline_ps = Some(at_ps);
        self.cv.notify_all();
    }

    /// Clear the machine timer virtual picosecond deadline.
    pub fn clear_virtual_deadline(&self) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in clear_virtual_deadline");
        s.v_deadline_ps = None;
    }

    /// Set the supervisor Sstc timer deadline in virtual picoseconds.
    pub fn set_virtual_sstc_deadline_ps(&self, at_ps: u128) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in set_virtual_sstc_deadline_ps");
        s.v_sstc_deadline_ps = Some(at_ps);
        self.cv.notify_all();
    }

    /// Clear the supervisor Sstc timer virtual picosecond deadline.
    pub fn clear_virtual_sstc_deadline(&self) {
        let mut s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in clear_virtual_sstc_deadline");
        s.v_sstc_deadline_ps = None;
    }

    /// Return the earliest armed virtual picosecond deadline, if any.
    pub fn nearest_virtual_deadline_ps(&self) -> Option<u128> {
        let s = self
            .state
            .lock()
            .expect("WFI state mutex poisoned in nearest_virtual_deadline_ps");
        Self::nearest_virtual_deadline_locked(&s)
    }

    fn nearest_virtual_deadline_locked(s: &WfiState) -> Option<u128> {
        match (s.v_deadline_ps, s.v_sstc_deadline_ps) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Block until woken by `wake()`, `stop()`, `monitor_wake()`, or timer
    /// deadline expiry. Returns `true` if woken by IRQ or timer, `false` if
    /// stopped.
    pub fn wait(&self) -> bool {
        self.wait_until(|| false)
    }

    /// Block until woken by `wake()`, `stop()`, `monitor_wake()`, timer
    /// deadline expiry, or `should_abort()` returning `true`. Returns `true`
    /// if woken by IRQ, timer, or monitor wake; `false` if stopped or aborted.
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
                // Return true so the exec loop WFI handler observes monitor
                // pause and parks at the barrier instead of continuing.
                return true;
            }
            if let Some(ref vc) = s.vclock {
                if let Some(deadline_ps) =
                    Self::nearest_virtual_deadline_locked(&s)
                {
                    let now_ps = vc.now_ps();
                    if now_ps >= deadline_ps {
                        if s.v_deadline_ps.is_some_and(|d| now_ps >= d) {
                            s.v_deadline_ps = None;
                        }
                        if s.v_sstc_deadline_ps.is_some_and(|d| now_ps >= d) {
                            s.v_sstc_deadline_ps = None;
                        }
                        return true;
                    }
                }
                s = self
                    .cv
                    .wait(s)
                    .expect("WFI condvar wait failed (mutex poisoned)");
                continue;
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
