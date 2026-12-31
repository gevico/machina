// Shared monitor state for vCPU pause/resume control.
//
// Used by the exec loop (system crate) and monitor
// console (monitor crate) to coordinate vCPU pausing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// Callback invoked to request an exec-loop exit or global stop.
pub type MonitorCallback = Arc<dyn Fn() + Send + Sync>;

/// vCPU execution state as seen by the monitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmState {
    Running,
    PauseRequested,
    Paused,
}

/// CPU snapshot stored when paused.
#[derive(Clone, Default)]
pub struct CpuSnapshot {
    pub gpr: [u64; 32],
    pub pc: u64,
    pub priv_level: u8,
    pub halted: bool,
}

/// Shared state between exec loop and monitor.
pub struct MonitorState {
    inner: Mutex<VmState>,
    pause_barrier: Condvar,
    resume_cv: Condvar,
    pause_requested: AtomicBool,
    quit_requested: AtomicBool,
    wfi_wakers: Mutex<Vec<Arc<crate::wfi::WfiWaker>>>,
    snapshot: Mutex<Option<CpuSnapshot>>,
    /// CpuManager running flag — cleared on quit.
    stop_flag: Mutex<Option<Arc<AtomicBool>>>,
    /// Safe exit-request callbacks breaking `goto_tb` chains on pause/quit.
    exit_requests: Mutex<Vec<MonitorCallback>>,
    /// Optional global stop callback (e.g. `StopSignal::stop`) invoked on
    /// `request_quit()` so sibling clusters and GDB waits also wake cleanly.
    on_quit: Mutex<Option<MonitorCallback>>,
}

