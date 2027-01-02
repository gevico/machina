//! Deterministic picosecond virtual clock and multi vCPU quantum scheduler.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, MutexGuard};

use crate::event_queue::EventQueue;

/// Number of picoseconds per second (`10^12`).
pub const PS_PER_SEC: u128 = 1_000_000_000_000;
/// Number of picoseconds per nanosecond (`10^3`).
pub const PS_PER_NS: u128 = 1_000;
/// Default virtual timer frequency in hertz (10 MHz, matching RISC V mtime).
pub const DEFAULT_VTIME_FREQ_HZ: u64 = 10_000_000;
/// Default virtual CPU instruction clock frequency in hertz (1 GHz).
pub const DEFAULT_CPU_FREQ_HZ: u64 = 1_000_000_000;
/// Default retired guest instructions per scheduling quantum.
pub const DEFAULT_QUANTUM_INSNS: u64 = 1024;

/// Maximum host sleep chunk used by [`VirtualClock::pace_to_host`].
const PACING_CHUNK: Duration = Duration::from_millis(5);

/// Configuration for deterministic virtual time execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualTimeConfig {
    /// Virtual timer frequency in hertz.
    pub freq_hz: u64,
    /// Virtual CPU instruction clock frequency in hertz.
    pub cpu_freq_hz: u64,
    /// Retired guest instructions per scheduling quantum.
    pub quantum_insns: u64,
    /// Pace virtual time to host wall clock time at a 1:1 rate when enabled.
    pub real_time_pacing: bool,
}

impl Default for VirtualTimeConfig {
    fn default() -> Self {
        Self {
            freq_hz: DEFAULT_VTIME_FREQ_HZ,
            cpu_freq_hz: DEFAULT_CPU_FREQ_HZ,
            quantum_insns: DEFAULT_QUANTUM_INSNS,
            real_time_pacing: false,
        }
    }
}

struct ClockInner {
    now_ps: u128,
    default_insn_rem: u128,
    alt_insn_rem: Vec<(u64, u128)>,
    pacing_anchor: Option<(Instant, u128)>,
}

/// Deterministic monotonic virtual clock with a `u128` picosecond master
/// timebase and unified [`EventQueue`].
pub struct VirtualClock {
    config: VirtualTimeConfig,
    insns: AtomicU64,
    event_queue: Arc<EventQueue>,
    inner: Mutex<ClockInner>,
}

impl fmt::Debug for VirtualClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let now_ps = self.now_ps();
        f.debug_struct("VirtualClock")
            .field("config", &self.config)
            .field("now_ps", &now_ps)
            .field("insns", &self.insns.load(Ordering::Acquire))
            .field("pending_events", &self.event_queue.pending_len())
            .finish()
    }
}

impl VirtualClock {
    /// Create a new virtual clock starting at 0 picoseconds and 0 instructions.
    pub fn new(config: VirtualTimeConfig) -> Self {
        let normalized = VirtualTimeConfig {
            freq_hz: config.freq_hz.max(1),
            cpu_freq_hz: config.cpu_freq_hz.max(1),
            quantum_insns: config.quantum_insns.max(1),
            real_time_pacing: config.real_time_pacing,
        };
        Self {
            config: normalized,
            insns: AtomicU64::new(0),
            event_queue: Arc::new(EventQueue::new()),
            inner: Mutex::new(ClockInner {
                now_ps: 0,
                default_insn_rem: 0,
                alt_insn_rem: Vec::new(),
                pacing_anchor: None,
            }),
        }
    }

    /// Return the normalized virtual time configuration.
    pub fn config(&self) -> VirtualTimeConfig {
        self.config
    }

    /// Current monotonic virtual time in picoseconds.
    pub fn now_ps(&self) -> u128 {
        self.inner.lock().now_ps
    }

    /// Current monotonic virtual time in nanoseconds, saturating at `u64::MAX`.
    pub fn now_ns(&self) -> u64 {
        let ns = self.now_ps() / PS_PER_NS;
        ns.min(u128::from(u64::MAX)) as u64
    }

    /// Convert current virtual time into ticks at `freq_hz` using overflow safe
    /// `u128` quotient and remainder arithmetic.
    pub fn ticks_at_hz(&self, freq_hz: u64) -> u64 {
        if freq_hz == 0 {
            return 0;
        }
        let ps = self.now_ps();
        let f = u128::from(freq_hz);
        let secs = ps / PS_PER_SEC;
        let rem_ps = ps % PS_PER_SEC;
        // rem_ps < 10^12 and f <= u64::MAX, so rem_ps * f < u128::MAX always.
        let whole = secs.saturating_mul(f);
        let frac = (rem_ps * f) / PS_PER_SEC;
        whole.saturating_add(frac).min(u128::from(u64::MAX)) as u64
    }

