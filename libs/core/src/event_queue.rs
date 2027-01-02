//! Unified picosecond discrete event priority queue for virtual time.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Weak};
use std::thread::{self, ThreadId};

use parking_lot::{Condvar, Mutex};

const NO_EVENT_NS: u64 = u64::MAX;
const PS_PER_NS_U128: u128 = 1_000;

struct DispatchGate {
    owner: Option<ThreadId>,
    depth: usize,
}

struct DispatchGuard<'a> {
    queue: &'a EventQueue,
}

impl Drop for DispatchGuard<'_> {
    fn drop(&mut self) {
        let mut gate = self.queue.dispatch_gate.lock();
        gate.depth = gate.depth.saturating_sub(1);
        if gate.depth == 0 {
            gate.owner = None;
            self.queue
                .dispatch_active
                .store(false, AtomicOrdering::Release);
            self.queue.dispatch_cv.notify_all();
        }
    }
}

/// Unique identifier for an event scheduled in an [`EventQueue`].
pub type EventId = u64;

/// Callback invoked outside internal locks when an event becomes due.
///
/// The argument is the current virtual time in picoseconds at dispatch.
pub type EventCallback = Arc<dyn Fn(u128) + Send + Sync>;

type ScheduleObserver = dyn Fn() + Send + Sync;

#[derive(Clone, Copy, PartialEq, Eq)]
struct HeapItem {
    at_ps: u128,
    seq: u64,
    id: EventId,
    generation: u64,
}

impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        self.at_ps
            .cmp(&other.at_ps)
            .then_with(|| self.seq.cmp(&other.seq))
            .then_with(|| self.id.cmp(&other.id))
            .then_with(|| self.generation.cmp(&other.generation))
    }
}

impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct EventRecord {
    at_ps: u128,
    seq: u64,
    generation: u64,
    tag: Option<String>,
    cb: EventCallback,
}

struct EventQueueInner {
    next_id: EventId,
    next_seq: u64,
    heap: BinaryHeap<Reverse<HeapItem>>,
    events: HashMap<EventId, EventRecord>,
    observers: Vec<Weak<ScheduleObserver>>,
}

impl EventQueueInner {
    fn prune_top(&mut self) {
        while let Some(&Reverse(top)) = self.heap.peek() {
            let live = self
                .events
                .get(&top.id)
                .is_some_and(|rec| rec.generation == top.generation);
            if live {
                break;
            }
            self.heap.pop();
        }
    }

    fn maybe_compact_heap(&mut self) {
        let threshold = self.events.len().saturating_mul(4).max(64);
        if self.heap.len() <= threshold {
            return;
        }
        self.heap.clear();
        for (&id, rec) in &self.events {
            self.heap.push(Reverse(HeapItem {
                at_ps: rec.at_ps,
                seq: rec.seq,
                id,
                generation: rec.generation,
            }));
        }
    }

    fn pop_next_due(&mut self, now_ps: u128) -> Option<EventCallback> {
        self.prune_top();
        let top = self.heap.peek()?.0;
        if top.at_ps > now_ps {
            return None;
        }
        self.heap.pop();
        let rec = self.events.remove(&top.id)?;
        Some(rec.cb)
    }

    fn peek_next_ns(&mut self) -> u64 {
        self.prune_top();
        match self.heap.peek() {
            Some(&Reverse(item)) => (item.at_ps / PS_PER_NS_U128)
                .min(u128::from(NO_EVENT_NS - 1))
                as u64,
            None => NO_EVENT_NS,
        }
    }

    fn collect_observers(&mut self) -> Vec<Arc<ScheduleObserver>> {
        let mut live = Vec::new();
        self.observers.retain(|weak| {
            if let Some(cb) = weak.upgrade() {
                live.push(cb);
                true
            } else {
                false
            }
        });
        live
    }
}

/// Compute `floor(value * num / den)` without overflowing `u128`.
fn scale_u128_by_u64_ratio(value: u128, num: u64, den: u64) -> u128 {
    let n = u128::from(num);
    let d = u128::from(den);
    let q = value / d;
    let r = value % d;
    // Since r < d <= u64::MAX and n <= u64::MAX, r * n < u128::MAX always.
    q.saturating_mul(n).saturating_add((r * n) / d)
}

/// Thread safe priority queue of discrete virtual time events ordered
/// deterministically by `(at_ps, seq)`.
pub struct EventQueue {
    next_event_ns: AtomicU64,
    dispatch_active: AtomicBool,
    dispatch_gate: Mutex<DispatchGate>,
    dispatch_cv: Condvar,
    inner: Mutex<EventQueueInner>,
}

