//! Conservative parallel virtual time domain coordination.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use parking_lot::{Condvar, Mutex};

use crate::vtime::{QuantumScheduler, VirtualClock, VirtualTimeConfig};

/// Isolated deterministic execution domain with its own [`VirtualClock`] and
/// [`QuantumScheduler`].
#[derive(Debug)]
pub struct TimeDomain {
    pub id: usize,
    pub name: String,
    pub clock: Arc<VirtualClock>,
    pub scheduler: Arc<QuantumScheduler>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DomainVcpuState {
    Running,
    InWfi,
    Exited,
}

#[derive(Debug, Clone, Copy)]
struct DomainWaiter {
    id: u64,
    min_target_ps: u128,
    desired_target_ps: u128,
    commit_on_release: bool,
    released: bool,
}

struct DomainState {
    clock: Arc<VirtualClock>,
    scheduler: Arc<QuantumScheduler>,
    time_ps: u128,
    vcpu_states: Vec<DomainVcpuState>,
    active_waiters: Vec<DomainWaiter>,
    exited: bool,
    links: HashMap<usize, u128>,
    _event_observer: Arc<dyn Fn() + Send + Sync>,
}

impl DomainState {
    fn running_vcpu_count(&self) -> usize {
        self.vcpu_states
            .iter()
            .filter(|&&s| s == DomainVcpuState::Running)
            .count()
    }

    fn wfi_vcpu_count(&self) -> usize {
        self.vcpu_states
            .iter()
            .filter(|&&s| s == DomainVcpuState::InWfi)
            .count()
    }

    fn parked_waiter_count(&self) -> usize {
        self.active_waiters.iter().filter(|w| !w.released).count()
    }

    fn is_in_wfi(&self) -> bool {
        !self.exited
            && self.running_vcpu_count() == 0
            && self.wfi_vcpu_count() > 0
            && self.parked_waiter_count() == 0
    }

    fn is_parked(&self) -> bool {
        if self.exited {
            return false;
        }
        let running = self.running_vcpu_count();
        let waiters = self.parked_waiter_count();
        let wfi = self.wfi_vcpu_count();
        let required = if self.scheduler.has_turn_holder() {
            running.min(1)
        } else {
            running
        };
        waiters >= required && (wfi > 0 || waiters > 0)
    }

    fn earliest_waiter(&self) -> Option<&DomainWaiter> {
        self.active_waiters
            .iter()
            .filter(|w| !w.released)
            .min_by_key(|w| (w.min_target_ps, w.id))
    }

    fn remove_waiter(&mut self, waiter_id: u64) {
        self.active_waiters.retain(|w| w.id != waiter_id);
    }

    fn is_waiter_released(&self, waiter_id: u64) -> bool {
        self.active_waiters
            .iter()
            .any(|w| w.id == waiter_id && w.released)
    }
}

struct CoordinatorState {
    domains: Vec<DomainState>,
    next_waiter_id: u64,
    warping: bool,
    stopped: bool,
}

/// Conservative latency bounded coordinator across multiple [`TimeDomain`]
/// instances.
///
/// Enforces `current_ps <= min_neighbor(neighbor_ps + link_latency_ps)` across
/// linked domains and resolves global idle states by warping the domain with
/// the globally earliest pending event without deadlocking.
pub struct TimeDomainCoordinator {
    state: Mutex<CoordinatorState>,
    cv: Condvar,
}

impl fmt::Debug for TimeDomainCoordinator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.lock();
        f.debug_struct("TimeDomainCoordinator")
            .field("domains", &state.domains.len())
            .field("stopped", &state.stopped)
            .finish()
    }
}