impl MonitorState {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(VmState::Running),
            pause_barrier: Condvar::new(),
            resume_cv: Condvar::new(),
            pause_requested: AtomicBool::new(false),
            quit_requested: AtomicBool::new(false),
            wfi_wakers: Mutex::new(Vec::new()),
            snapshot: Mutex::new(None),
            stop_flag: Mutex::new(None),
            exit_requests: Mutex::new(Vec::new()),
            on_quit: Mutex::new(None),
        }
    }

    /// Put the VM into the paused state before vCPU threads start (for `-S`).
    pub fn request_start_paused(&self) {
        let mut state = self.inner.lock().unwrap();
        if !self.is_quit_requested() {
            *state = VmState::PauseRequested;
            self.pause_requested.store(true, Ordering::Release);
        }
    }

    /// Register a global stop callback invoked by `request_quit()`.
    /// Replays latched quit immediately if already requested.
    pub fn set_on_quit(&self, cb: MonitorCallback) {
        *self.on_quit.lock().unwrap() = Some(Arc::clone(&cb));
        if self.is_quit_requested() {
            cb();
        }
    }

    /// Set the CpuManager stop flag for quit and cross-cluster shutdown.
    /// Replays latched quit if already requested.
    pub fn set_stop_flag(&self, flag: Arc<AtomicBool>) {
        *self.stop_flag.lock().unwrap() = Some(Arc::clone(&flag));
        if self.is_quit_requested() {
            flag.store(false, Ordering::SeqCst);
        }
    }

    fn is_stopped(&self) -> bool {
        self.is_quit_requested()
            || self
                .stop_flag
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|f| !f.load(Ordering::Acquire))
    }

    /// Wake any thread blocked in `check_pause` or `request_stop` when a
    /// global stop (guest shutdown, reset, or sibling cluster exit) occurs.
    pub fn notify_stop(&self) {
        let mut state = self.inner.lock().unwrap();
        *state = VmState::Running;
        self.pause_requested.store(false, Ordering::Release);
        self.resume_cv.notify_all();
        self.pause_barrier.notify_all();
    }

    /// Store a CPU snapshot (called by exec loop when
    /// parking at pause barrier).
    pub fn store_snapshot(&self, snap: CpuSnapshot) {
        *self.snapshot.lock().unwrap() = Some(snap);
    }

    /// Read the stored CPU snapshot.
    pub fn read_snapshot(&self) -> Option<CpuSnapshot> {
        self.snapshot.lock().unwrap().clone()
    }

    /// Set a single WFI waker for CPU wake-on-pause.
    /// Replays latched stop/quit if already pending.
    pub fn set_wfi_waker(&self, wk: Arc<crate::wfi::WfiWaker>) {
        let needs_wake = self.is_quit_requested() || self.is_pause_requested();
        let mut list = self.wfi_wakers.lock().unwrap();
        list.clear();
        list.push(Arc::clone(&wk));
        drop(list);
        if needs_wake {
            wk.monitor_wake();
        }
    }

    /// Register an additional WFI waker for multi-hart pause/quit wakeups.
    pub fn add_wfi_waker(&self, wk: Arc<crate::wfi::WfiWaker>) {
        let needs_wake = self.is_quit_requested() || self.is_pause_requested();
        self.wfi_wakers.lock().unwrap().push(Arc::clone(&wk));
        if needs_wake {
            wk.monitor_wake();
        }
    }

    /// Register a safe exit-request callback for breaking `goto_tb` chains.
    pub fn add_exit_request(&self, cb: MonitorCallback) {
        self.exit_requests.lock().unwrap().push(cb);
    }

    /// Clear all per-run callbacks and waker references before teardown.
    pub fn clear_runtime_hooks(&self) {
        self.exit_requests.lock().unwrap().clear();
        self.wfi_wakers.lock().unwrap().clear();
        *self.on_quit.lock().unwrap() = None;
        *self.stop_flag.lock().unwrap() = None;
    }

    /// Request vCPU to pause. Blocks until the exec
    /// loop confirms it has parked.
    pub fn request_stop(&self) {
        let mut state = self.inner.lock().unwrap();
        if *state == VmState::Paused || self.is_stopped() {
            return;
        }
        *state = VmState::PauseRequested;
        self.pause_requested.store(true, Ordering::Release);
        for wk in self.wfi_wakers.lock().unwrap().iter() {
            wk.monitor_wake();
        }
        for cb in self.exit_requests.lock().unwrap().iter() {
            cb();
        }
        while *state == VmState::PauseRequested && !self.is_stopped() {
            state = self.pause_barrier.wait(state).unwrap();
        }
    }

    /// Resume from paused state.
    pub fn request_cont(&self) {
        let mut state = self.inner.lock().unwrap();
        if *state == VmState::Running {
            return;
        }
        *state = VmState::Running;
        self.pause_requested.store(false, Ordering::Release);
        self.resume_cv.notify_all();
        self.pause_barrier.notify_all();
        for wk in self.wfi_wakers.lock().unwrap().iter() {
            wk.clear_monitor_wake();
        }
    }

    /// Request clean process exit.
    pub fn request_quit(&self) {
        self.quit_requested.store(true, Ordering::SeqCst);
        if let Some(ref flag) = *self.stop_flag.lock().unwrap() {
            flag.store(false, Ordering::SeqCst);
        }
        let mut state = self.inner.lock().unwrap();
        *state = VmState::Running;
        self.pause_requested.store(false, Ordering::Release);
        self.resume_cv.notify_all();
        self.pause_barrier.notify_all();
        drop(state);
        for wk in self.wfi_wakers.lock().unwrap().iter() {
            wk.stop();
        }
        for cb in self.exit_requests.lock().unwrap().iter() {
            cb();
        }
        let on_quit = self.on_quit.lock().unwrap().clone();
        if let Some(cb) = on_quit {
            cb();
        }
    }

    /// Check if quit was requested.
    pub fn is_quit_requested(&self) -> bool {
        self.quit_requested.load(Ordering::SeqCst)
    }

    /// Called by the exec loop at the top of each
    /// iteration. If PauseRequested, parks the vCPU
    /// and blocks until resumed.
    /// Returns true if quit or global stop was requested.
    pub fn check_pause(&self) -> bool {
        if self.is_stopped() {
            return true;
        }
        if !self.pause_requested.load(Ordering::Acquire) {
            return false;
        }
        let mut state = self.inner.lock().unwrap();
        if *state == VmState::PauseRequested || *state == VmState::Paused {
            *state = VmState::Paused;
            self.pause_barrier.notify_all();
            while *state == VmState::Paused && !self.is_stopped() {
                state = self.resume_cv.wait(state).unwrap();
            }
        }
        self.is_stopped()
    }

    /// Get current VM state.
    pub fn vm_state(&self) -> VmState {
        *self.inner.lock().unwrap()
    }

    /// Check if pause is requested (non-blocking, lock-free).
    #[inline]
    pub fn is_pause_requested(&self) -> bool {
        self.pause_requested.load(Ordering::Acquire)
    }
}

impl Default for MonitorState {
    fn default() -> Self {
        Self::new()
    }
}