    /// Current monotonic virtual tick count derived from `config.freq_hz`.
    pub fn ticks(&self) -> u64 {
        self.ticks_at_hz(self.config.freq_hz)
    }

    /// Convert `ticks` at `freq_hz` into the earliest picosecond timestamp at
    /// which `ticks_at_hz(freq_hz)` reaches `ticks`.
    pub fn ps_for_ticks(ticks: u64, freq_hz: u64) -> u128 {
        if freq_hz == 0 {
            return 0;
        }
        // u64::MAX * 10^12 ~ 1.84e31 << u128::MAX (~3.4e38).
        (u128::from(ticks) * PS_PER_SEC).div_ceil(u128::from(freq_hz))
    }

    /// Total retired guest instructions accounted on this clock.
    pub fn insns(&self) -> u64 {
        self.insns.load(Ordering::Acquire)
    }

    /// Return the unified discrete event queue owned by this clock.
    pub fn event_queue(&self) -> Arc<EventQueue> {
        Arc::clone(&self.event_queue)
    }

    /// Advance virtual time directly by `delta_ps` picoseconds and dispatch any
    /// due events outside internal locks.
    pub fn advance_ps(&self, delta_ps: u128) -> u128 {
        if delta_ps == 0 {
            return self.now_ps();
        }
        let now_ps = {
            let mut inner = self.inner.lock();
            inner.now_ps = inner.now_ps.saturating_add(delta_ps);
            inner.now_ps
        };
        self.event_queue.dispatch_due(now_ps);
        now_ps
    }

    /// Advance retired instructions at `config.cpu_freq_hz`, advance virtual
    /// picoseconds, and dispatch due events.
    pub fn advance_by_insns(&self, insns: u64) -> u128 {
        self.advance_by_insns_at_hz(insns, self.config.cpu_freq_hz)
    }

    /// Advance retired instructions at an explicit `cpu_freq_hz` for
    /// heterogeneous core support, advance virtual picoseconds, and dispatch
    /// due events.
    pub fn advance_by_insns_at_hz(&self, insns: u64, cpu_freq_hz: u64) -> u128 {
        if insns == 0 {
            return self.now_ps();
        }
        let freq_hz = cpu_freq_hz.max(1);
        let now_ps = {
            let mut inner = self.inner.lock();
            let total_insns =
                self.insns.load(Ordering::Relaxed).saturating_add(insns);
            self.insns.store(total_insns, Ordering::Release);

            let f = u128::from(freq_hz);
            let rem_slot = if freq_hz == self.config.cpu_freq_hz {
                &mut inner.default_insn_rem
            } else if let Some(idx) =
                inner.alt_insn_rem.iter().position(|&(hz, _)| hz == freq_hz)
            {
                &mut inner.alt_insn_rem[idx].1
            } else {
                inner.alt_insn_rem.push((freq_hz, 0));
                let last = inner.alt_insn_rem.len() - 1;
                &mut inner.alt_insn_rem[last].1
            };

            let num = *rem_slot + u128::from(insns) * PS_PER_SEC;
            let delta_ps = num / f;
            *rem_slot = num % f;

            inner.now_ps = inner.now_ps.saturating_add(delta_ps);
            inner.now_ps
        };
        self.event_queue.dispatch_due(now_ps);
        now_ps
    }

    /// Return the earliest scheduled event timestamp in picoseconds, if any.
    pub fn next_event_ps(&self) -> Option<u128> {
        self.event_queue.next_event_ps()
    }

    /// Estimate instructions needed at `cpu_freq_hz` to reach the next
    /// scheduled event, returning `Some(0)` if an event is already due or
    /// `None` if no event is scheduled or `cpu_freq_hz` is zero.
    pub fn insns_until_next_event(&self, cpu_freq_hz: u64) -> Option<u64> {
        if cpu_freq_hz == 0 {
            return None;
        }
        let next_ps = self.event_queue.next_event_ps()?;
        let now_ps = self.now_ps();
        if next_ps <= now_ps {
            return Some(0);
        }
        let delta_ps = next_ps - now_ps;
        let f = u128::from(cpu_freq_hz);
        let secs = delta_ps / PS_PER_SEC;
        let rem_ps = delta_ps % PS_PER_SEC;
        let whole = secs.saturating_mul(f);
        let frac = (rem_ps * f).div_ceil(PS_PER_SEC);
        Some(whole.saturating_add(frac).min(u128::from(u64::MAX)) as u64)
    }