impl fmt::Debug for EventQueue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut inner = self.inner.lock();
        inner.prune_top();
        let next_ps = inner.heap.peek().map(|Reverse(item)| item.at_ps);
        f.debug_struct("EventQueue")
            .field("pending_len", &inner.events.len())
            .field("next_event_ps", &next_ps)
            .finish()
    }
}

impl EventQueue {
    /// Create an empty event queue.
    pub fn new() -> Self {
        Self {
            next_event_ns: AtomicU64::new(NO_EVENT_NS),
            dispatch_active: AtomicBool::new(false),
            dispatch_gate: Mutex::new(DispatchGate {
                owner: None,
                depth: 0,
            }),
            dispatch_cv: Condvar::new(),
            inner: Mutex::new(EventQueueInner {
                next_id: 1,
                next_seq: 1,
                heap: BinaryHeap::new(),
                events: HashMap::new(),
                observers: Vec::new(),
            }),
        }
    }

    fn acquire_dispatch(&self) -> DispatchGuard<'_> {
        let me = thread::current().id();
        let mut gate = self.dispatch_gate.lock();
        while let Some(owner) = gate.owner {
            if owner == me {
                break;
            }
            self.dispatch_cv.wait(&mut gate);
        }
        gate.owner = Some(me);
        gate.depth += 1;
        self.dispatch_active.store(true, AtomicOrdering::Release);
        DispatchGuard { queue: self }
    }

    /// Schedule a callback at `at_ps` picoseconds with an optional tag and
    /// return its unique [`EventId`].
    pub fn schedule_ps(
        &self,
        at_ps: u128,
        tag: Option<&str>,
        cb: EventCallback,
    ) -> EventId {
        let (id, observers) = {
            let mut inner = self.inner.lock();
            let id = inner.next_id;
            inner.next_id = inner.next_id.wrapping_add(1);
            let seq = inner.next_seq;
            inner.next_seq = inner.next_seq.wrapping_add(1);
            inner.events.insert(
                id,
                EventRecord {
                    at_ps,
                    seq,
                    generation: 0,
                    tag: tag.map(str::to_owned),
                    cb,
                },
            );
            inner.heap.push(Reverse(HeapItem {
                at_ps,
                seq,
                id,
                generation: 0,
            }));
            self.next_event_ns
                .store(inner.peek_next_ns(), AtomicOrdering::Release);
            (id, inner.collect_observers())
        };
        for observer in observers {
            observer();
        }
        id
    }

    /// Cancel a pending event by [`EventId`]. Returns `true` if it was pending.
    pub fn cancel(&self, id: EventId) -> bool {
        let mut inner = self.inner.lock();
        let removed = inner.events.remove(&id).is_some();
        if removed {
            inner.maybe_compact_heap();
            self.next_event_ns
                .store(inner.peek_next_ns(), AtomicOrdering::Release);
        }
        removed
    }

    /// Cancel all pending events matching `tag` and return the number removed.
    pub fn cancel_by_tag(&self, tag: &str) -> usize {
        let mut inner = self.inner.lock();
        let before = inner.events.len();
        inner
            .events
            .retain(|_, rec| rec.tag.as_deref() != Some(tag));
        let removed = before - inner.events.len();
        if removed > 0 {
            inner.maybe_compact_heap();
            self.next_event_ns
                .store(inner.peek_next_ns(), AtomicOrdering::Release);
        }
        removed
    }

    /// Recompute remaining picoseconds proportionally for a single pending
    /// event `id` when its clock changes from `old_freq_hz` to `new_freq_hz`.
    ///
    /// Returns `true` if `id` was pending.
    pub fn rescale_event(
        &self,
        id: EventId,
        now_ps: u128,
        old_freq_hz: u64,
        new_freq_hz: u64,
    ) -> bool {
        if old_freq_hz == 0 || new_freq_hz == 0 {
            return false;
        }
        let (found, observers) = {
            let mut inner = self.inner.lock();
            let Some(rec) = inner.events.get_mut(&id) else {
                return false;
            };
            let mut updated = None;
            if rec.at_ps > now_ps {
                let rem_ps = rec.at_ps - now_ps;
                let new_rem_ps =
                    scale_u128_by_u64_ratio(rem_ps, old_freq_hz, new_freq_hz);
                let new_at_ps = now_ps.saturating_add(new_rem_ps);
                if new_at_ps != rec.at_ps {
                    rec.at_ps = new_at_ps;
                    rec.generation = rec.generation.wrapping_add(1);
                    updated = Some(HeapItem {
                        at_ps: new_at_ps,
                        seq: rec.seq,
                        id,
                        generation: rec.generation,
                    });
                }
            }
            if let Some(item) = updated {
                inner.heap.push(Reverse(item));
                inner.maybe_compact_heap();
                self.next_event_ns
                    .store(inner.peek_next_ns(), AtomicOrdering::Release);
                (true, inner.collect_observers())
            } else {
                (true, Vec::new())
            }
        };
        for observer in observers {
            observer();
        }
        found
    }

    /// Recompute remaining picoseconds proportionally for all pending events
    /// matching `tag` when a clock changes from `old_freq_hz` to `new_freq_hz`.
    ///
    /// Returns the number of matching pending events inspected and rescaled.
    pub fn rescale_tag(
        &self,
        tag: &str,
        now_ps: u128,
        old_freq_hz: u64,
        new_freq_hz: u64,
    ) -> usize {
        if old_freq_hz == 0 || new_freq_hz == 0 {
            return 0;
        }
        let (rescaled, observers) = {
            let mut inner = self.inner.lock();
            let mut rescaled = 0usize;
            let mut updated_items = Vec::new();
            for (&id, rec) in &mut inner.events {
                if rec.tag.as_deref() != Some(tag) {
                    continue;
                }
                rescaled += 1;
                if rec.at_ps > now_ps {
                    let rem_ps = rec.at_ps - now_ps;
                    let new_rem_ps = scale_u128_by_u64_ratio(
                        rem_ps,
                        old_freq_hz,
                        new_freq_hz,
                    );
                    let new_at_ps = now_ps.saturating_add(new_rem_ps);
                    if new_at_ps != rec.at_ps {
                        rec.at_ps = new_at_ps;
                        rec.generation = rec.generation.wrapping_add(1);
                        updated_items.push(HeapItem {
                            at_ps: new_at_ps,
                            seq: rec.seq,
                            id,
                            generation: rec.generation,
                        });
                    }
                }
            }
            let changed = !updated_items.is_empty();
            for item in updated_items {
                inner.heap.push(Reverse(item));
            }
            if changed {
                inner.maybe_compact_heap();
                self.next_event_ns
                    .store(inner.peek_next_ns(), AtomicOrdering::Release);
                (rescaled, inner.collect_observers())
            } else {
                (rescaled, Vec::new())
            }
        };
        for observer in observers {
            observer();
        }
        rescaled
    }

    /// Return the earliest scheduled pending event timestamp in picoseconds.
    pub fn next_event_ps(&self) -> Option<u128> {
        if self.next_event_ns.load(AtomicOrdering::Acquire) == NO_EVENT_NS {
            return None;
        }
        let mut inner = self.inner.lock();
        inner.prune_top();
        inner.heap.peek().map(|Reverse(item)| item.at_ps)
    }

    /// Dispatch all events with `at_ps <= now_ps` in deterministic
    /// `(at_ps, seq)` order and return the number of dispatched events.
    ///
    /// Serializes callback execution across threads while allowing reentrant
    /// scheduling, cancellation, or nested dispatch on the owning thread.
    pub fn dispatch_due(&self, now_ps: u128) -> usize {
        let cached_ns = self.next_event_ns.load(AtomicOrdering::Acquire);
        if !self.dispatch_active.load(AtomicOrdering::Acquire)
            && (cached_ns == NO_EVENT_NS
                || (now_ps / PS_PER_NS_U128) < u128::from(cached_ns))
        {
            return 0;
        }
        let _dispatch_guard = self.acquire_dispatch();
        let mut dispatched = 0usize;
        loop {
            let next = {
                let mut inner = self.inner.lock();
                let popped = inner.pop_next_due(now_ps);
                if popped.is_some() {
                    self.next_event_ns
                        .store(inner.peek_next_ns(), AtomicOrdering::Release);
                }
                popped
            };
            let Some(cb) = next else {
                break;
            };
            cb(now_ps);
            dispatched += 1;
        }
        dispatched
    }

    /// Return the number of pending events currently in the queue.
    pub fn pending_len(&self) -> usize {
        self.inner.lock().events.len()
    }

    /// Remove all pending events from the queue.
    pub fn clear(&self) {
        let mut inner = self.inner.lock();
        inner.events.clear();
        inner.heap.clear();
        self.next_event_ns
            .store(NO_EVENT_NS, AtomicOrdering::Release);
    }

    /// Register a weak schedule observer invoked outside internal locks when
    /// an event is scheduled or rescaled.
    pub(crate) fn add_schedule_observer(
        &self,
        observer: Weak<ScheduleObserver>,
    ) {
        self.inner.lock().observers.push(observer);
    }
}

impl Default for EventQueue {
    fn default() -> Self {
        Self::new()
    }
}
