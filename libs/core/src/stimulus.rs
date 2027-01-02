//! Deterministic stimulus event queue synchronized with virtual time.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::event_queue::{EventCallback, EventId};
use crate::vtime::VirtualClock;

/// Event queue tag used for stimulus events scheduled on a [`VirtualClock`].
pub const STIMULUS_EVENT_TAG: &str = "stimulus";

/// Optional callback invoked outside internal locks when a scheduled stimulus
/// event becomes due on the attached [`VirtualClock`].
pub type StimulusCallback = Arc<dyn Fn(StimulusEvent, u128) + Send + Sync>;

/// External device or bus input delivered at a deterministic virtual time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StimulusAction {
    /// Feed bytes into a serial UART receive FIFO.
    UartRx { serial: usize, bytes: Vec<u8> },
    /// Drive a GPIO pin to a logic level on a named device.
    GpioPin {
        device: String,
        pin: u32,
        level: bool,
    },
    /// Deliver an opaque message payload to a named target.
    Message { target: String, payload: Vec<u8> },
}

/// Scheduled stimulus event with a deterministic tie breaking identifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StimulusEvent {
    pub id: u64,
    pub at_ps: u128,
    pub action: StimulusAction,
}

struct StimulusQueueInner {
    next_id: u64,
    events: BTreeMap<(u128, u64), StimulusEvent>,
    clock: Option<Arc<VirtualClock>>,
    /// Maps stimulus event ID to its scheduled `EventQueue` handle.
    event_ids: HashMap<u64, EventId>,
}

/// Thread safe priority queue of deterministic timed stimulus events.
pub struct StimulusQueue {
    inner: Arc<Mutex<StimulusQueueInner>>,
    on_due: Arc<Mutex<Option<StimulusCallback>>>,
}