impl TimeDomainCoordinator {
    /// Create a new empty time domain coordinator.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(CoordinatorState {
                domains: Vec::new(),
                next_waiter_id: 1,
                warping: false,
                stopped: false,
            }),
            cv: Condvar::new(),
        })
    }

    /// Create and register a new [`TimeDomain`] managed by this coordinator.
    pub fn add_domain(
        self: &Arc<Self>,
        name: impl Into<String>,
        config: VirtualTimeConfig,
        num_vcpus: usize,
    ) -> Arc<TimeDomain> {
        let clock = Arc::new(VirtualClock::new(config));
        let scheduler =
            Arc::new(QuantumScheduler::new(Arc::clone(&clock), num_vcpus));

        let weak_self = Arc::downgrade(self);
        let observer: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(coord) = weak_self.upgrade() {
                let state = coord.state.lock();
                coord.cv.notify_all();
                coord.warp_if_all_in_wfi(state);
            }
        });
        clock
            .event_queue()
            .add_schedule_observer(Arc::downgrade(&observer));

        let mut state = self.state.lock();
        let id = state.domains.len();
        state.domains.push(DomainState {
            clock: Arc::clone(&clock),
            scheduler: Arc::clone(&scheduler),
            time_ps: 0,
            vcpu_states: vec![DomainVcpuState::Running; num_vcpus],
            active_waiters: Vec::new(),
            exited: false,
            links: HashMap::new(),
            _event_observer: observer,
        });

        Arc::new(TimeDomain {
            id,
            name: name.into(),
            clock,
            scheduler,
        })
    }

    /// Connect two domains with a bidirectional link latency in picoseconds,
    /// retaining the minimum latency for any domain pair.
    pub fn add_link(
        &self,
        domain_a: usize,
        domain_b: usize,
        link_latency_ps: u128,
    ) {
        if domain_a == domain_b {
            return;
        }
        let mut state = self.state.lock();
        if domain_a >= state.domains.len() || domain_b >= state.domains.len() {
            return;
        }
        let entry_a = state.domains[domain_a]
            .links
            .entry(domain_b)
            .or_insert(link_latency_ps);
        if link_latency_ps < *entry_a {
            *entry_a = link_latency_ps;
        }
        let entry_b = state.domains[domain_b]
            .links
            .entry(domain_a)
            .or_insert(link_latency_ps);
        if link_latency_ps < *entry_b {
            *entry_b = link_latency_ps;
        }
    }

    /// Return the conservative causal safe horizon in picoseconds for
    /// `domain_id`: `min_neighbor(neighbor_ps + link_latency_ps)` across all
    /// non exited linked neighbors, or `None` if no active neighbor constrains
    /// this domain.
    pub fn safe_horizon_ps(&self, domain_id: usize) -> Option<u128> {
        let state = self.state.lock();
        let domain = state.domains.get(domain_id)?;
        let mut min_bound: Option<u128> = None;
        for (&neighbor_id, &latency_ps) in &domain.links {
            let neighbor = &state.domains[neighbor_id];
            if neighbor.exited {
                continue;
            }
            let bound = neighbor.time_ps.saturating_add(latency_ps);
            min_bound = Some(min_bound.map_or(bound, |cur| cur.min(bound)));
        }
        min_bound
    }

    /// Synchronize `domain_id` advancing to `current_ps`.
    ///
    /// Enforces `current_ps <= min_neighbor(neighbor_ps + link_latency_ps)`.
    /// Wakes immediately as neighbors advance, and when all active domains are
    /// parked in WFI or waiting, warps the domain with the globally earliest
    /// pending event without deadlock. Returns `false` if stopped or exited.
    pub fn sync_domain(&self, domain_id: usize, current_ps: u128) -> bool {
        self.wait_domain_internal(
            domain_id, current_ps, current_ps, current_ps, true,
        )
    }

    /// Publish `current_ps` as `domain_id`'s actual virtual time and wait
    /// until `domain_id`'s safe horizon reaches at least `min_target_ps`
    /// without advancing `domain_id`'s published `time_ps` beyond
    /// `current_ps`.
    ///
    /// When idle WFI neighbors can advance safely to unblock this waiter,
    /// `desired_target_ps` hints the preferred horizon advance up to the end
    /// of the current quantum. Returns `false` if stopped or exited.
    pub fn wait_for_horizon(
        &self,
        domain_id: usize,
        current_ps: u128,
        min_target_ps: u128,
        desired_target_ps: u128,
    ) -> bool {
        self.wait_domain_internal(
            domain_id,
            current_ps,
            min_target_ps,
            desired_target_ps.max(min_target_ps),
            false,
        )
    }

    fn wait_domain_internal(
        &self,
        domain_id: usize,
        current_ps: u128,
        min_target_ps: u128,
        desired_target_ps: u128,
        commit_target_time: bool,
    ) -> bool {
        let mut state = self.state.lock();
        let mut waiter_id: Option<u64> = None;

        // Publish the domain's actual clock time immediately when waiting
        // ahead of the horizon so linked neighbors observe our progress.
        if !commit_target_time {
            if let Some(d) = state.domains.get_mut(domain_id) {
                if !d.exited && current_ps > d.time_ps {
                    d.time_ps = current_ps;
                    self.cv.notify_all();
                }
            }
        }

        loop {
            if state.stopped {
                if let Some(wid) = waiter_id {
                    if let Some(d) = state.domains.get_mut(domain_id) {
                        d.remove_waiter(wid);
                    }
                }
                return false;
            }
            let Some(exited) = state.domains.get(domain_id).map(|d| d.exited)
            else {
                return false;
            };
            if exited {
                if let Some(wid) = waiter_id {
                    state.domains[domain_id].remove_waiter(wid);
                }
                return false;
            }

            if let Some(wid) = waiter_id {
                if state.domains[domain_id].is_waiter_released(wid) {
                    state.domains[domain_id].remove_waiter(wid);
                    return true;
                }
            }

            if Self::can_advance_to(&state, domain_id, min_target_ps) {
                let d = &mut state.domains[domain_id];
                if let Some(wid) = waiter_id {
                    d.remove_waiter(wid);
                }
                let publish_ps = if commit_target_time {
                    min_target_ps
                } else {
                    current_ps
                };
                if publish_ps > d.time_ps {
                    d.time_ps = publish_ps;
                }
                self.cv.notify_all();
                return true;
            }

            if waiter_id.is_none() {
                let wid = state.next_waiter_id;
                state.next_waiter_id = state.next_waiter_id.wrapping_add(1);
                state.domains[domain_id].active_waiters.push(DomainWaiter {
                    id: wid,
                    min_target_ps,
                    desired_target_ps,
                    commit_on_release: commit_target_time,
                    released: false,
                });
                waiter_id = Some(wid);
            }

            if !state.warping && Self::all_active_parked(&state) {
                if let Some(warp_id) = Self::pick_earliest_safe_wfi_warp(&state)
                {
                    state.warping = true;
                    let clock = Arc::clone(&state.domains[warp_id].clock);
                    let sched = Arc::clone(&state.domains[warp_id].scheduler);
                    drop(state);

                    let warped = clock.warp_to_next_event();
                    sched.wake_all();

                    state = self.state.lock();
                    state.warping = false;
                    if let Some(ps) = warped {
                        let d = &mut state.domains[warp_id];
                        if ps > d.time_ps {
                            d.time_ps = ps;
                        }
                    }
                    self.cv.notify_all();
                    continue;
                }

                if let Some((wfi_id, advance_to_ps)) =
                    Self::pick_idle_wfi_advance(&state)
                {
                    state.warping = true;
                    let clock = Arc::clone(&state.domains[wfi_id].clock);
                    drop(state);

                    let cur = clock.now_ps();
                    if advance_to_ps > cur {
                        clock.advance_ps(advance_to_ps - cur);
                    }

                    state = self.state.lock();
                    state.warping = false;
                    let d = &mut state.domains[wfi_id];
                    if advance_to_ps > d.time_ps {
                        d.time_ps = advance_to_ps;
                    }
                    self.cv.notify_all();
                    continue;
                }

                if let Some((release_id, release_wid)) =
                    Self::pick_earliest_waiter(&state)
                {
                    let d = &mut state.domains[release_id];
                    if let Some(w) = d
                        .active_waiters
                        .iter_mut()
                        .find(|w| w.id == release_wid)
                    {
                        if w.commit_on_release && w.min_target_ps > d.time_ps {
                            d.time_ps = w.min_target_ps;
                        }
                        w.released = true;
                    }
                    self.cv.notify_all();
                    if release_id == domain_id && waiter_id == Some(release_wid)
                    {
                        state.domains[domain_id].remove_waiter(release_wid);
                        return true;
                    }
                    continue;
                }
            }

            self.cv.wait(&mut state);
        }
    }

    /// Mark `vcpu_id` of `domain_id` parked in WFI or powered off.
    ///
    /// When every non exited vCPU in `domain_id` is in WFI and all active
    /// domains are parked in WFI, warps the domain holding the globally
    /// earliest safe pending event.
    pub fn enter_vcpu_wfi(&self, domain_id: usize, vcpu_id: usize) {
        let mut state = self.state.lock();
        let Some(d) = state.domains.get_mut(domain_id) else {
            return;
        };
        if d.exited || vcpu_id >= d.vcpu_states.len() {
            return;
        }
        if d.vcpu_states[vcpu_id] == DomainVcpuState::Exited {
            return;
        }
        d.vcpu_states[vcpu_id] = DomainVcpuState::InWfi;
        if d.is_in_wfi() || d.is_parked() {
            self.cv.notify_all();
            self.warp_if_all_in_wfi(state);
        }
    }

    /// Transition `vcpu_id` of `domain_id` out of WFI back to running.
    pub fn leave_vcpu_wfi(&self, domain_id: usize, vcpu_id: usize) {
        let mut state = self.state.lock();
        let Some(d) = state.domains.get_mut(domain_id) else {
            return;
        };
        if d.exited || vcpu_id >= d.vcpu_states.len() {
            return;
        }
        if d.vcpu_states[vcpu_id] == DomainVcpuState::InWfi {
            d.vcpu_states[vcpu_id] = DomainVcpuState::Running;
            self.cv.notify_all();
        }
    }

    /// Mark `vcpu_id` of `domain_id` exited so remaining WFI vCPUs in the
    /// domain can warp without blocking on an exited sibling.
    pub fn exit_vcpu(&self, domain_id: usize, vcpu_id: usize) {
        let mut state = self.state.lock();
        let Some(d) = state.domains.get_mut(domain_id) else {
            return;
        };
        if d.exited || vcpu_id >= d.vcpu_states.len() {
            return;
        }
        if d.vcpu_states[vcpu_id] == DomainVcpuState::Exited {
            return;
        }
        d.vcpu_states[vcpu_id] = DomainVcpuState::Exited;
        self.cv.notify_all();
        if d.is_in_wfi() {
            self.warp_if_all_in_wfi(state);
        }
    }

    /// Transition `vcpu_id` of `domain_id` back to running (for example when
    /// resuming vCPU threads after a transient code cache flush).
    pub fn mark_vcpu_running(&self, domain_id: usize, vcpu_id: usize) {
        let mut state = self.state.lock();
        if state.stopped {
            return;
        }
        let Some(d) = state.domains.get_mut(domain_id) else {
            return;
        };
        if d.exited || vcpu_id >= d.vcpu_states.len() {
            return;
        }
        d.vcpu_states[vcpu_id] = DomainVcpuState::Running;
        self.cv.notify_all();
    }

    /// Mark `domain_id` as exited so it no longer constrains neighbor domains.
    pub fn mark_domain_exited(&self, domain_id: usize) {
        let mut state = self.state.lock();
        let Some(d) = state.domains.get_mut(domain_id) else {
            return;
        };
        d.exited = true;
        d.vcpu_states.fill(DomainVcpuState::Exited);
        d.active_waiters.clear();
        self.cv.notify_all();
        self.warp_if_all_in_wfi(state);
    }

    fn warp_if_all_in_wfi(
        &self,
        mut state: parking_lot::MutexGuard<'_, CoordinatorState>,
    ) {
        if state.stopped || state.warping || !Self::all_active_in_wfi(&state) {
            return;
        }
        let Some(warp_id) = Self::pick_earliest_safe_wfi_warp(&state) else {
            return;
        };
        state.warping = true;
        let clock = Arc::clone(&state.domains[warp_id].clock);
        let sched = Arc::clone(&state.domains[warp_id].scheduler);
        drop(state);

        let warped = clock.warp_to_next_event();
        sched.wake_all();

        let mut state = self.state.lock();
        state.warping = false;
        if let Some(ps) = warped {
            let dom = &mut state.domains[warp_id];
            if ps > dom.time_ps {
                dom.time_ps = ps;
            }
        }
        self.cv.notify_all();
    }

    /// Stop the coordinator and unblock all domains waiting in `sync_domain`,
    /// `wait_for_horizon`, or inside their [`QuantumScheduler`].
    pub fn stop(&self) {
        let schedulers = {
            let mut state = self.state.lock();
            state.stopped = true;
            for d in &mut state.domains {
                d.active_waiters.clear();
            }
            self.cv.notify_all();
            state
                .domains
                .iter()
                .map(|d| Arc::clone(&d.scheduler))
                .collect::<Vec<_>>()
        };
        for sched in schedulers {
            sched.stop();
        }
    }

    /// Return the current coordinated virtual time in picoseconds for
    /// `domain_id`.
    pub fn domain_time_ps(&self, domain_id: usize) -> u128 {
        let state = self.state.lock();
        state.domains.get(domain_id).map_or(0, |d| d.time_ps)
    }

    fn can_advance_to(
        state: &CoordinatorState,
        domain_id: usize,
        target_ps: u128,
    ) -> bool {
        let domain = &state.domains[domain_id];
        if target_ps <= domain.time_ps {
            return true;
        }
        for (&neighbor_id, &latency_ps) in &domain.links {
            let neighbor = &state.domains[neighbor_id];
            if neighbor.exited {
                continue;
            }
            let bound = neighbor.time_ps.saturating_add(latency_ps);
            if target_ps > bound {
                return false;
            }
        }
        true
    }

    fn all_active_parked(state: &CoordinatorState) -> bool {
        let mut any_active = false;
        for d in &state.domains {
            if d.exited {
                continue;
            }
            any_active = true;
            if !d.is_parked() {
                return false;
            }
        }
        any_active
    }

    fn all_active_in_wfi(state: &CoordinatorState) -> bool {
        let mut any_active = false;
        for d in &state.domains {
            if d.exited {
                continue;
            }
            any_active = true;
            if !d.is_in_wfi() {
                return false;
            }
        }
        any_active
    }

    fn pick_earliest_safe_wfi_warp(state: &CoordinatorState) -> Option<usize> {
        let all_wfi = Self::all_active_in_wfi(state);
        let mut best: Option<(u128, usize)> = None;
        for (id, d) in state.domains.iter().enumerate() {
            if !d.is_in_wfi() {
                continue;
            }
            let Some(ev_ps) = d.clock.next_event_ps() else {
                continue;
            };
            if !all_wfi && !Self::can_advance_to(state, id, ev_ps) {
                continue;
            }
            if best.is_none_or(|(best_ps, best_id)| {
                (ev_ps, id) < (best_ps, best_id)
            }) {
                best = Some((ev_ps, id));
            }
        }
        best.map(|(_, id)| id)
    }

    fn pick_earliest_waiter(state: &CoordinatorState) -> Option<(usize, u64)> {
        let mut best: Option<(u128, usize, u64)> = None;
        for (id, d) in state.domains.iter().enumerate() {
            if d.exited {
                continue;
            }
            let Some(w) = d.earliest_waiter() else {
                continue;
            };
            if best.is_none_or(|(best_ps, best_id, _)| {
                (w.min_target_ps, id) < (best_ps, best_id)
            }) {
                best = Some((w.min_target_ps, id, w.id));
            }
        }
        best.map(|(_, id, wid)| (id, wid))
    }

    fn inbound_causal_bound(
        state: &CoordinatorState,
        domain_id: usize,
    ) -> Option<u128> {
        let domain = &state.domains[domain_id];
        let mut bound: Option<u128> = None;
        for (&m_id, &m_lat) in &domain.links {
            let m = &state.domains[m_id];
            if m.exited {
                continue;
            }
            let cand = m.time_ps.saturating_add(m_lat);
            bound = Some(bound.map_or(cand, |cur| cur.min(cand)));
        }
        bound
    }

    fn pick_idle_wfi_advance(
        state: &CoordinatorState,
    ) -> Option<(usize, u128)> {
        let (waiter_id, waiter_wid) = Self::pick_earliest_waiter(state)?;
        let waiter = &state.domains[waiter_id];
        let w = waiter
            .active_waiters
            .iter()
            .find(|entry| entry.id == waiter_wid)?;
        let mut best: Option<(usize, u128)> = None;
        for (&nb_id, &lat) in &waiter.links {
            let nb = &state.domains[nb_id];
            if !nb.is_in_wfi() {
                continue;
            }
            let min_needed = w.min_target_ps.saturating_sub(lat);
            if min_needed <= nb.time_ps {
                continue;
            }
            let Some(inbound_bound) = Self::inbound_causal_bound(state, nb_id)
            else {
                continue;
            };
            let mut advance_to =
                w.desired_target_ps.saturating_sub(lat).min(inbound_bound);
            if let Some(ev) = nb.clock.next_event_ps() {
                if min_needed >= ev {
                    continue;
                }
                if advance_to >= ev {
                    advance_to = ev.saturating_sub(1);
                }
            }
            if advance_to <= nb.time_ps {
                continue;
            }
            if best.is_none_or(|(best_id, _)| nb_id < best_id) {
                best = Some((nb_id, advance_to));
            }
        }
        if best.is_some() {
            return best;
        }
        // Transitive multi hop WFI chains: advance the earliest lagging WFI
        // domain within its own inbound causal bound so downstream WFI
        // neighbors and the blocked waiter can make progress.
        let mut fallback: Option<(u128, usize, u128)> = None;
        for (nb_id, nb) in state.domains.iter().enumerate() {
            if !nb.is_in_wfi() {
                continue;
            }
            let Some(inbound_bound) = Self::inbound_causal_bound(state, nb_id)
            else {
                continue;
            };
            let mut advance_to = inbound_bound;
            if let Some(ev) = nb.clock.next_event_ps() {
                if advance_to >= ev {
                    advance_to = ev.saturating_sub(1);
                }
            }
            if advance_to <= nb.time_ps {
                continue;
            }
            if fallback.is_none_or(|(best_t, best_id, _)| {
                (nb.time_ps, nb_id) < (best_t, best_id)
            }) {
                fallback = Some((nb.time_ps, nb_id, advance_to));
            }
        }
        fallback.map(|(_, id, target)| (id, target))
    }
}
