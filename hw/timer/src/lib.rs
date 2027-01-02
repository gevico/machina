//! General purpose periodic and one shot countdown timer.
//!
//! Provides [`Ptimer`], a countdown timer with policy flags, limit reload
//! semantics, [`DeviceClock`] frequency scaling and gating, and a unified
//! [`ClockSource`] integration so peripheral models never manage simulator
//! virtual clocks directly.

#![forbid(unsafe_code)]

pub mod arm_generic;
pub mod dt;
pub mod sifive_pwm;
pub mod sse_counter;
pub mod sse_timer;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use machina_core::device_cell::DeviceRefCell;
use machina_core::event_queue::EventId;
use machina_core::vtime::{
    VirtualClock as CoreVirtualClock, PS_PER_NS, PS_PER_SEC,
};
use machina_hw_core::clock::{
    ClockChange, ClockListenerId, ClockSource, DeviceClock, TimerToken,
};

static NEXT_PTIMER_ID: AtomicU64 = AtomicU64::new(1);

/// Policy flags controlling ptimer trigger/reload behavior.
pub mod policy {
    /// Counter wraps after one full period at zero.
    pub const WRAP_AFTER_ONE_PERIOD: u8 = 1 << 0;
    /// Periodic timer with limit=0 triggers continuously.
    pub const CONTINUOUS_TRIGGER: u8 = 1 << 1;
    /// Setting counter to 0 does not immediately trigger.
    pub const NO_IMMEDIATE_TRIGGER: u8 = 1 << 2;
    /// Setting counter to 0 does not immediately reload.
    pub const NO_IMMEDIATE_RELOAD: u8 = 1 << 3;
    /// Counter value reflects actual value, not value-1.
    pub const NO_COUNTER_ROUND_DOWN: u8 = 1 << 4;
    /// Only a counter decrement to 0 triggers; a write of 0 does not.
    /// Incompatible with NO_IMMEDIATE_TRIGGER.
    pub const TRIGGER_ONLY_ON_DECREMENT: u8 = 1 << 5;
}

/// Timer enabled state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Enabled {
    Disabled = 0,
    Periodic = 1,
    OneShot = 2,
}

/// Callback invoked when the timer expires.
pub type PtimerCallback = Arc<dyn Fn() + Send + Sync>;

/// Ptimer internal state.
struct PtimerState {
    enabled: Enabled,
    limit: u64,
    delta: u64,
    freq_hz: u64,
    period_ns: u64,
    period_frac: u32,
    policy_mask: u8,
    callback: Option<PtimerCallback>,
    in_transaction: bool,
    need_reload: bool,
    /// Sub period residual nanoseconds for drive_ptimer accumulation.
    residual_ns: u64,
    clock_gated: bool,
    vclock: Option<Arc<CoreVirtualClock>>,
    clock_source: Option<(ClockSource, ClockListenerId)>,
    self_weak: Weak<Ptimer>,
    event_tag: String,
    scheduled_event: Option<EventId>,
    event_gen: u64,
    armed_start_ps: Option<u128>,
    armed_expiry_ps: Option<u128>,
    paused_remaining_ps: Option<u128>,
    device_clock: Option<(Arc<Mutex<DeviceClock>>, ClockListenerId)>,
}

/// Handle for a scheduled ptimer on a [`ClockSource`].
///
/// Dropping the handle cancels any pending timer callback.
pub struct PtimerHandle {
    token: std::sync::Mutex<Option<TimerToken>>,
}

/// A general-purpose periodic/one-shot countdown timer.
///
/// Driven by a virtual clock — the caller must call [`tick`](Ptimer::tick)
/// or the timer can be advanced externally via [`step`](Ptimer::step).
///
/// Uses a transaction-based API: all state-modifying calls
/// (`set_limit`, `set_count`, `set_period`, `run`, `stop`)
/// must be wrapped in [`begin`](Ptimer::begin) /
/// [`commit`](Ptimer::commit).
pub struct Ptimer {
    inner: DeviceRefCell<PtimerState>,
}

impl Ptimer {
    /// Create a new ptimer with the given callback and policy mask.
    #[must_use]
    pub fn new(callback: Option<PtimerCallback>, policy_mask: u8) -> Arc<Self> {
        let id = NEXT_PTIMER_ID.fetch_add(1, Ordering::Relaxed);
        Self::new_named(format!("ptimer-{id}"), callback, policy_mask)
    }