    /// Return the picosecond timestamp this clock would reach after retiring
    /// `insns` instructions at `cpu_freq_hz` without advancing the clock.
    pub fn projected_ps_after_insns(
        &self,
        insns: u64,
        cpu_freq_hz: u64,
    ) -> u128 {
        let inner = self.inner.lock();
        if insns == 0 {
            return inner.now_ps;
        }
        let freq_hz = cpu_freq_hz.max(1);
        let f = u128::from(freq_hz);
        let rem = if freq_hz == self.config.cpu_freq_hz {
            inner.default_insn_rem
        } else {
            inner
                .alt_insn_rem
                .iter()
                .find(|&&(hz, _)| hz == freq_hz)
                .map_or(0, |&(_, r)| r)
        };
        let num = rem + u128::from(insns) * PS_PER_SEC;
        let delta_ps = num / f;
        inner.now_ps.saturating_add(delta_ps)
    }

    /// Return the maximum number of instructions at `cpu_freq_hz` that can
    /// retire without advancing virtual time past `limit_ps`.
    pub fn max_insns_within_ps(&self, limit_ps: u128, cpu_freq_hz: u64) -> u64 {
        if cpu_freq_hz == 0 {
            return 0;
        }
        let now_ps = self.now_ps();
        if limit_ps <= now_ps {
            return 0;
        }
        let delta_ps = limit_ps - now_ps;
        let f = u128::from(cpu_freq_hz);
        let secs = delta_ps / PS_PER_SEC;
        let rem_ps = delta_ps % PS_PER_SEC;
        let whole = secs.saturating_mul(f);
        let frac = (rem_ps * f) / PS_PER_SEC;
        whole.saturating_add(frac).min(u128::from(u64::MAX)) as u64
    }

    /// Dispatch all events due at the current virtual time.
    pub fn dispatch_due_events(&self) -> usize {
        let now_ps = self.now_ps();
        self.event_queue.dispatch_due(now_ps)
    }

    /// Advance virtual time directly to the next scheduled event and dispatch
    /// due events with zero host sleep.
    ///
    /// Returns `None` only when no events are scheduled in the queue.
    pub fn warp_to_next_event(&self) -> Option<u128> {
        let target_ps = {
            let mut inner = self.inner.lock();
            let next_ps = self.event_queue.next_event_ps()?;
            if next_ps > inner.now_ps {
                inner.now_ps = next_ps;
            }
            inner.now_ps
        };
        self.event_queue.dispatch_due(target_ps);
        Some(target_ps)
    }

    /// Pace virtual execution to host wall clock time when
    /// `config.real_time_pacing` is enabled.
    ///
    /// Sleeps in interruptible chunks of at most 5 ms while virtual elapsed
    /// time runs ahead of the host anchor, aborting immediately when
    /// `stop_check()` returns `true`.
    pub fn pace_to_host(&self, stop_check: impl Fn() -> bool) {
        if !self.config.real_time_pacing {
            return;
        }
        let (anchor_wall, anchor_v_ps, cur_v_ps) = {
            let mut inner = self.inner.lock();
            let cur = inner.now_ps;
            let (wall, v_ps) = *inner
                .pacing_anchor
                .get_or_insert_with(|| (Instant::now(), cur));
            (wall, v_ps, cur)
        };
        let v_elapsed_ns = cur_v_ps.saturating_sub(anchor_v_ps) / PS_PER_NS;
        loop {
            if stop_check() {
                return;
            }
            let wall_elapsed_ns = anchor_wall.elapsed().as_nanos();
            if v_elapsed_ns <= wall_elapsed_ns {
                return;
            }
            let ahead_ns = v_elapsed_ns - wall_elapsed_ns;
            let sleep_dur = if ahead_ns >= PACING_CHUNK.as_nanos() {
                PACING_CHUNK
            } else {
                Duration::from_nanos(ahead_ns as u64)
            };
            if sleep_dur.is_zero() {
                return;
            }
            std::thread::sleep(sleep_dur);
        }
    }

    /// Reset virtual time counters, remainders, pacing anchor, and pending
    /// events for machine reboot.
    pub fn reset(&self) {
        let mut inner = self.inner.lock();
        inner.now_ps = 0;
        inner.default_insn_rem = 0;
        inner.alt_insn_rem.clear();
        inner.pacing_anchor = None;
        self.insns.store(0, Ordering::Release);
        drop(inner);
        self.event_queue.clear();
    }
}

