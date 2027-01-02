//! Unified peripheral clock source, device clock tree, and shared clock
//! registry.
//!
//! Peripheral device models interact with [`ClockSource`] and [`DeviceClock`]
//! without depending on whether the enclosing machine executes on host time
//! or a coordinated deterministic [`VirtualClock`].

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use machina_core::event_queue::{EventId, EventQueue};
use machina_core::vtime::{VirtualClock, VirtualTimeConfig, PS_PER_NS};

/// Handle identifying a scheduled one shot timer callback on a [`ClockSource`].
#[derive(Clone)]
pub struct TimerToken {
    queue: Weak<EventQueue>,
    id: EventId,
}

impl TimerToken {
    /// Cancels this scheduled timer if it has not yet fired.
    pub fn cancel(&self) -> bool {
        self.queue
            .upgrade()
            .is_some_and(|queue| queue.cancel(self.id))
    }
}

/// Callback invoked whenever a [`ClockSource`] binds or unbinds a machine
/// level [`VirtualClock`].
pub type ClockRebindListener =
    Arc<dyn Fn(Option<Arc<VirtualClock>>) + Send + Sync>;

struct ClockSourceInner {
    local_clock: Arc<VirtualClock>,
    bound_clock: Option<Arc<VirtualClock>>,
    rebind_listeners: Vec<(ClockListenerId, ClockRebindListener)>,
    next_listener_id: ClockListenerId,
}

/// Unified peripheral timebase handle.
///
/// Supports reading current time, scheduling one shot callbacks, advancing
/// local test time, and transparently following machine level [`VirtualClock`]
/// bindings without exposing scheduler or time domain internals to device
/// models.
#[derive(Clone)]
pub struct ClockSource {
    inner: Arc<Mutex<ClockSourceInner>>,
}

impl Default for ClockSource {
    fn default() -> Self {
        Self::new()
    }
}

impl ClockSource {
    /// Creates a standalone clock source starting at 0 ns.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(ClockSourceInner {
                local_clock: Arc::new(VirtualClock::new(
                    VirtualTimeConfig::default(),
                )),
                bound_clock: None,
                rebind_listeners: Vec::new(),
                next_listener_id: 1,
            })),
        }
    }

    /// Creates a clock source already bound to `clock`.
    #[must_use]
    pub fn from_virtual_clock(clock: Arc<VirtualClock>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ClockSourceInner {
                local_clock: Arc::clone(&clock),
                bound_clock: Some(clock),
                rebind_listeners: Vec::new(),
                next_listener_id: 1,
            })),
        }
    }

    /// Returns the currently active backing [`VirtualClock`].
    #[must_use]
    pub fn active_clock(&self) -> Arc<VirtualClock> {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .bound_clock
            .as_ref()
            .map_or_else(|| Arc::clone(&guard.local_clock), Arc::clone)
    }

    /// Returns the machine bound [`VirtualClock`], if one is attached.
    #[must_use]
    pub fn bound_virtual_clock(&self) -> Option<Arc<VirtualClock>> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bound_clock
            .clone()
    }

    /// Binds or unbinds the active machine [`VirtualClock`] and notifies all
    /// registered peripheral timers outside the lock.
    pub fn bind_virtual_clock(&self, clock: Option<Arc<VirtualClock>>) {
        let listeners: Vec<ClockRebindListener> = {
            let mut guard =
                self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.bound_clock = clock.clone();
            guard
                .rebind_listeners
                .iter()
                .map(|(_, cb)| Arc::clone(cb))
                .collect()
        };
        for listener in listeners {
            listener(clock.clone());
        }
    }

    /// Registers a listener invoked whenever the machine [`VirtualClock`]
    /// binding changes.
    pub fn add_rebind_listener(
        &self,
        cb: ClockRebindListener,
    ) -> ClockListenerId {
        let mut guard =
            self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let id = guard.next_listener_id;
        guard.next_listener_id = guard.next_listener_id.wrapping_add(1);
        guard.rebind_listeners.push((id, cb));
        id
    }

    /// Removes a previously registered rebind listener.
    pub fn remove_rebind_listener(&self, id: ClockListenerId) -> bool {
        let mut guard =
            self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let before = guard.rebind_listeners.len();
        guard
            .rebind_listeners
            .retain(|(entry_id, _)| *entry_id != id);
        guard.rebind_listeners.len() != before
    }

    /// Returns current time in nanoseconds.
    #[must_use]
    pub fn now_ns(&self) -> u64 {
        self.active_clock().now_ns()
    }

    /// Returns current time in picoseconds.
    #[must_use]
    pub fn now_ps(&self) -> u128 {
        self.active_clock().now_ps()
    }

    /// Advances the active clock by `delta_ns` nanoseconds, dispatches all due
    /// timers, and returns the updated timestamp in nanoseconds.
    pub fn advance_ns(&self, delta_ns: u64) -> u64 {
        let delta_ps = u128::from(delta_ns).saturating_mul(PS_PER_NS);
        (self.active_clock().advance_ps(delta_ps) / PS_PER_NS) as u64
    }

    /// Advances the active clock by `delta_ps` picoseconds, dispatches all due
    /// timers, and returns the updated timestamp in picoseconds.
    pub fn advance_ps(&self, delta_ps: u128) -> u128 {
        self.active_clock().advance_ps(delta_ps)
    }

    /// Schedules a one shot callback at absolute timestamp `at_ns` nanoseconds.
    pub fn schedule_ns(
        &self,
        at_ns: u64,
        callback: impl FnOnce() + Send + 'static,
    ) -> TimerToken {
        let at_ps = u128::from(at_ns).saturating_mul(PS_PER_NS);
        let queue = self.active_clock().event_queue();
        let slot = Mutex::new(Some(callback));
        let id = queue.schedule_ps(
            at_ps,
            Some("clock-source"),
            Arc::new(move |_| {
                if let Some(cb) =
                    slot.lock().unwrap_or_else(PoisonError::into_inner).take()
                {
                    cb();
                }
            }),
        );
        TimerToken {
            queue: Arc::downgrade(&queue),
            id,
        }
    }

    /// Schedules a one shot callback `delay_ns` nanoseconds from now.
    pub fn schedule_after_ns(
        &self,
        delay_ns: u64,
        callback: impl FnOnce() + Send + 'static,
    ) -> TimerToken {
        let at_ns = self.now_ns().saturating_add(delay_ns);
        self.schedule_ns(at_ns, callback)
    }

    /// Cancels a previously scheduled timer token.
    pub fn cancel(&self, token: &TimerToken) -> bool {
        token.cancel()
    }
}