    /// Create a new ptimer with an explicit event tag, callback, and policy
    /// mask.
    #[must_use]
    pub fn new_named(
        tag: impl Into<String>,
        callback: Option<PtimerCallback>,
        policy_mask: u8,
    ) -> Arc<Self> {
        let event_tag = tag.into();
        Arc::new_cyclic(|weak| Self {
            inner: DeviceRefCell::new(PtimerState {
                enabled: Enabled::Disabled,
                limit: 0,
                delta: 0,
                freq_hz: 0,
                period_ns: 0,
                period_frac: 0,
                policy_mask,
                callback,
                in_transaction: false,
                need_reload: false,
                residual_ns: 0,
                clock_gated: false,
                vclock: None,
                clock_source: None,
                self_weak: Weak::clone(weak),
                event_tag,
                scheduled_event: None,
                event_gen: 0,
                armed_start_ps: None,
                armed_expiry_ps: None,
                paused_remaining_ps: None,
                device_clock: None,
            }),
        })
    }

    /// Attach a unified [`ClockSource`] so this timer automatically follows
    /// machine level virtual time bindings without exposing virtual clocks to
    /// peripheral models.
    pub fn attach_clock_source(
        &self,
        source: ClockSource,
        tag: impl Into<String>,
    ) {
        self.detach_clock_source();
        let weak = self.inner.borrow().self_weak.clone();
        let bound = source.bound_virtual_clock();
        let listener_id = source.add_rebind_listener(Arc::new(move |vc| {
            if let Some(ptimer) = weak.upgrade() {
                ptimer.apply_virtual_clock(vc);
            }
        }));
        {
            let mut s = self.inner.borrow();
            s.event_tag = tag.into();
            s.clock_source = Some((source, listener_id));
        }
        self.apply_virtual_clock(bound);
    }

    /// Detach any attached [`ClockSource`], materialize elapsed countdown
    /// ticks, and cancel pending expiry events.
    pub fn detach_clock_source(&self) {
        let prev_source = self.inner.borrow().clock_source.take();
        if let Some((source, id)) = prev_source {
            source.remove_rebind_listener(id);
        }
        self.apply_virtual_clock(None);
    }

    /// Return the attached [`ClockSource`], if any.
    #[must_use]
    pub fn clock_source(&self) -> Option<ClockSource> {
        self.inner
            .borrow()
            .clock_source
            .as_ref()
            .map(|(src, _)| src.clone())
    }

    fn apply_virtual_clock(&self, clock: Option<Arc<CoreVirtualClock>>) {
        let now_ps = self.vclock_now_ps();
        let prev = {
            let mut s = self.inner.borrow();
            s.materialize_elapsed(now_ps);
            s.event_gen = s.event_gen.wrapping_add(1);
            s.armed_start_ps = None;
            s.armed_expiry_ps = None;
            s.paused_remaining_ps = None;
            let eid = s.scheduled_event.take();
            let vc = s.vclock.take();
            s.vclock = clock;
            (vc, eid)
        };
        if let (Some(vc), Some(eid)) = prev {
            vc.event_queue().cancel(eid);
        }
        self.sync_virtual_event();
    }

    /// Attach a [`DeviceClock`] so frequency changes rescale pending event
    /// queue expirations, clock gating pauses or resumes countdown cleanly,
    /// and any [`ClockSource`] carried by `clock` is bound automatically.
    pub fn attach_device_clock(&self, clock: Arc<Mutex<DeviceClock>>) {
        self.detach_device_clock();
        let weak = self.inner.borrow().self_weak.clone();
        let (freq_hz, enabled, clock_source, listener_id) = {
            let mut guard = clock.lock().expect("DeviceClock lock poisoned");
            let freq_hz = guard.freq_hz();
            let enabled = guard.enabled();
            let clock_source = guard.clock_source();
            let listener_id = guard.add_listener(Arc::new(move |change| {
                if let Some(ptimer) = weak.upgrade() {
                    ptimer.on_device_clock_change(change);
                }
            }));
            (freq_hz, enabled, clock_source, listener_id)
        };
        let tag = {
            let mut s = self.inner.borrow();
            s.set_freq_hz_inner(freq_hz);
            s.clock_gated = !enabled;
            s.device_clock = Some((clock, listener_id));
            s.event_tag.clone()
        };
        if let Some(source) = clock_source {
            self.attach_clock_source(source, tag);
        } else {
            self.sync_virtual_event();
        }
    }

