// Per-vCPU power state and cluster/multi-cluster stop coordination.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// Callback type invoked to break JIT `goto_tb` chains or wake blocked vCPUs.
pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

/// Outcome returned by [`CpuPowerState::wait_until_powered_on`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerWaitOutcome {
    /// The vCPU is powered on and ready to run. When `entry_pc` is `Some(pc)`,
    /// the vCPU must set its PC to `pc` before entering the execution loop;
    /// `opaque` is `Some(arg)` for SBI HSM starts that reset S-mode state.
    Run {
        entry_pc: Option<u64>,
        opaque: Option<u64>,
    },
    /// A transient `run_gate` pause (e.g. for `BufferFull` TB flush) woke the
    /// waiting vCPU without stopping the machine.
    Paused,
    /// Global shutdown or power-state stop was requested while waiting.
    Stopped,
}

struct PowerInner {
    powered_on: bool,
    stopped: bool,
    pending_entry_pc: Option<u64>,
    pending_opaque: Option<u64>,
}

struct RuntimeWakeHook {
    exit_request: WakeCallback,
    wake_wfi: WakeCallback,
}

/// Shareable per-vCPU power state separating "enabled" (vCPU thread exists)
/// from "powered on" (executing guest instructions).
///
/// A powered-off vCPU thread blocks on an internal [`Condvar`] instead of
/// busy-spinning. External controllers (such as `machina,cpu-reset-ctrl` or
/// SBI HSM) share an `Arc<CpuPowerState>` to release or park any vCPU.
pub struct CpuPowerState {
    powered_on_fast: AtomicBool,
    has_pending_entry: AtomicBool,
    inner: Mutex<PowerInner>,
    cv: Condvar,
    runtime_hook: Mutex<Option<RuntimeWakeHook>>,
}

impl CpuPowerState {
    /// Create a power state starting either powered on (`true`) or powered off
    /// (`false`).
    #[must_use]
    pub fn new(powered_on: bool) -> Self {
        Self {
            powered_on_fast: AtomicBool::new(powered_on),
            has_pending_entry: AtomicBool::new(false),
            inner: Mutex::new(PowerInner {
                powered_on,
                stopped: false,
                pending_entry_pc: None,
                pending_opaque: None,
            }),
            cv: Condvar::new(),
            runtime_hook: Mutex::new(None),
        }
    }

    /// Create a power state starting powered on.
    #[must_use]
    pub fn new_powered_on() -> Self {
        Self::new(true)
    }

    /// Create a power state starting powered off.
    #[must_use]
    pub fn new_powered_off() -> Self {
        Self::new(false)
    }

    /// Returns whether the vCPU is currently marked powered on.
    #[must_use]
    pub fn is_powered_on(&self) -> bool {
        self.powered_on_fast.load(Ordering::Acquire)
    }