/// Snapshot of a clock transition delivered to registered listeners.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockChange {
    pub old_freq_hz: u64,
    pub new_freq_hz: u64,
    pub old_enabled: bool,
    pub new_enabled: bool,
}

impl ClockChange {
    const fn changed(self) -> bool {
        self.old_freq_hz != self.new_freq_hz
            || self.old_enabled != self.new_enabled
    }
}

/// Identifier returned when registering a listener on a [`DeviceClock`].
pub type ClockListenerId = u64;

/// Callback invoked after a clock frequency or enable transition.
pub type ClockListener = Arc<dyn Fn(ClockChange) + Send + Sync>;

type PendingNotifications = Vec<(ClockChange, Vec<ClockListener>)>;

/// A device clock with configurable frequency, enable state, child
/// propagation, and change listeners.
pub struct DeviceClock {
    freq_hz: u64,
    enabled: bool,
    children: Vec<Weak<Mutex<DeviceClock>>>,
    listeners: Vec<(ClockListenerId, ClockListener)>,
    next_listener_id: ClockListenerId,
    clock_source: Option<ClockSource>,
    /// Child frequency = parent_freq * multiplier / divider.
    pub multiplier: u64,
    /// Child frequency = parent_freq * multiplier / divider.
    pub divider: u64,
}

impl DeviceClock {
    /// Creates a new enabled clock at `freq_hz` with a 1:1 ratio and no
    /// children or listeners.
    #[must_use]
    pub fn new(freq_hz: u64) -> Self {
        Self {
            freq_hz,
            enabled: true,
            children: Vec::new(),
            listeners: Vec::new(),
            next_listener_id: 1,
            clock_source: None,
            multiplier: 1,
            divider: 1,
        }
    }

    /// Associates this device clock with a shared [`ClockSource`].
    pub fn set_clock_source(&mut self, source: ClockSource) {
        self.clock_source = Some(source);
    }