    /// Detach any attached [`DeviceClock`] and remove its change listener.
    pub fn detach_device_clock(&self) {
        let prev = {
            let mut s = self.inner.borrow();
            s.clock_gated = false;
            s.paused_remaining_ps = None;
            s.device_clock.take()
        };
        if let Some((clock, id)) = prev {
            if let Ok(mut guard) = clock.lock() {
                guard.remove_listener(id);
            }
        }
        self.sync_virtual_event();
    }

    /// Return the attached [`DeviceClock`], if any.
    #[must_use]
    pub fn device_clock(&self) -> Option<Arc<Mutex<DeviceClock>>> {
        self.inner
            .borrow()
            .device_clock
            .as_ref()
            .map(|(clk, _)| Arc::clone(clk))
    }

    /// Begin a modification transaction.
    ///
    /// Must be paired with [`commit`](Self::commit).
    pub fn begin(&self) {
        let mut s = self.inner.borrow();
        s.in_transaction = true;
    }

    /// Commit a modification transaction.
    ///
    /// Evaluates the timer state after all changes in the transaction
    /// and calls the callback if necessary.
    pub fn commit(&self) {
        let mut s = self.inner.borrow();
        s.in_transaction = false;
        if s.need_reload {
            s.need_reload = false;
            drop(s);
            self.reload(0);
        } else {
            drop(s);
        }
        self.sync_virtual_event();
    }

    fn vclock_now_ps(&self) -> Option<u128> {
        let vc = self.inner.borrow().vclock.clone();
        vc.map(|c| c.now_ps())
    }

    /// Set the timer period in nanoseconds.
    pub fn set_period(&self, period_ns: u64) {
        let now_ps = self.vclock_now_ps();
        let in_tx = {
            let mut s = self.inner.borrow();
            s.materialize_elapsed(now_ps);
            s.freq_hz = 0;
            s.period_ns = period_ns;
            s.period_frac = 0;
            s.in_transaction
        };
        if !in_tx {
            self.sync_virtual_event();
        }
    }

    /// Set the timer frequency in Hz.
    pub fn set_freq(&self, freq_hz: u32) {
        let now_ps = self.vclock_now_ps();
        let in_tx = {
            let mut s = self.inner.borrow();
            s.materialize_elapsed(now_ps);
            s.set_freq_hz_inner(u64::from(freq_hz));
            s.in_transaction
        };
        if !in_tx {
            self.sync_virtual_event();
        }
    }

    /// Return the current limit (reload value).
    #[must_use]
    pub fn get_limit(&self) -> u64 {
        self.inner.borrow().limit
    }

    /// Set the limit.
    ///
    /// If `reload` is true, also resets the counter to the new limit.
    pub fn set_limit(&self, limit: u64, reload: bool) {
        let now_ps = if reload { None } else { self.vclock_now_ps() };
        let in_tx = {
            let mut s = self.inner.borrow();
            s.limit = limit;
            if reload {
                s.delta = limit;
                s.armed_start_ps = None;
            } else {
                s.materialize_elapsed(now_ps);
            }
            if s.delta == 0 && s.need_reload_if_enabled() {
                s.need_reload = true;
            }
            s.in_transaction
        };
        if !in_tx {
            self.sync_virtual_event();
        }
    }

    /// Return the current counter value.
    #[must_use]
    pub fn get_count(&self) -> u64 {
        let vclock = self.inner.borrow().vclock.clone();
        let now_ps = vclock.as_ref().map(|vc| vc.now_ps());
        let s = self.inner.borrow();
        let mut live_delta = s.delta;
        if s.enabled != Enabled::Disabled && !s.clock_gated {
            if let (Some(now), Some(start)) = (now_ps, s.armed_start_ps) {
                let elapsed = s.elapsed_ticks(now.saturating_sub(start));
                live_delta = live_delta.saturating_sub(elapsed);
            }
        }
        if s.enabled != Enabled::Disabled
            && s.policy_mask & policy::NO_COUNTER_ROUND_DOWN == 0
        {
            // In legacy mode, counter is one less than actual.
            live_delta.saturating_sub(1)
        } else {
            live_delta
        }
    }