impl Default for VirtualClock {
    fn default() -> Self {
        Self::new(VirtualTimeConfig::default())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VcpuPhase {
    Running,
    AtBarrier,
    InWfi,
    CoordWfi,
    Paused,
    Exited,
}

struct SchedulerState {
    phases: Vec<VcpuPhase>,
    pending_insns: Vec<u64>,
    turn: usize,
    generation: u64,
    wake_seq: u64,
    event_seq: u64,
    committing: bool,
    warping: bool,
    stopped: bool,
}

struct SchedulerShared {
    state: Mutex<SchedulerState>,
    cv: Condvar,
    turn_active: AtomicBool,
}

/// Deterministic quantum barrier and WFI coordinator for multiple vCPUs inside
/// a single [`crate::time_domain::TimeDomain`].
pub struct QuantumScheduler {
    clock: Arc<VirtualClock>,
    num_vcpus: usize,
    shared: Arc<SchedulerShared>,
    _event_observer: Arc<dyn Fn() + Send + Sync>,
}

impl fmt::Debug for QuantumScheduler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.shared.state.lock();
        f.debug_struct("QuantumScheduler")
            .field("num_vcpus", &state.phases.len())
            .field("generation", &state.generation)
            .field("stopped", &state.stopped)
            .finish()
    }
}

