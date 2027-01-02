//! Device clock model with propagation, change listeners, and a shared
//! thread safe registry.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError, Weak};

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
            multiplier: 1,
            divider: 1,
        }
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
/// instances.
#[derive(Default)]
pub struct ClockRegistry {
    inner: Mutex<ClockRegistryInner>,
}

impl ClockRegistry {
    /// Creates an empty clock registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `clock` under `name` and an optional devicetree `phandle`.
    pub fn register(
        &self,
        phandle: impl Into<Option<u32>>,
        name: impl Into<String>,
        clock: Arc<Mutex<DeviceClock>>,
    ) {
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