    /// Set the counter value.
    pub fn set_count(&self, count: u64) {
        let in_tx = {
            let mut s = self.inner.borrow();
            s.delta = count;
            s.armed_start_ps = None;
            if s.delta == 0 && s.need_reload_if_enabled() {
                s.need_reload = true;
            }
            s.in_transaction
        };
        if !in_tx {
            self.sync_virtual_event();
        }
    }

    /// Start the timer.
    ///
    /// When `oneshot` is true the timer stops after one expiry; otherwise the
    /// timer reloads and continues.
    pub fn run(&self, oneshot: bool) {
        let in_tx = {
            let mut s = self.inner.borrow();
            s.enabled = if oneshot {
                Enabled::OneShot
            } else {
                Enabled::Periodic
            };
            if s.delta == 0 && s.need_reload_if_enabled() {
                s.need_reload = true;
            }
            s.in_transaction
        };
        if !in_tx {
            self.sync_virtual_event();
        }
    }

    /// Stop the timer.
    pub fn stop(&self) {
        let now_ps = self.vclock_now_ps();
        let in_tx = {
            let mut s = self.inner.borrow();
            s.materialize_elapsed(now_ps);
            s.enabled = Enabled::Disabled;
            s.in_transaction
        };
        if !in_tx {
            self.sync_virtual_event();
        }
    }

    /// Return true if the timer is currently running.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.inner.borrow().enabled != Enabled::Disabled
    }

    /// Return true if an attached [`DeviceClock`] is currently gated off.
    #[must_use]
    pub fn is_clock_gated(&self) -> bool {
        self.inner.borrow().clock_gated
    }

    /// Step the timer forward by one tick (one period).
    ///
    /// Decrements the counter and triggers the callback if it reaches
    /// zero. Returns true if the callback was invoked.
    #[must_use]
    pub fn tick(&self) -> bool {
        let s = self.inner.borrow();
        if s.enabled == Enabled::Disabled || s.clock_gated || s.period_ns == 0 {
            return false;
        }
        if s.delta == 0 {
            return false;
        }
        drop(s);

        let mut s = self.inner.borrow();
        s.delta = s.delta.saturating_sub(1);

        if s.delta == 0 {
            let was_oneshot = s.enabled == Enabled::OneShot;
            let callback = s.callback.clone();
            drop(s);

            // Invoke callback outside the borrow
            if let Some(ref cb) = callback {
                cb();
            }

            let mut s = self.inner.borrow();
            if was_oneshot {
                s.enabled = Enabled::Disabled;
            } else {
                // Reload for periodic
                s.delta = s.limit;
                if s.delta == 0
                    && s.policy_mask & policy::CONTINUOUS_TRIGGER == 0
                {
                    s.enabled = Enabled::Disabled;
                }
            }
            return true;
        }
        false
    }

    /// Step the timer forward by `ticks` periods.
    ///
    /// Returns the number of times the callback was invoked.
    #[must_use]
    pub fn step(&self, ticks: u64) -> u64 {
        if self.is_clock_gated() {
            return 0;
        }
        let mut count = 0;
        for _ in 0..ticks {
            if self.tick() {
                count += 1;
            }
            if !self.is_enabled() || self.is_clock_gated() {
                break;
            }
        }
        count
    }
}

impl PtimerState {
    fn materialize_elapsed(&mut self, now_ps: Option<u128>) {
        if !self.clock_gated {
            if let (Some(now), Some(start)) =
                (now_ps, self.armed_start_ps.take())
            {
                let elapsed = self.elapsed_ticks(now.saturating_sub(start));
                self.delta = self.delta.saturating_sub(elapsed);
            }
        }
    }

    fn need_reload_if_enabled(&self) -> bool {
        self.enabled != Enabled::Disabled
            && self.policy_mask & policy::NO_IMMEDIATE_TRIGGER == 0
    }

    fn set_freq_hz_inner(&mut self, freq_hz: u64) {
        self.freq_hz = freq_hz;
        if let Some(period_ns) = 1_000_000_000u64.checked_div(freq_hz) {
            self.period_ns = period_ns;
            let rem = 1_000_000_000u64 % freq_hz;
            self.period_frac = (((u128::from(rem) << 32) / u128::from(freq_hz))
                & 0xFFFF_FFFF) as u32;
        } else {
            self.period_ns = 0;
            self.period_frac = 0;
        }
    }