    /// Returns whether [`Self::request_stop`] has been called.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.inner
            .lock()
            .expect("CpuPowerState mutex poisoned")
            .stopped
    }

    /// Fast lock-free check used inside `GuestCpu::should_exit()`.
    ///
    /// Returns `false` when the vCPU is powered off OR when a fresh
    /// `power_on(entry_pc)` requires leaving the exec loop to jump to the new
    /// entry PC.
    #[must_use]
    pub fn should_run(&self) -> bool {
        self.powered_on_fast.load(Ordering::Acquire)
            && !self.has_pending_entry.load(Ordering::Acquire)
    }

    /// Record `entry_pc`, mark the vCPU powered on, and wake any waiting
    /// thread. If the vCPU is already inside its run loop or WFI, request an
    /// exit so it picks up `entry_pc` cleanly.
    pub fn power_on(&self, entry_pc: u64) {
        {
            let mut s = self.inner.lock().expect("CpuPowerState poisoned");
            s.powered_on = true;
            s.pending_entry_pc = Some(entry_pc);
            s.pending_opaque = None;
            self.has_pending_entry.store(true, Ordering::SeqCst);
            self.powered_on_fast.store(true, Ordering::SeqCst);
            self.cv.notify_all();
        }
        self.notify_running_cpu();
    }

    /// Atomically transition a powered-off vCPU to powered-on with an SBI HSM
    /// `(entry_pc, opaque)` pair. Returns `false` without mutating pending
    /// state if the vCPU is already powered on.
    #[must_use]
    pub fn try_power_on_with_arg(&self, entry_pc: u64, opaque: u64) -> bool {
        {
            let mut s = self.inner.lock().expect("CpuPowerState poisoned");
            if s.powered_on {
                return false;
            }
            s.powered_on = true;
            s.pending_entry_pc = Some(entry_pc);
            s.pending_opaque = Some(opaque);
            self.has_pending_entry.store(true, Ordering::SeqCst);
            self.powered_on_fast.store(true, Ordering::SeqCst);
            self.cv.notify_all();
        }
        self.notify_running_cpu();
        true
    }

    /// Mark the vCPU powered off and request it to exit its run loop (or wake
    /// from WFI) and return to the power-state wait condvar.
    pub fn power_off(&self) {
        {
            let mut s = self.inner.lock().expect("CpuPowerState poisoned");
            s.powered_on = false;
            s.pending_entry_pc = None;
            s.pending_opaque = None;
            self.powered_on_fast.store(false, Ordering::SeqCst);
            self.has_pending_entry.store(false, Ordering::SeqCst);
            self.cv.notify_all();
        }
        self.notify_running_cpu();
    }

    /// Permanently mark stop requested and wake any waiting thread so shutdown
    /// never deadlocks even when vCPUs remain powered off.
    pub fn request_stop(&self) {
        let mut s = self.inner.lock().expect("CpuPowerState poisoned");
        s.stopped = true;
        self.cv.notify_all();
    }

    /// Wake waiting threads transiently (e.g. when `run_gate` closes for a
    /// `BufferFull` flush) without marking permanent stop.
    pub fn wake_waiters(&self) {
        let _s = self.inner.lock().expect("CpuPowerState poisoned");
        self.cv.notify_all();
    }

    /// Block until this vCPU is powered on, transiently paused by `run_gate`,
    /// or stopped via [`Self::request_stop`] or `running == false`.
    pub fn wait_until_powered_on(
        &self,
        running: &AtomicBool,
        run_gate: Option<&AtomicBool>,
    ) -> PowerWaitOutcome {
        let mut s = self.inner.lock().expect("CpuPowerState poisoned");
        loop {
            if s.stopped || !running.load(Ordering::Acquire) {
                return PowerWaitOutcome::Stopped;
            }
            if run_gate.is_some_and(|gate| !gate.load(Ordering::Acquire)) {
                return PowerWaitOutcome::Paused;
            }
            if s.powered_on {
                let entry_pc = s.pending_entry_pc.take();
                let opaque = s.pending_opaque.take();
                self.has_pending_entry.store(false, Ordering::SeqCst);
                return PowerWaitOutcome::Run { entry_pc, opaque };
            }
            s = self.cv.wait(s).expect("CpuPowerState condvar wait failed");
        }
    }

    pub(crate) fn attach_runtime_hooks(
        &self,
        exit_request: WakeCallback,
        wake_wfi: WakeCallback,
    ) {
        let mut hook = self.runtime_hook.lock().expect("runtime_hook poisoned");
        *hook = Some(RuntimeWakeHook {
            exit_request,
            wake_wfi,
        });
    }

    pub(crate) fn detach_runtime_hooks(&self) {
        let mut hook = self.runtime_hook.lock().expect("runtime_hook poisoned");
        *hook = None;
    }

    fn notify_running_cpu(&self) {
        let wake_wfi = {
            let guard =
                self.runtime_hook.lock().expect("runtime_hook poisoned");
            guard.as_ref().map(|hook| {
                (hook.exit_request)();
                Arc::clone(&hook.wake_wfi)
            })
        };
        if let Some(wake) = wake_wfi {
            wake();
        }
    }
}

