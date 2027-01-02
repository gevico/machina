//! MMIO fault injection rules and runtime injector.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

/// Access direction matched by a [`FaultRule`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultDirection {
    Read,
    Write,
    Both,
}

/// Fault transformation applied to matching MMIO accesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultAction {
    /// Replace the value returned by an MMIO read.
    ForceRead(u64),
    /// XOR the value returned by an MMIO read with the given mask.
    XorRead(u64),
    /// Drop an MMIO write before it reaches the device model.
    DropWrite,
    /// XOR the value passed to an MMIO write with the given mask.
    XorWrite(u64),
}

/// Specification of a single MMIO fault injection rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaultRule {
    pub id: u64,
    pub device: String,
    pub offset: Option<u64>,
    pub offset_end: Option<u64>,
    pub direction: FaultDirection,
    pub action: FaultAction,
    pub skip_hits: u64,
    pub max_triggers: Option<u64>,
}

impl FaultRule {
    fn matches_device(&self, device: &str) -> bool {
        if let Some(prefix) = self.device.strip_suffix('*') {
            device.starts_with(prefix)
        } else {
            self.device == device
        }
    }

    const fn matches_offset(&self, offset: u64) -> bool {
        match (self.offset, self.offset_end) {
            (None, None) => true,
            (Some(start), None) => offset == start,
            (Some(start), Some(end)) => offset >= start && offset <= end,
            (None, Some(end)) => offset <= end,
        }
    }
}

#[derive(Debug, Clone)]
struct RuleEntry {
    rule: FaultRule,
    hits: u64,
    triggers: u64,
}

impl RuleEntry {
    const fn is_exhausted(&self) -> bool {
        match self.rule.max_triggers {
            Some(max) => self.triggers >= max,
            None => false,
        }
    }

    fn try_trigger(&mut self) -> bool {
        if self.is_exhausted() {
            return false;
        }
        let prev_hits = self.hits;
        self.hits = self.hits.saturating_add(1);
        if prev_hits < self.rule.skip_hits {
            return false;
        }
        self.triggers = self.triggers.saturating_add(1);
        true
    }
}

#[derive(Debug)]
struct InjectorState {
    next_id: u64,
    rules: Vec<RuleEntry>,
}

impl Default for InjectorState {
    fn default() -> Self {
        Self {
            next_id: 1,
            rules: Vec::new(),
        }
    }
}

/// Thread safe MMIO fault injector with a fast atomic active gate.
#[derive(Debug, Default)]
pub struct FaultInjector {
    active: AtomicBool,
    state: Mutex<InjectorState>,
}

impl FaultInjector {
    /// Create an empty fault injector.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add `rule`, assigning a sequential rule identifier, and return it.
    pub fn add_rule(&self, mut rule: FaultRule) -> u64 {
        let mut state =
            self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let id = state.next_id;
        state.next_id = state.next_id.saturating_add(1);
        rule.id = id;
        state.rules.push(RuleEntry {
            rule,
            hits: 0,
            triggers: 0,
        });
        self.active.store(true, Ordering::Release);
        id
    }

    /// Remove the rule with identifier `id`, returning whether one existed.
    pub fn remove_rule(&self, id: u64) -> bool {
        let mut state =
            self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let before = state.rules.len();
        state.rules.retain(|entry| entry.rule.id != id);
        let removed = state.rules.len() != before;
        self.active
            .store(!state.rules.is_empty(), Ordering::Release);
        removed
    }

    /// Remove all configured fault rules.
    pub fn clear(&self) {
        let mut state =
            self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.rules.clear();
        self.active.store(false, Ordering::Release);
    }

    /// Return a snapshot of all currently installed fault rules.
    #[must_use]
    pub fn list_rules(&self) -> Vec<FaultRule> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.rules.iter().map(|entry| entry.rule.clone()).collect()
    }

    /// Fast check whether any fault rules are installed.
    #[inline]
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Apply matching read fault rules to a value read from `device` at
    /// `offset`.
    #[must_use]
    pub fn apply_read(&self, device: &str, offset: u64, val: u64) -> u64 {
        if !self.is_active() {
            return val;
        }
        let mut state =
            self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut cur = val;
        for entry in &mut state.rules {
            if !matches!(
                entry.rule.direction,
                FaultDirection::Read | FaultDirection::Both
            ) {
                continue;
            }
            if !matches!(
                entry.rule.action,
                FaultAction::ForceRead(_) | FaultAction::XorRead(_)
            ) {
                continue;
            }
            if !entry.rule.matches_device(device)
                || !entry.rule.matches_offset(offset)
            {
                continue;
            }
            if !entry.try_trigger() {
                continue;
            }
            match entry.rule.action {
                FaultAction::ForceRead(forced) => cur = forced,
                FaultAction::XorRead(mask) => cur ^= mask,
                FaultAction::DropWrite | FaultAction::XorWrite(_) => {}
            }
        }
        cur
    }

    /// Apply matching write fault rules to a value written to `device`
    /// at `offset`. Returning `None` drops the write.
    #[must_use]
    pub fn apply_write(
        &self,
        device: &str,
        offset: u64,
        val: u64,
    ) -> Option<u64> {
        if !self.is_active() {
            return Some(val);
        }
        let mut state =
            self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut cur = val;
        for entry in &mut state.rules {
            if !matches!(
                entry.rule.direction,
                FaultDirection::Write | FaultDirection::Both
            ) {
                continue;
            }
            if !matches!(
                entry.rule.action,
                FaultAction::DropWrite | FaultAction::XorWrite(_)
            ) {
                continue;
            }
            if !entry.rule.matches_device(device)
                || !entry.rule.matches_offset(offset)
            {
                continue;
            }
            if !entry.try_trigger() {
                continue;
            }
            match entry.rule.action {
                FaultAction::DropWrite => return None,
                FaultAction::XorWrite(mask) => cur ^= mask,
                FaultAction::ForceRead(_) | FaultAction::XorRead(_) => {}
            }
        }
        Some(cur)
    }
}