    fn ticks_to_ps(&self, ticks: u64) -> Option<u128> {
        if ticks == 0 {
            return Some(0);
        }
        if self.freq_hz > 0 {
            return Some(CoreVirtualClock::ps_for_ticks(ticks, self.freq_hz));
        }
        if self.period_ns > 0 {
            return Some(
                u128::from(ticks)
                    .saturating_mul(u128::from(self.period_ns))
                    .saturating_mul(PS_PER_NS),
            );
        }
        None
    }

    fn elapsed_ticks(&self, elapsed_ps: u128) -> u64 {
        if elapsed_ps == 0 {
            return 0;
        }
        if self.freq_hz > 0 {
            let f = u128::from(self.freq_hz);
            let secs = elapsed_ps / PS_PER_SEC;
            let rem = elapsed_ps % PS_PER_SEC;
            let whole = secs.saturating_mul(f);
            let frac = (rem * f) / PS_PER_SEC;
            return whole.saturating_add(frac).min(u128::from(u64::MAX)) as u64;
        }
        if self.period_ns > 0 {
            let period_ps = u128::from(self.period_ns) * PS_PER_NS;
            return (elapsed_ps / period_ps).min(u128::from(u64::MAX)) as u64;
        }
        0
    }
}

fn scale_u128_by_u64_ratio(value: u128, num: u64, den: u64) -> u128 {
    let Some(q) = value.checked_div(u128::from(den)) else {
        return value;
    };
    let n = u128::from(num);
    let d = u128::from(den);
    let r = value % d;
    q.saturating_mul(n).saturating_add((r * n) / d)
}

impl Drop for Ptimer {
    fn drop(&mut self) {
        let (vclock, eid, clock_source, dev_clock) = {
            let mut s = self.inner.borrow();
            (
                s.vclock.take(),
                s.scheduled_event.take(),
                s.clock_source.take(),
                s.device_clock.take(),
            )
        };
        if let (Some(vc), Some(eid)) = (vclock, eid) {
            vc.event_queue().cancel(eid);
        }
        if let Some((source, id)) = clock_source {
            source.remove_rebind_listener(id);
        }
        if let Some((clk, id)) = dev_clock {
            if let Ok(mut guard) = clk.lock() {
                guard.remove_listener(id);
            }
        }
    }
}

/// Drive a Ptimer from a [`ClockSource`] step.
///
/// Advances the clock by `delta_ns`, then ticks the ptimer once
/// for each full period elapsed. Accumulates sub period residual
/// across calls so repeated partial advances eventually fire.
pub fn drive_ptimer(
    ptimer: &Ptimer,
    clock: &ClockSource,
    delta_ns: u64,
) -> u64 {
    clock.advance_ns(delta_ns);
    let period_ns = ptimer.period_ns();
    if period_ns == 0 || !ptimer.is_enabled() || ptimer.is_clock_gated() {
        return 0;
    }
    let mut s = ptimer.inner.borrow();
    let total_ns = s.residual_ns.saturating_add(delta_ns);
    let elapsed = total_ns / period_ns;
    s.residual_ns = total_ns % period_ns;
    drop(s);
    if elapsed == 0 {
        return 0;
    }
    ptimer.step(elapsed)
}

/// Schedule a ptimer on a [`ClockSource`] for periodic or one shot
/// callback driven execution.
///
/// Returns a [`PtimerHandle`] that can cancel the scheduling.
/// Dropping the handle also cancels any pending timer.
pub fn schedule_ptimer(
    ptimer: Arc<Ptimer>,
    clock: ClockSource,
) -> Arc<PtimerHandle> {
    let handle = Arc::new(PtimerHandle {
        token: std::sync::Mutex::new(None),
    });
    schedule_next(&ptimer, &clock, &handle);
    handle
}