    /// Returns the associated [`ClockSource`], if any.
    #[must_use]
    pub fn clock_source(&self) -> Option<ClockSource> {
        self.clock_source.clone()
    }

    /// Current frequency in Hz.
    #[must_use]
    pub fn freq_hz(&self) -> u64 {
        self.freq_hz
    }

    /// Whether the clock is enabled.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Period in nanoseconds (integer division).
    /// Returns 0 when `freq_hz` is 0.
    #[must_use]
    pub fn period_ns(&self) -> u64 {
        if self.freq_hz == 0 {
            return 0;
        }
        1_000_000_000 / self.freq_hz
    }

    /// Subscribes a child clock to this parent.
    /// Dead weak references are pruned on each call.
    pub fn add_child(&mut self, child: &Arc<Mutex<DeviceClock>>) {
        self.children.retain(|w| w.strong_count() > 0);
        self.children.push(Arc::downgrade(child));
    }

    /// Registers a listener invoked whenever this clock changes frequency
    /// or enable state.
    pub fn add_listener(&mut self, cb: ClockListener) -> ClockListenerId {
        let id = self.next_listener_id;
        self.next_listener_id = self.next_listener_id.wrapping_add(1);
        self.listeners.push((id, cb));
        id
    }

    /// Removes a previously registered listener by identifier.
    pub fn remove_listener(&mut self, id: ClockListenerId) -> bool {
        let before = self.listeners.len();
        self.listeners.retain(|(entry_id, _)| *entry_id != id);
        self.listeners.len() != before
    }

    /// Updates `clock`'s frequency, propagates recursively through all
    /// descendant clocks, releases every clock mutex, and notifies all
    /// affected listeners without holding any lock.
    pub fn set_freq(clock: &Arc<Mutex<Self>>, freq_hz: u64) {
        let mut pending = PendingNotifications::new();
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();

        visited.insert(Arc::as_ptr(clock) as usize);
        {
            let mut guard = clock.lock().unwrap();
            let change = ClockChange {
                old_freq_hz: guard.freq_hz,
                new_freq_hz: freq_hz,
                old_enabled: guard.enabled,
                new_enabled: guard.enabled,
            };
            guard.freq_hz = freq_hz;
            guard.collect_notification(change, &mut pending);
            for child in guard.take_live_children() {
                queue.push_back((child, freq_hz));
            }
        }

        // Propagate one mutex at a time so nested locks are never held.
        while let Some((child_arc, parent_freq)) = queue.pop_front() {
            if !visited.insert(Arc::as_ptr(&child_arc) as usize) {
                continue;
            }
            let mut guard = child_arc.lock().unwrap();
            let new_freq =
                scaled_freq(parent_freq, guard.multiplier, guard.divider);
            let change = ClockChange {
                old_freq_hz: guard.freq_hz,
                new_freq_hz: new_freq,
                old_enabled: guard.enabled,
                new_enabled: guard.enabled,
            };
            guard.freq_hz = new_freq;
            guard.collect_notification(change, &mut pending);
            for grandchild in guard.take_live_children() {
                queue.push_back((grandchild, new_freq));
            }
        }

        notify_all(pending);
    }

    /// Updates `clock`'s enable state, propagates recursively through all
    /// descendant clocks, releases every clock mutex, and notifies all
    /// affected listeners without holding any lock.
    pub fn set_enabled(clock: &Arc<Mutex<Self>>, enabled: bool) {
        let mut pending = PendingNotifications::new();
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();

        visited.insert(Arc::as_ptr(clock) as usize);
        {
            let mut guard = clock.lock().unwrap();
            let change = ClockChange {
                old_freq_hz: guard.freq_hz,
                new_freq_hz: guard.freq_hz,
                old_enabled: guard.enabled,
                new_enabled: enabled,
            };
            guard.enabled = enabled;
            guard.collect_notification(change, &mut pending);
            for child in guard.take_live_children() {
                queue.push_back(child);
            }
        }

        // Propagate one mutex at a time so nested locks are never held.
        while let Some(child_arc) = queue.pop_front() {
            if !visited.insert(Arc::as_ptr(&child_arc) as usize) {
                continue;
            }
            let mut guard = child_arc.lock().unwrap();
            let change = ClockChange {
                old_freq_hz: guard.freq_hz,
                new_freq_hz: guard.freq_hz,
                old_enabled: guard.enabled,
                new_enabled: enabled,
            };
            guard.enabled = enabled;
            guard.collect_notification(change, &mut pending);
            for grandchild in guard.take_live_children() {
                queue.push_back(grandchild);
            }
        }

        notify_all(pending);
    }