impl Default for CpuPowerState {
    fn default() -> Self {
        Self::new_powered_on()
    }
}

/// Shared stop signal coordinating one or more [`crate::CpuManager`] clusters.
///
/// Calling [`Self::stop`] enforces the first three phases of the WP5 graceful
/// stop protocol across every registered cluster:
/// 1. Clear the global running flag.
/// 2. Send exit requests to all registered vCPUs (breaking `goto_tb` chains).
/// 3. Wake all registered WFI wakers and [`CpuPowerState`] waiters.
pub struct StopSignal {
    running: Arc<AtomicBool>,
    next_id: AtomicU64,
    exit_requests: Mutex<Vec<(u64, WakeCallback)>>,
    waiters: Mutex<Vec<(u64, WakeCallback)>>,
}

impl StopSignal {
    #[must_use]
    pub fn new() -> Self {
        Self {
            running: Arc::new(AtomicBool::new(true)),
            next_id: AtomicU64::new(1),
            exit_requests: Mutex::new(Vec::new()),
            waiters: Mutex::new(Vec::new()),
        }
    }

    /// Return a clone of the shared `running` flag (`true` while running,
    /// `false` once stopped).
    #[must_use]
    pub fn running_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.running)
    }

    /// Borrow the underlying `running` flag without cloning the `Arc`.
    #[must_use]
    pub fn running_flag_ref(&self) -> &AtomicBool {
        &self.running
    }

    /// Returns `true` while execution has not been stopped.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Returns `true` once stop has been requested.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        !self.is_running()
    }

    /// Re-arm this stop signal before starting a fresh execution cycle after
    /// a guest reset.
    pub fn reset(&self) {
        self.running.store(true, Ordering::SeqCst);
    }

    /// Trigger graceful stop across all clusters sharing this signal:
    /// 1. Set global stop flag (`running = false`).
    /// 2. Send exit requests to all registered vCPUs.
    /// 3. Wake all registered WFI and power-state waiters.
    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);

        {
            let guard =
                self.exit_requests.lock().expect("exit_requests poisoned");
            for (_, cb) in guard.iter() {
                cb();
            }
        }

        let waiters: Vec<WakeCallback> = {
            let guard = self.waiters.lock().expect("waiters poisoned");
            guard.iter().map(|(_, cb)| Arc::clone(cb)).collect()
        };
        for cb in waiters {
            cb();
        }
    }

    /// Register a phase-2 exit-request callback and return its registration
    /// ID. Callers holding raw CPU pointers must unregister via
    /// [`Self::unregister_exit_requests`] before dropping CPU state.
    pub fn register_exit_request(&self, cb: WakeCallback) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.exit_requests
            .lock()
            .expect("exit_requests poisoned")
            .push((id, cb));
        id
    }

    /// Register a phase-3 waiter-wakeup callback (WFI waker, power state, or
    /// multi-cluster listener) and return its registration ID.
    pub fn register_waiter(&self, cb: WakeCallback) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.waiters
            .lock()
            .expect("waiters poisoned")
            .push((id, cb));
        id
    }

    /// Remove previously registered phase-2 exit-request callbacks.
    /// Acquires the same mutex held during phase-2 dispatch, ensuring no
    /// removed callback can still be running after this returns.
    pub fn unregister_exit_requests(&self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        let mut guard =
            self.exit_requests.lock().expect("exit_requests poisoned");
        guard.retain(|(id, _)| !ids.contains(id));
    }

    /// Remove previously registered phase-3 waiter callbacks.
    pub fn unregister_waiters(&self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        let mut guard = self.waiters.lock().expect("waiters poisoned");
        guard.retain(|(id, _)| !ids.contains(id));
    }
}

impl Default for StopSignal {
    fn default() -> Self {
        Self::new()
    }
}