/// Internal: schedule the next tick callback.
///
/// Uses a weak handle reference in the callback so that dropping
/// all external `Arc<PtimerHandle>` refs triggers cancellation.
fn schedule_next(
    ptimer: &Arc<Ptimer>,
    clock: &ClockSource,
    handle: &Arc<PtimerHandle>,
) {
    if !ptimer.is_enabled() {
        return;
    }
    let period_ns = ptimer.period_ns();
    if period_ns == 0 {
        return;
    }
    let ptimer_clone = Arc::clone(ptimer);
    let clock_clone = clock.clone();
    let handle_weak = Arc::downgrade(handle);

    let token = clock.schedule_after_ns(period_ns, move || {
        let _ = ptimer_clone.tick();
        if ptimer_clone.is_enabled() {
            if let Some(h) = handle_weak.upgrade() {
                schedule_next(&ptimer_clone, &clock_clone, &h);
            }
        }
    });
    *handle.token.lock().unwrap() = Some(token);
}

impl PtimerHandle {
    /// Cancel the pending timer callback.
    ///
    /// Returns `true` if a timer was cancelled, `false` if no
    /// timer was scheduled.
    pub fn cancel(&self) -> bool {
        let mut slot = self.token.lock().unwrap();
        if let Some(token) = slot.take() {
            token.cancel()
        } else {
            false
        }
    }
}

impl Drop for PtimerHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Ptimer {
    /// Return the current period in nanoseconds.
    #[must_use]
    pub fn period_ns(&self) -> u64 {
        self.inner.borrow().period_ns
    }

    fn sync_virtual_event(&self) {
        let vc = self.inner.borrow().vclock.clone();
        if let Some(vc) = vc {
            let now_ps = vc.now_ps();
            self.sync_virtual_event_at(now_ps);
        }
    }

    fn sync_virtual_event_at(&self, base_ps: u128) {
        let plan = {
            let mut s = self.inner.borrow();
            s.materialize_elapsed(Some(base_ps));
            s.event_gen = s.event_gen.wrapping_add(1);
            let gen = s.event_gen;
            let prev = s.scheduled_event.take();
            s.armed_start_ps = None;
            s.armed_expiry_ps = None;
            s.paused_remaining_ps = None;
            let Some(vc) = s.vclock.clone() else {
                return;
            };
            let arm = if s.enabled != Enabled::Disabled
                && !s.clock_gated
                && s.delta > 0
            {
                s.ticks_to_ps(s.delta).map(|dur| {
                    (dur, s.event_tag.clone(), Weak::clone(&s.self_weak))
                })
            } else {
                None
            };
            (vc, prev, gen, arm)
        };
        let (vc, prev, gen, arm) = plan;
        let eq = vc.event_queue();
        if let Some(eid) = prev {
            eq.cancel(eid);
        }
        let Some((dur_ps, tag, weak)) = arm else {
            return;
        };
        let at_ps = base_ps.saturating_add(dur_ps);
        let eid = eq.schedule_ps(
            at_ps,
            Some(&tag),
            Arc::new(move |fire_ps| {
                if let Some(ptimer) = weak.upgrade() {
                    ptimer.on_virtual_expiry(gen, fire_ps);
                }
            }),
        );
        let keep = {
            let mut s = self.inner.borrow();
            if s.event_gen == gen
                && s.vclock.as_ref().is_some_and(|c| Arc::ptr_eq(c, &vc))
            {
                s.scheduled_event = Some(eid);
                s.armed_start_ps = Some(base_ps);
                s.armed_expiry_ps = Some(at_ps);
                true
            } else {
                false
            }
        };
        if !keep {
            eq.cancel(eid);
        }
    }

    fn on_virtual_expiry(&self, gen: u64, fire_ps: u128) {
        let (was_oneshot, scheduled_expiry_ps, callback) = {
            let mut s = self.inner.borrow();
            if s.event_gen != gen
                || s.enabled == Enabled::Disabled
                || s.clock_gated
            {
                return;
            }
            let scheduled_expiry_ps = s.armed_expiry_ps.unwrap_or(fire_ps);
            s.scheduled_event = None;
            s.armed_start_ps = None;
            s.armed_expiry_ps = None;
            s.delta = 0;
            (
                s.enabled == Enabled::OneShot,
                scheduled_expiry_ps,
                s.callback.clone(),
            )
        };

        if let Some(cb) = callback {
            cb();
        }

        let need_reschedule = {
            let mut s = self.inner.borrow();
            if s.event_gen != gen {
                return;
            }
            if was_oneshot {
                s.enabled = Enabled::Disabled;
                false
            } else {
                s.delta = s.limit;
                if s.delta == 0
                    && s.policy_mask & policy::CONTINUOUS_TRIGGER == 0
                {
                    s.enabled = Enabled::Disabled;
                    false
                } else {
                    if s.delta == 0 {
                        s.delta = 1;
                    }
                    true
                }
            }
        };
        if need_reschedule {
            self.sync_virtual_event_at(scheduled_expiry_ps);
        }
    }