    fn collect_notification(
        &self,
        change: ClockChange,
        pending: &mut PendingNotifications,
    ) {
        if !change.changed() || self.listeners.is_empty() {
            return;
        }
        let callbacks = self
            .listeners
            .iter()
            .map(|(_, cb)| Arc::clone(cb))
            .collect();
        pending.push((change, callbacks));
    }

    fn take_live_children(&mut self) -> Vec<Arc<Mutex<DeviceClock>>> {
        let mut live = Vec::with_capacity(self.children.len());
        self.children.retain(|weak| {
            if let Some(arc) = weak.upgrade() {
                live.push(arc);
                true
            } else {
                false
            }
        });
        live
    }
}

fn scaled_freq(parent_freq_hz: u64, multiplier: u64, divider: u64) -> u64 {
    if divider == 0 {
        return 0;
    }
    let num = u128::from(parent_freq_hz) * u128::from(multiplier);
    (num / u128::from(divider)).min(u128::from(u64::MAX)) as u64
}

fn notify_all(pending: PendingNotifications) {
    for (change, listeners) in pending {
        for listener in listeners {
            listener(change);
        }
    }
}

#[derive(Default)]
struct ClockRegistryInner {
    by_phandle: HashMap<u32, Arc<Mutex<DeviceClock>>>,
    by_name: BTreeMap<String, Arc<Mutex<DeviceClock>>>,
}

/// Thread safe registry of named and phandle indexed [`DeviceClock`]
/// instances sharing one unified [`ClockSource`].
#[derive(Default)]
pub struct ClockRegistry {
    inner: Mutex<ClockRegistryInner>,
    source: ClockSource,
}

impl ClockRegistry {
    /// Creates an empty clock registry with a fresh [`ClockSource`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the shared [`ClockSource`] managed by this registry.
    #[must_use]
    pub fn clock_source(&self) -> ClockSource {
        self.source.clone()
    }

    /// Binds or unbinds the machine [`VirtualClock`] for all timers and
    /// clocks registered under this registry.
    pub fn bind_virtual_clock(&self, clock: Option<Arc<VirtualClock>>) {
        self.source.bind_virtual_clock(clock);
    }

    /// Registers `clock` under `name` and an optional devicetree `phandle`,
    /// binding it to this registry's shared [`ClockSource`].
    pub fn register(
        &self,
        phandle: impl Into<Option<u32>>,
        name: impl Into<String>,
        clock: Arc<Mutex<DeviceClock>>,
    ) {
        {
            let mut clk_guard =
                clock.lock().unwrap_or_else(PoisonError::into_inner);
            if clk_guard.clock_source().is_none() {
                clk_guard.set_clock_source(self.source.clone());
            }
        }
        let mut guard =
            self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(handle) = phandle.into() {
            guard.by_phandle.insert(handle, Arc::clone(&clock));
        }
        guard.by_name.insert(name.into(), clock);
    }

    /// Looks up a registered clock by its devicetree phandle.
    #[must_use]
    pub fn get_by_phandle(
        &self,
        phandle: u32,
    ) -> Option<Arc<Mutex<DeviceClock>>> {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.by_phandle.get(&phandle).map(Arc::clone)
    }

    /// Looks up a registered clock by name.
    #[must_use]
    pub fn get_by_name(&self, name: &str) -> Option<Arc<Mutex<DeviceClock>>> {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.by_name.get(name).map(Arc::clone)
    }

    /// Returns `(name, freq_hz, enabled)` for every registered clock,
    /// sorted by name.
    #[must_use]
    pub fn list(&self) -> Vec<(String, u64, bool)> {
        let entries: Vec<(String, Arc<Mutex<DeviceClock>>)> = {
            let guard =
                self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard
                .by_name
                .iter()
                .map(|(name, clk)| (name.clone(), Arc::clone(clk)))
                .collect()
        };
        entries
            .into_iter()
            .map(|(name, clk)| {
                let guard = clk.lock().unwrap_or_else(PoisonError::into_inner);
                (name, guard.freq_hz(), guard.enabled())
            })
            .collect()
    }
}