impl QuantumScheduler {
    /// Create a quantum scheduler for `num_vcpus` sharing `clock`.
    pub fn new(clock: Arc<VirtualClock>, num_vcpus: usize) -> Self {
        let shared = Arc::new(SchedulerShared {
            state: Mutex::new(SchedulerState {
                phases: vec![VcpuPhase::Running; num_vcpus],
                pending_insns: vec![0u64; num_vcpus],
                turn: 0,
                generation: 0,
                wake_seq: 0,
                event_seq: 0,
                committing: false,
                warping: false,
                stopped: false,
            }),
            cv: Condvar::new(),
            turn_active: AtomicBool::new(false),
        });

        let weak_shared = Arc::downgrade(&shared);
        let observer: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(s) = weak_shared.upgrade() {
                let mut state = s.state.lock();
                state.event_seq = state.event_seq.wrapping_add(1);
                s.cv.notify_all();
            }
        });
        clock
            .event_queue()
            .add_schedule_observer(Arc::downgrade(&observer));

        Self {
            clock,
            num_vcpus,
            shared,
            _event_observer: observer,
        }
    }

    /// Return the shared virtual clock.
    pub fn clock(&self) -> Arc<VirtualClock> {
        Arc::clone(&self.clock)
    }

    /// Number of vCPU slots tracked by this scheduler.
    pub fn vcpu_count(&self) -> usize {
        self.num_vcpus
    }

    /// Return `true` while a vCPU holds exclusive turn ownership.
    pub fn has_turn_holder(&self) -> bool {
        self.shared.turn_active.load(Ordering::Acquire)
    }

    /// Configured instruction budget per scheduling quantum.
    pub fn quantum_insns(&self) -> u64 {
        self.clock.config().quantum_insns
    }

    fn advance_turn_locked(state: &mut SchedulerState, after: usize) {
        let n = state.phases.len();
        if n <= 1 {
            return;
        }
        for step in 1..=n {
            let idx = (after + step) % n;
            if state.phases[idx] == VcpuPhase::Running {
                state.turn = idx;
                return;
            }
        }
    }

    /// Acquire deterministic round robin turn ownership for `vcpu_id` before
    /// executing instructions on a shared [`VirtualClock`].
    ///
    /// Returns `true` once `vcpu_id` holds the turn, or `false` if the
    /// scheduler stopped, `vcpu_id` exited, or `should_abort()` became `true`.
    pub fn acquire_turn(
        &self,
        vcpu_id: usize,
        should_abort: impl Fn() -> bool,
    ) -> bool {
        let mut state = self.shared.state.lock();
        let n = state.phases.len();
        if state.stopped
            || (vcpu_id < n && state.phases[vcpu_id] == VcpuPhase::Exited)
        {
            return false;
        }
        if n <= 1 || vcpu_id >= n {
            if !should_abort() {
                self.shared.turn_active.store(true, Ordering::Release);
                return true;
            }
            return false;
        }
        loop {
            if state.stopped || state.phases[vcpu_id] == VcpuPhase::Exited {
                return false;
            }
            if state.phases[state.turn] != VcpuPhase::Running {
                let cur = state.turn;
                Self::advance_turn_locked(&mut state, cur);
            }
            if state.turn == vcpu_id {
                self.shared.turn_active.store(true, Ordering::Release);
                return true;
            }
            let seq = state.wake_seq;
            drop(state);
            if should_abort() {
                return false;
            }
            state = self.shared.state.lock();
            if state.stopped || state.phases[vcpu_id] == VcpuPhase::Exited {
                return false;
            }
            if state.phases[state.turn] != VcpuPhase::Running {
                let cur = state.turn;
                Self::advance_turn_locked(&mut state, cur);
            }
            if state.turn == vcpu_id {
                self.shared.turn_active.store(true, Ordering::Release);
                return true;
            }
            if state.wake_seq != seq {
                continue;
            }
            self.shared.cv.wait(&mut state);
        }
    }

    /// Release turn ownership at the end of `vcpu_id`'s quantum and advance
    /// the turn deterministically to the next active vCPU.
    pub fn yield_turn(&self, vcpu_id: usize) {
        let mut state = self.shared.state.lock();
        let n = state.phases.len();
        if n <= 1 || vcpu_id >= n {
            self.shared.turn_active.store(false, Ordering::Release);
            return;
        }
        if state.turn == vcpu_id {
            self.shared.turn_active.store(false, Ordering::Release);
            Self::advance_turn_locked(&mut state, vcpu_id);
            self.shared.cv.notify_all();
        }
    }

    /// Synchronize active vCPUs at the end of a quantum slice.
    ///
    /// Returns `false` if the scheduler has been stopped or this vCPU already
    /// exited.
    pub fn arrive_quantum(&self, vcpu_id: usize) -> bool {
        self.arrive_quantum_with_insns(vcpu_id, 0)
    }

    /// Record `insns` retired by `vcpu_id` during the current quantum and
    /// synchronize active vCPUs at the quantum barrier.
    ///
    /// Buffered per vCPU instruction deltas are summed and committed to the
    /// shared [`VirtualClock`] deterministically when the barrier releases.
    /// Returns `false` if the scheduler has been stopped or this vCPU already
    /// exited.
    pub fn arrive_quantum_with_insns(
        &self,
        vcpu_id: usize,
        insns: u64,
    ) -> bool {
        let mut state = self.shared.state.lock();
        if vcpu_id < state.pending_insns.len() {
            state.pending_insns[vcpu_id] =
                state.pending_insns[vcpu_id].saturating_add(insns);
        }
        if state.stopped {
            let total = Self::take_pending_insns(&mut state);
            drop(state);
            if total > 0 {
                self.clock.advance_by_insns(total);
            }
            return false;
        }
        if vcpu_id >= state.phases.len() {
            drop(state);
            if insns > 0 {
                self.clock.advance_by_insns(insns);
            }
            return true;
        }
        if state.phases[vcpu_id] == VcpuPhase::Exited {
            return false;
        }

        let my_gen = state.generation;
        state.phases[vcpu_id] = VcpuPhase::AtBarrier;

        state = self.release_barrier_if_ready(state);
        if state.generation != my_gen {
            return !state.stopped;
        }

        while state.generation == my_gen && !state.stopped {
            self.shared.cv.wait(&mut state);
        }

        if state.stopped {
            if state.phases[vcpu_id] == VcpuPhase::AtBarrier {
                state.phases[vcpu_id] = VcpuPhase::Running;
            }
            return false;
        }
        true
    }

    /// Park `vcpu_id` in WFI until woken by an interrupt, event warp, or
    /// scheduler stop.
    ///
    /// When all active vCPUs are parked in WFI, this advances virtual time
    /// directly to the next scheduled event via
    /// [`VirtualClock::warp_to_next_event`]. Returns `false` if stopped.
    pub fn enter_wfi(
        &self,
        vcpu_id: usize,
        has_pending_wake: impl Fn() -> bool,
    ) -> bool {
        self.enter_wfi_with_insns(vcpu_id, 0, has_pending_wake)
    }

    /// Deposit `insns` retired before WFI and park `vcpu_id` in WFI until
    /// woken by an interrupt, event warp, or scheduler stop.
    pub fn enter_wfi_with_insns(
        &self,
        vcpu_id: usize,
        insns: u64,
        has_pending_wake: impl Fn() -> bool,
    ) -> bool {
        let mut observed_seq = {
            let mut state = self.shared.state.lock();
            if vcpu_id < state.pending_insns.len() {
                state.pending_insns[vcpu_id] =
                    state.pending_insns[vcpu_id].saturating_add(insns);
            }
            if state.stopped {
                let total = Self::take_pending_insns(&mut state);
                drop(state);
                if total > 0 {
                    self.clock.advance_by_insns(total);
                }
                return false;
            }
            if vcpu_id >= state.phases.len() {
                drop(state);
                if insns > 0 {
                    self.clock.advance_by_insns(insns);
                }
                return true;
            }
            if state.phases[vcpu_id] == VcpuPhase::Exited {
                return false;
            }
            state.wake_seq
        };

        if has_pending_wake() {
            return true;
        }

        let mut state = self.shared.state.lock();
        loop {
            if state.stopped {
                if state.phases[vcpu_id] != VcpuPhase::Exited {
                    state.phases[vcpu_id] = VcpuPhase::Running;
                }
                return false;
            }
            if state.phases[vcpu_id] == VcpuPhase::Exited {
                return false;
            }
            if state.wake_seq != observed_seq {
                state.phases[vcpu_id] = VcpuPhase::Running;
                return true;
            }

            state.phases[vcpu_id] = VcpuPhase::InWfi;
            if state.turn == vcpu_id {
                self.shared.turn_active.store(false, Ordering::Release);
                Self::advance_turn_locked(&mut state, vcpu_id);
                self.shared.cv.notify_all();
            }
            state = self.release_barrier_if_ready(state);
            if state.stopped {
                if state.phases[vcpu_id] != VcpuPhase::Exited {
                    state.phases[vcpu_id] = VcpuPhase::Running;
                }
                return false;
            }
            if state.phases[vcpu_id] == VcpuPhase::Exited {
                return false;
            }
            if state.wake_seq != observed_seq {
                state.phases[vcpu_id] = VcpuPhase::Running;
                return true;
            }

            if Self::all_active_in_wfi(&state)
                && !state.warping
                && !state.committing
            {
                state.warping = true;
                let seq_before = state.wake_seq;
                let ev_before = state.event_seq;
                let pending = Self::take_pending_insns(&mut state);
                drop(state);

                if pending > 0 {
                    self.clock.advance_by_insns(pending);
                }

                // If committing pending instructions already triggered a wake,
                // return without warping past that event.
                let already_woken = has_pending_wake() || {
                    let st = self.shared.state.lock();
                    st.stopped || st.wake_seq != seq_before
                };
                if already_woken {
                    state = self.shared.state.lock();
                    state.warping = false;
                    if state.stopped {
                        if state.phases[vcpu_id] != VcpuPhase::Exited {
                            state.phases[vcpu_id] = VcpuPhase::Running;
                        }
                        self.shared.cv.notify_all();
                        return false;
                    }
                    state.wake_seq = state.wake_seq.wrapping_add(1);
                    Self::mark_wfi_running_locked(&mut state);
                    if state.phases[vcpu_id] != VcpuPhase::Exited {
                        state.phases[vcpu_id] = VcpuPhase::Running;
                    }
                    self.shared.cv.notify_all();
                    return true;
                }

                let warped = self.clock.warp_to_next_event();

                state = self.shared.state.lock();
                state.warping = false;
                if state.stopped {
                    if state.phases[vcpu_id] != VcpuPhase::Exited {
                        state.phases[vcpu_id] = VcpuPhase::Running;
                    }
                    self.shared.cv.notify_all();
                    return false;
                }
                if warped.is_some() {
                    state.wake_seq = state.wake_seq.wrapping_add(1);
                    Self::mark_wfi_running_locked(&mut state);
                    if state.phases[vcpu_id] != VcpuPhase::Exited {
                        state.phases[vcpu_id] = VcpuPhase::Running;
                    }
                    self.shared.cv.notify_all();
                    return true;
                }
                self.shared.cv.notify_all();
                if state.wake_seq != seq_before {
                    if state.phases[vcpu_id] != VcpuPhase::Exited {
                        state.phases[vcpu_id] = VcpuPhase::Running;
                    }
                    return true;
                }
                if state.event_seq != ev_before {
                    continue;
                }
                observed_seq = state.wake_seq;
                drop(state);
                if has_pending_wake() {
                    let mut st = self.shared.state.lock();
                    if st.phases[vcpu_id] != VcpuPhase::Exited {
                        st.phases[vcpu_id] = VcpuPhase::Running;
                    }
                    return !st.stopped;
                }
                state = self.shared.state.lock();
                if state.stopped {
                    if state.phases[vcpu_id] != VcpuPhase::Exited {
                        state.phases[vcpu_id] = VcpuPhase::Running;
                    }
                    return false;
                }
                if state.wake_seq != observed_seq {
                    if state.phases[vcpu_id] != VcpuPhase::Exited {
                        state.phases[vcpu_id] = VcpuPhase::Running;
                    }
                    return true;
                }
                if state.event_seq != ev_before {
                    continue;
                }
                self.shared.cv.wait(&mut state);
                continue;
            }

            self.shared.cv.wait(&mut state);
            if state.stopped {
                if state.phases[vcpu_id] != VcpuPhase::Exited {
                    state.phases[vcpu_id] = VcpuPhase::Running;
                }
                return false;
            }
            if state.wake_seq != observed_seq {
                if state.phases[vcpu_id] != VcpuPhase::Exited {
                    state.phases[vcpu_id] = VcpuPhase::Running;
                }
                return true;
            }
            observed_seq = state.wake_seq;
            drop(state);
            if has_pending_wake() {
                let mut st = self.shared.state.lock();
                if st.phases[vcpu_id] != VcpuPhase::Exited {
                    st.phases[vcpu_id] = VcpuPhase::Running;
                }
                return !st.stopped;
            }
            state = self.shared.state.lock();
        }
    }

    fn mark_wfi_running_locked(state: &mut SchedulerState) {
        for phase in &mut state.phases {
            if matches!(*phase, VcpuPhase::InWfi | VcpuPhase::CoordWfi) {
                *phase = VcpuPhase::Running;
            }
        }
    }

    /// Wake vCPUs parked in WFI after an interrupt, monitor pause, or external
    /// event arrives.
    ///
    /// Transitions parked WFI slots back to running immediately under the
    /// scheduler lock so subsequent turn handoffs deterministically select
    /// awakened siblings regardless of host thread wakeup latency.
    pub fn wake_all(&self) {
        let mut state = self.shared.state.lock();
        state.wake_seq = state.wake_seq.wrapping_add(1);
        Self::mark_wfi_running_locked(&mut state);
        self.shared.cv.notify_all();
    }

    /// Park `vcpu_id` in paused state (for monitor or GDB pause) so it cannot
    /// block sibling vCPUs at quantum barriers.
    pub fn enter_pause(&self, vcpu_id: usize) {
        let _ = self.enter_pause_phase(vcpu_id, VcpuPhase::Paused);
    }

    /// Park `vcpu_id` in coordinated WFI state and return the current wake
    /// sequence number so a coordinated caller can register WFI externally
    /// before blocking in [`Self::wait_paused_since`] without missing a
    /// wakeup.
    pub fn enter_pause_seq(&self, vcpu_id: usize) -> u64 {
        self.enter_pause_phase(vcpu_id, VcpuPhase::CoordWfi)
    }

    fn enter_pause_phase(&self, vcpu_id: usize, phase: VcpuPhase) -> u64 {
        let mut state = self.shared.state.lock();
        if vcpu_id >= state.phases.len()
            || state.phases[vcpu_id] == VcpuPhase::Exited
        {
            return state.wake_seq;
        }
        state.phases[vcpu_id] = phase;
        if state.turn == vcpu_id {
            self.shared.turn_active.store(false, Ordering::Release);
            Self::advance_turn_locked(&mut state, vcpu_id);
        }
        let state = self.release_barrier_if_ready(state);
        self.shared.cv.notify_all();
        state.wake_seq
    }

    /// Block a paused `vcpu_id` until `wake_seq` advances beyond
    /// `observed_seq`, `has_pending_wake()` returns `true`, or the scheduler
    /// stops. Returns `true` if woken, `false` if stopped or exited.
    pub fn wait_paused_since(
        &self,
        vcpu_id: usize,
        mut observed_seq: u64,
        has_pending_wake: impl Fn() -> bool,
    ) -> bool {
        let mut state = self.shared.state.lock();
        loop {
            if state.stopped {
                return false;
            }
            if vcpu_id < state.phases.len()
                && state.phases[vcpu_id] == VcpuPhase::Exited
            {
                return false;
            }
            if state.wake_seq != observed_seq {
                return true;
            }
            drop(state);
            if has_pending_wake() {
                let st = self.shared.state.lock();
                return !st.stopped
                    && (vcpu_id >= st.phases.len()
                        || st.phases[vcpu_id] != VcpuPhase::Exited);
            }
            state = self.shared.state.lock();
            if state.stopped {
                return false;
            }
            if vcpu_id < state.phases.len()
                && state.phases[vcpu_id] == VcpuPhase::Exited
            {
                return false;
            }
            if state.wake_seq != observed_seq {
                return true;
            }
            observed_seq = state.wake_seq;
            self.shared.cv.wait(&mut state);
        }
    }

    /// Resume `vcpu_id` from paused state back to running.
    pub fn leave_pause(&self, vcpu_id: usize) {
        let mut state = self.shared.state.lock();
        if vcpu_id >= state.phases.len()
            || state.phases[vcpu_id] == VcpuPhase::Exited
        {
            return;
        }
        if matches!(
            state.phases[vcpu_id],
            VcpuPhase::Paused | VcpuPhase::CoordWfi
        ) {
            state.phases[vcpu_id] = VcpuPhase::Running;
            self.shared.cv.notify_all();
        }
    }

    /// Transition a single vCPU slot back to running without disturbing
    /// sibling vCPU slots.
    pub fn mark_running(&self, vcpu_id: usize) {
        let mut state = self.shared.state.lock();
        if vcpu_id >= state.phases.len() || state.stopped {
            return;
        }
        state.phases[vcpu_id] = VcpuPhase::Running;
        self.shared.cv.notify_all();
    }

    /// Remove a finished vCPU from quantum barrier participation.
    pub fn mark_exited(&self, vcpu_id: usize) {
        self.mark_exited_with_insns(vcpu_id, 0);
    }

    /// Deposit any remaining instructions from `vcpu_id` and remove it from
    /// quantum barrier participation.
    pub fn mark_exited_with_insns(&self, vcpu_id: usize, insns: u64) {
        let mut state = self.shared.state.lock();
        if vcpu_id < state.pending_insns.len() {
            state.pending_insns[vcpu_id] =
                state.pending_insns[vcpu_id].saturating_add(insns);
        }
        if vcpu_id >= state.phases.len() {
            drop(state);
            if insns > 0 {
                self.clock.advance_by_insns(insns);
            }
            return;
        }
        state.phases[vcpu_id] = VcpuPhase::Exited;
        if state.turn == vcpu_id {
            self.shared.turn_active.store(false, Ordering::Release);
            Self::advance_turn_locked(&mut state, vcpu_id);
        }
        state = self.release_barrier_if_ready(state);
        let all_exited = state.phases.iter().all(|&p| p == VcpuPhase::Exited);
        if (all_exited || state.stopped) && !state.committing {
            let total = Self::take_pending_insns(&mut state);
            self.shared.cv.notify_all();
            drop(state);
            if total > 0 {
                self.clock.advance_by_insns(total);
            }
            return;
        }
        self.shared.cv.notify_all();
    }

    /// Unblock all waiting vCPUs and mark the scheduler stopped.
    pub fn stop(&self) {
        let mut state = self.shared.state.lock();
        state.stopped = true;
        self.shared.turn_active.store(false, Ordering::Release);
        self.shared.cv.notify_all();
    }

    /// Reset stopped and exited state so the scheduler can run after reboot.
    pub fn reset(&self) {
        let mut state = self.shared.state.lock();
        state.stopped = false;
        state.warping = false;
        state.committing = false;
        state.turn = 0;
        self.shared.turn_active.store(false, Ordering::Release);
        state.generation = state.generation.wrapping_add(1);
        state.wake_seq = state.wake_seq.wrapping_add(1);
        state.event_seq = state.event_seq.wrapping_add(1);
        state.phases.fill(VcpuPhase::Running);
        state.pending_insns.fill(0);
        self.shared.cv.notify_all();
    }

    fn take_pending_insns(state: &mut SchedulerState) -> u64 {
        let mut total = 0u64;
        for slot in &mut state.pending_insns {
            total = total.saturating_add(*slot);
            *slot = 0;
        }
        total
    }

    fn barrier_ready(state: &SchedulerState) -> bool {
        if state.committing || state.stopped {
            return false;
        }
        let mut any_waiting = false;
        for &phase in &state.phases {
            match phase {
                VcpuPhase::Running => return false,
                VcpuPhase::AtBarrier => any_waiting = true,
                VcpuPhase::InWfi
                | VcpuPhase::CoordWfi
                | VcpuPhase::Paused
                | VcpuPhase::Exited => {}
            }
        }
        any_waiting
    }

    fn release_barrier_if_ready<'a>(
        &'a self,
        mut state: MutexGuard<'a, SchedulerState>,
    ) -> MutexGuard<'a, SchedulerState> {
        if !Self::barrier_ready(&state) {
            return state;
        }
        state.committing = true;
        let total = Self::take_pending_insns(&mut state);
        drop(state);

        if total > 0 {
            self.clock.advance_by_insns(total);
        }

        state = self.shared.state.lock();
        state.committing = false;
        state.generation = state.generation.wrapping_add(1);
        for phase in &mut state.phases {
            if *phase == VcpuPhase::AtBarrier {
                *phase = VcpuPhase::Running;
            }
        }
        self.shared.cv.notify_all();
        state
    }

    fn all_active_in_wfi(state: &SchedulerState) -> bool {
        let mut any_wfi = false;
        for &phase in &state.phases {
            match phase {
                VcpuPhase::Running
                | VcpuPhase::AtBarrier
                | VcpuPhase::CoordWfi
                | VcpuPhase::Paused => return false,
                VcpuPhase::InWfi => any_wfi = true,
                VcpuPhase::Exited => {}
            }
        }
        any_wfi
    }
}