    fn on_device_clock_change(&self, change: ClockChange) {
        let vclock = self.inner.borrow().vclock.clone();
        let now_ps = vclock.as_ref().map(|vc| vc.now_ps());

        enum Action {
            None,
            Cancel(Arc<CoreVirtualClock>, EventId),
            Rescale(Arc<CoreVirtualClock>, EventId, u128, u64, u64),
            Arm(
                Arc<CoreVirtualClock>,
                Option<EventId>,
                u64,
                u128,
                u128,
                String,
                Weak<Ptimer>,
            ),
            Resync,
        }

        let action = {
            let mut s = self.inner.borrow();
            if s.enabled != Enabled::Disabled && !s.clock_gated {
                if let (Some(now), Some(start)) = (now_ps, s.armed_start_ps) {
                    let elapsed = s.elapsed_ticks(now.saturating_sub(start));
                    s.delta = s.delta.saturating_sub(elapsed);
                }
            }

            if change.old_enabled && !change.new_enabled {
                if let (Some(now), Some(expiry)) = (now_ps, s.armed_expiry_ps) {
                    s.paused_remaining_ps = Some(expiry.saturating_sub(now));
                }
                s.clock_gated = true;
                s.set_freq_hz_inner(change.new_freq_hz);
                s.event_gen = s.event_gen.wrapping_add(1);
                s.armed_start_ps = None;
                s.armed_expiry_ps = None;
                match (s.vclock.clone(), s.scheduled_event.take()) {
                    (Some(vc), Some(eid)) => Action::Cancel(vc, eid),
                    _ => Action::None,
                }
            } else if !change.old_enabled && change.new_enabled {
                let prev_freq = s.freq_hz;
                s.clock_gated = false;
                s.set_freq_hz_inner(change.new_freq_hz);
                let paused_rem = s.paused_remaining_ps.take();
                if s.enabled == Enabled::Disabled || s.freq_hz == 0 {
                    Action::None
                } else if let (Some(vc), Some(now)) = (s.vclock.clone(), now_ps)
                {
                    let dur_ps = match paused_rem {
                        Some(rem) => {
                            if prev_freq > 0
                                && change.new_freq_hz > 0
                                && prev_freq != change.new_freq_hz
                            {
                                scale_u128_by_u64_ratio(
                                    rem,
                                    prev_freq,
                                    change.new_freq_hz,
                                )
                            } else {
                                rem
                            }
                        }
                        None => match s.ticks_to_ps(s.delta) {
                            Some(d) => d,
                            None => return,
                        },
                    };
                    s.event_gen = s.event_gen.wrapping_add(1);
                    let gen = s.event_gen;
                    let prev = s.scheduled_event.take();
                    s.armed_start_ps = None;
                    s.armed_expiry_ps = None;
                    Action::Arm(
                        vc,
                        prev,
                        gen,
                        now,
                        dur_ps,
                        s.event_tag.clone(),
                        Weak::clone(&s.self_weak),
                    )
                } else {
                    Action::None
                }
            } else if change.new_enabled
                && change.old_freq_hz != change.new_freq_hz
            {
                s.set_freq_hz_inner(change.new_freq_hz);
                if s.enabled == Enabled::Disabled {
                    Action::None
                } else if change.new_freq_hz == 0 {
                    s.event_gen = s.event_gen.wrapping_add(1);
                    s.armed_start_ps = None;
                    s.armed_expiry_ps = None;
                    match (s.vclock.clone(), s.scheduled_event.take()) {
                        (Some(vc), Some(eid)) => Action::Cancel(vc, eid),
                        _ => Action::None,
                    }
                } else if change.old_freq_hz > 0 {
                    if let (Some(vc), Some(now), Some(eid)) =
                        (s.vclock.clone(), now_ps, s.scheduled_event)
                    {
                        s.armed_start_ps = Some(now);
                        if let Some(expiry) = s.armed_expiry_ps {
                            let rem = expiry.saturating_sub(now);
                            let new_rem = scale_u128_by_u64_ratio(
                                rem,
                                change.old_freq_hz,
                                change.new_freq_hz,
                            );
                            s.armed_expiry_ps =
                                Some(now.saturating_add(new_rem));
                        }
                        Action::Rescale(
                            vc,
                            eid,
                            now,
                            change.old_freq_hz,
                            change.new_freq_hz,
                        )
                    } else if s.scheduled_event.is_some() {
                        Action::None
                    } else {
                        Action::Resync
                    }
                } else {
                    Action::Resync
                }
            } else {
                if !change.new_enabled
                    && change.old_freq_hz != change.new_freq_hz
                {
                    if let Some(rem) = s.paused_remaining_ps {
                        if change.old_freq_hz > 0 && change.new_freq_hz > 0 {
                            s.paused_remaining_ps =
                                Some(scale_u128_by_u64_ratio(
                                    rem,
                                    change.old_freq_hz,
                                    change.new_freq_hz,
                                ));
                        }
                    }
                    s.set_freq_hz_inner(change.new_freq_hz);
                }
                Action::None
            }
        };

        match action {
            Action::None => {}
            Action::Cancel(vc, eid) => {
                vc.event_queue().cancel(eid);
            }
            Action::Rescale(vc, eid, now, old_hz, new_hz) => {
                vc.event_queue().rescale_event(eid, now, old_hz, new_hz);
            }
            Action::Arm(vc, prev, gen, now, dur_ps, tag, weak) => {
                let eq = vc.event_queue();
                if let Some(eid) = prev {
                    eq.cancel(eid);
                }
                let at_ps = now.saturating_add(dur_ps);
                let eid = eq.schedule_ps(
                    at_ps,
                    Some(&tag),
                    Arc::new(move |fire_ps| {
                        if let Some(ptimer) = weak.upgrade() {
                            ptimer.on_virtual_expiry(gen, fire_ps);
                        }
                    }),
                );
                let keep = {
                    let mut s = self.inner.borrow();
                    if s.event_gen == gen
                        && s.vclock
                            .as_ref()
                            .is_some_and(|c| Arc::ptr_eq(c, &vc))
                    {
                        s.scheduled_event = Some(eid);
                        s.armed_start_ps = Some(now);
                        s.armed_expiry_ps = Some(at_ps);
                        true
                    } else {
                        false
                    }
                };
                if !keep {
                    eq.cancel(eid);
                }
            }
            Action::Resync => self.sync_virtual_event(),
        }
    }

