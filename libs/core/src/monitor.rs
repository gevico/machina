// Shared monitor state for vCPU pause/resume control.
//
// Used by the exec loop (system crate) and monitor
// console (monitor crate) to coordinate vCPU pausing.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex};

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
    quit_requested: AtomicBool,
    wfi_wakers: Mutex<Vec<Arc<crate::wfi::WfiWaker>>>,
    snapshot: Mutex<Option<CpuSnapshot>>,
    /// CpuManager running flag — cleared on quit.
    stop_flag: Mutex<Option<Arc<AtomicBool>>>,
    /// Raw pointers to CPU neg_align words. Guarded by the mutex across
    /// every dereference so teardown cannot race with `request_quit`.
    neg_align_ptrs: Mutex<Vec<u64>>,
}

impl MonitorState {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(VmState::Running),
            pause_barrier: Condvar::new(),
            resume_cv: Condvar::new(),
            quit_requested: AtomicBool::new(false),
            wfi_wakers: Mutex::new(Vec::new()),
            snapshot: Mutex::new(None),
            stop_flag: Mutex::new(None),
            neg_align_ptrs: Mutex::new(Vec::new()),
        }
    }

    /// Put the VM into the paused state before vCPU threads start (for `-S`).
    pub fn request_start_paused(&self) {
        let mut state = self.inner.lock().unwrap();
        if !self.is_quit_requested() {
            *state = VmState::PauseRequested;
        }
    }

    /// Set the CpuManager stop flag for quit and cross-cluster shutdown.
    /// Replays latched quit if already requested.
    pub fn set_stop_flag(&self, flag: Arc<AtomicBool>) {
        *self.stop_flag.lock().unwrap() = Some(Arc::clone(&flag));
        // Replay latched quit.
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

    /// Set a single neg_align pointer for breaking goto_tb chains on quit.
    /// Passing `0` clears all registered pointers synchronously.
    pub fn set_neg_align_ptr(&self, ptr: u64) {
        let mut ptrs = self.neg_align_ptrs.lock().unwrap();
        ptrs.clear();
        if ptr != 0 {
            ptrs.push(ptr);
        }
    }

    /// Register an additional CPU `neg_align` pointer for multi-hart quit.
    pub fn add_neg_align_ptr(&self, ptr: u64) {
        if ptr != 0 {
            self.neg_align_ptrs.lock().unwrap().push(ptr);
        }
    }

    /// Clear all raw CPU pointers and per-run waker references synchronously
    /// before `CpuManager` drops its vCPUs.
    pub fn clear_runtime_hooks(&self) {
        self.neg_align_ptrs.lock().unwrap().clear();
        self.wfi_wakers.lock().unwrap().clear();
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
        for wk in self.wfi_wakers.lock().unwrap().iter() {
            wk.monitor_wake();
        }
        // Wait for exec loop to park, or for cancel
        // (cont/quit/stop changed state back to Running).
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
        self.resume_cv.notify_all();
        self.pause_barrier.notify_all();
        // Clear stale monitor_wake so it doesn't affect
        // future WFI instructions.
        for wk in self.wfi_wakers.lock().unwrap().iter() {
            wk.clear_monitor_wake();
        }
    }

    /// Request clean process exit.
    pub fn request_quit(&self) {
        self.quit_requested.store(true, Ordering::SeqCst);
        // Clear CpuManager running flag so the outer
        // run() loop exits after cpu_exec_loop returns.
        if let Some(ref flag) = *self.stop_flag.lock().unwrap() {
            flag.store(false, Ordering::SeqCst);
        }
        // Resume if paused, so exec loop can exit.
        let mut state = self.inner.lock().unwrap();
        *state = VmState::Running;
        self.resume_cv.notify_all();
        self.pause_barrier.notify_all();
        drop(state);
        // Wake all WFI waiters.
        for wk in self.wfi_wakers.lock().unwrap().iter() {
            wk.stop();
        }
        // Hold the pointer mutex across every dereference so teardown
        // cannot free CPU storage while `request_quit` stores `-1`.
        let ptrs = self.neg_align_ptrs.lock().unwrap();
        for &neg_align_ptr in ptrs.iter() {
            if neg_align_ptr != 0 {
                // SAFETY: Every pointer in `neg_align_ptrs` refers to a live
                // `AtomicI32` inside `FullSystemCpu` and is removed under this
                // same mutex by `clear_runtime_hooks`/`set_neg_align_ptr(0)`
                // before `CpuManager` drops the CPU.
                let neg_align =
                    unsafe { &*(neg_align_ptr as *const AtomicI32) };
                neg_align.store(-1, Ordering::Release);
            }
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
        let mut state = self.inner.lock().unwrap();
        if *state == VmState::PauseRequested || *state == VmState::Paused {
            *state = VmState::Paused;
            self.pause_barrier.notify_all();
            // Wait for resume, quit, or global stop.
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

    /// Check if pause is requested (non-blocking).
    pub fn is_pause_requested(&self) -> bool {
        let s = self.inner.lock().unwrap();
        *s == VmState::PauseRequested || *s == VmState::Paused
    }
}

impl Default for MonitorState {
    fn default() -> Self {
        Self::new()
    }
}