impl StimulusQueue {
    /// Create an empty stimulus queue with no virtual clock attached.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(StimulusQueueInner {
                next_id: 1,
                events: BTreeMap::new(),
                clock: None,
                event_ids: HashMap::new(),
            })),
            on_due: Arc::new(Mutex::new(None)),
        }
    }

    /// Set or clear an optional callback invoked when a scheduled stimulus
    /// event fires on the attached [`VirtualClock`].
    pub fn set_on_due(&self, cb: Option<StimulusCallback>) {
        *self.on_due.lock() = cb;
    }

    /// Attach a virtual clock and register all pending stimuli on its unified
    /// [`crate::event_queue::EventQueue`] under tag `"stimulus"`.
    pub fn attach_virtual_clock(&self, clock: Arc<VirtualClock>) {
        let (prev_clock, prev_ids, pending) = {
            let mut inner = self.inner.lock();
            let prev_clock = inner.clock.replace(Arc::clone(&clock));
            let prev_ids: Vec<EventId> =
                inner.event_ids.drain().map(|(_, eid)| eid).collect();
            let pending: Vec<(u64, u128)> =
                inner.events.values().map(|ev| (ev.id, ev.at_ps)).collect();
            (prev_clock, prev_ids, pending)
        };

        if let Some(prev) = prev_clock {
            let eq = prev.event_queue();
            for eid in prev_ids {
                eq.cancel(eid);
            }
        }

        let eq = clock.event_queue();
        let mut scheduled = Vec::with_capacity(pending.len());
        for (stim_id, at_ps) in pending {
            let eid = eq.schedule_ps(
                at_ps,
                Some(STIMULUS_EVENT_TAG),
                self.make_event_callback(at_ps, stim_id),
            );
            scheduled.push((stim_id, at_ps, eid));
        }

        let mut stale = Vec::new();
        {
            let mut inner = self.inner.lock();
            let same_clock =
                inner.clock.as_ref().is_some_and(|c| Arc::ptr_eq(c, &clock));
            for (stim_id, at_ps, eid) in scheduled {
                if same_clock && inner.events.contains_key(&(at_ps, stim_id)) {
                    inner.event_ids.insert(stim_id, eid);
                } else {
                    stale.push(eid);
                }
            }
        }
        for eid in stale {
            eq.cancel(eid);
        }
    }

    /// Detach any attached virtual clock and cancel pending stimulus events
    /// registered by this queue.
    pub fn detach_virtual_clock(&self) {
        let (prev_clock, prev_ids) = {
            let mut inner = self.inner.lock();
            let prev_clock = inner.clock.take();
            let prev_ids: Vec<EventId> =
                inner.event_ids.drain().map(|(_, eid)| eid).collect();
            (prev_clock, prev_ids)
        };
        if let Some(clock) = prev_clock {
            let eq = clock.event_queue();
            for eid in prev_ids {
                eq.cancel(eid);
            }
        }
    }

    /// Schedule `action` for delivery at `at_ps` picoseconds and return its
    /// event ID.
    pub fn schedule_ps(&self, at_ps: u128, action: StimulusAction) -> u64 {
        let (id, clock) = {
            let mut inner = self.inner.lock();
            let id = inner.next_id;
            inner.next_id = inner.next_id.wrapping_add(1);
            let event = StimulusEvent { id, at_ps, action };
            inner.events.insert((at_ps, id), event);
            (id, inner.clock.clone())
        };

        if let Some(clock) = clock {
            let eq = clock.event_queue();
            let eid = eq.schedule_ps(
                at_ps,
                Some(STIMULUS_EVENT_TAG),
                self.make_event_callback(at_ps, id),
            );
            let keep = {
                let mut inner = self.inner.lock();
                let same_clock = inner
                    .clock
                    .as_ref()
                    .is_some_and(|c| Arc::ptr_eq(c, &clock));
                if same_clock && inner.events.contains_key(&(at_ps, id)) {
                    inner.event_ids.insert(id, eid);
                    true
                } else {
                    false
                }
            };
            if !keep {
                eq.cancel(eid);
            }
        }

        id
    }

    /// Schedule `action` at `tick` under `freq_hz` by converting to picoseconds
    /// and delegating to [`StimulusQueue::schedule_ps`].
    pub fn schedule_at_tick(
        &self,
        tick: u64,
        freq_hz: u64,
        action: StimulusAction,
    ) -> u64 {
        let at_ps = VirtualClock::ps_for_ticks(tick, freq_hz);
        self.schedule_ps(at_ps, action)
    }

    /// Return the earliest scheduled stimulus timestamp in picoseconds, if the
    /// queue is not empty.
    pub fn next_ps(&self) -> Option<u128> {
        let inner = self.inner.lock();
        inner.events.keys().next().map(|&(ps, _)| ps)
    }

    /// Remove and return all events with `at_ps <= now_ps` in ascending
    /// `(at_ps, id)` order.
    pub fn drain_due(&self, now_ps: u128) -> Vec<StimulusEvent> {
        let (due, clock, cancelled_ids) = {
            let mut inner = self.inner.lock();
            let mut due = Vec::new();
            let mut cancelled_ids = Vec::new();
            while let Some(entry) = inner.events.first_entry() {
                if entry.key().0 <= now_ps {
                    let ev = entry.remove();
                    if let Some(eid) = inner.event_ids.remove(&ev.id) {
                        cancelled_ids.push(eid);
                    }
                    due.push(ev);
                } else {
                    break;
                }
            }
            (due, inner.clock.clone(), cancelled_ids)
        };
        if let Some(clock) = clock {
            let eq = clock.event_queue();
            for eid in cancelled_ids {
                eq.cancel(eid);
            }
        }
        due
    }

    /// Number of pending scheduled events.
    pub fn pending_len(&self) -> usize {
        self.inner.lock().events.len()
    }

    /// Remove all pending events and cancel their corresponding entries on the
    /// attached virtual clock event queue.
    pub fn clear(&self) {
        let (clock, cancelled_ids) = {
            let mut inner = self.inner.lock();
            inner.events.clear();
            let ids: Vec<EventId> =
                inner.event_ids.drain().map(|(_, eid)| eid).collect();
            (inner.clock.clone(), ids)
        };
        if let Some(clock) = clock {
            let eq = clock.event_queue();
            for eid in cancelled_ids {
                eq.cancel(eid);
            }
        }
    }

    fn make_event_callback(&self, at_ps: u128, stim_id: u64) -> EventCallback {
        let inner = Arc::clone(&self.inner);
        let on_due = Arc::clone(&self.on_due);
        Arc::new(move |now_ps: u128| {
            let cb = on_due.lock().clone();
            let Some(cb) = cb else {
                return;
            };
            let event = {
                let mut state = inner.lock();
                let ev = state.events.remove(&(at_ps, stim_id));
                if ev.is_some() {
                    state.event_ids.remove(&stim_id);
                }
                ev
            };
            if let Some(event) = event {
                cb(event, now_ps);
            }
        })
    }
}

impl Drop for StimulusQueue {
    fn drop(&mut self) {
        self.detach_virtual_clock();
    }
}

impl Default for StimulusQueue {
    fn default() -> Self {
        Self::new()
    }
}