    /// Internal reload logic.
    fn reload(&self, delta_adjust: i32) {
        let mut s = self.inner.borrow();

        let suppress_trigger = delta_adjust == 0
            && s.policy_mask & policy::TRIGGER_ONLY_ON_DECREMENT != 0;

        if s.delta == 0
            && s.policy_mask & policy::NO_IMMEDIATE_TRIGGER == 0
            && !suppress_trigger
        {
            let callback = s.callback.clone();
            drop(s);
            if let Some(ref cb) = callback {
                cb();
            }
            s = self.inner.borrow();
        }

        let delta = s.delta;
        let period_ns = s.period_ns;
        let period_frac = s.period_frac;

        if delta == 0 && s.policy_mask & policy::NO_IMMEDIATE_RELOAD == 0 {
            s.delta = s.limit;
        }

        if period_ns == 0 && period_frac == 0 {
            s.enabled = Enabled::Disabled;
            return;
        }

        if s.policy_mask & policy::WRAP_AFTER_ONE_PERIOD != 0
            && delta_adjust >= 0
        {
            s.delta += delta_adjust as u64;
        }

        if s.delta == 0
            && s.policy_mask & policy::CONTINUOUS_TRIGGER != 0
            && s.enabled == Enabled::Periodic
            && s.limit == 0
        {
            s.delta = 1;
        }

        if s.delta == 0
            && s.policy_mask & policy::NO_IMMEDIATE_TRIGGER != 0
            && delta_adjust >= 0
        {
            s.delta = 1;
        }

        if s.delta == 0
            && s.policy_mask & policy::NO_IMMEDIATE_RELOAD != 0
            && s.enabled == Enabled::Periodic
            && s.limit != 0
        {
            s.delta = 1;
        }

        if s.delta == 0 {
            s.enabled = Enabled::Disabled;
        }
    }
}
