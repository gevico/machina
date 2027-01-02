//! Coordinated multi machine simulation session with virtual interconnects
//! and unified [`TimeDomainCoordinator`] virtual time orchestration.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use machina_core::time_domain::{TimeDomain, TimeDomainCoordinator};
use machina_core::vtime::{QuantumScheduler, VirtualClock, VirtualTimeConfig};
use machina_hw_core::interconnect::{
    TimedDeliverFn, VirtualCanBus, VirtualEthernetHub, VirtualUartLink,
};
use machina_system::StopSignal;

use crate::error::PlatformError;
use crate::machine::Machine;
use crate::runtime::MachineRunResult;

struct UartLinkEntry {
    machine_a: String,
    machine_b: String,
    latency_ps: u128,
    link: Arc<VirtualUartLink>,
}

struct CanBusEntry {
    bus: Arc<VirtualCanBus>,
    members: Vec<String>,
    latency_ps: u128,
}

struct EthHubEntry {
    hub: Arc<VirtualEthernetHub>,
    members: Vec<String>,
    latency_ps: u128,
}

/// Cloneable stop handle allowing external threads to halt every machine
/// in a [`MultiMachineSession`].
#[derive(Clone, Default)]
pub struct SessionStopHandle {
    stop_signals: Arc<Mutex<Vec<Arc<StopSignal>>>>,
    coordinator: Arc<Mutex<Option<Arc<TimeDomainCoordinator>>>>,
}

impl SessionStopHandle {
    /// Stop all machines and unblock any active [`TimeDomainCoordinator`].
    pub fn stop_all(&self) {
        if let Ok(coord_guard) = self.coordinator.lock() {
            if let Some(ref coord) = *coord_guard {
                coord.stop();
            }
        }
        if let Ok(signals) = self.stop_signals.lock() {
            for sig in signals.iter() {
                sig.stop();
            }
        }
    }
}

fn make_uart_timed_deliver(
    src_clock: Arc<VirtualClock>,
    dst_clock: Arc<VirtualClock>,
    tag: String,
) -> TimedDeliverFn {
    Arc::new(move |_src, _dst, latency_ps, deliver| {
        let at_ps = src_clock.now_ps().saturating_add(latency_ps);
        dst_clock.event_queue().schedule_ps(
            at_ps,
            Some(&tag),
            Arc::new(move |_now_ps| {
                deliver();
            }),
        );
    })
}

fn make_bus_timed_deliver(
    machine_clocks: BTreeMap<String, (usize, Arc<VirtualClock>)>,
    domains_by_id: BTreeMap<usize, Arc<VirtualClock>>,
    tag: String,
) -> TimedDeliverFn {
    Arc::new(move |src_name, dst_name, latency_ps, deliver| {
        let Some((src_id, src_clock)) = machine_clocks
            .get(src_name)
            .map(|(id, clk)| (*id, clk))
            .or_else(|| {
                domains_by_id.iter().next().map(|(id, clk)| (*id, clk))
            })
        else {
            deliver();
            return;
        };
        let dst_clock = machine_clocks
            .get(dst_name)
            .map(|(_, clk)| clk)
            .or_else(|| {
                domains_by_id
                    .iter()
                    .find(|(&id, _)| id != src_id)
                    .map(|(_, clk)| clk)
            })
            .or_else(|| domains_by_id.values().next())
            .unwrap_or(src_clock);
        let at_ps = src_clock.now_ps().saturating_add(latency_ps);
        dst_clock.event_queue().schedule_ps(
            at_ps,
            Some(&tag),
            Arc::new(move |_now_ps| {
                deliver();
            }),
        );
    })
}

struct MachineDomainExitGuard {
    coordinator: Arc<TimeDomainCoordinator>,
    scheduler: Arc<QuantumScheduler>,
    domain_id: usize,
    vcpu_range: std::ops::Range<usize>,
    remaining_machines: Arc<AtomicUsize>,
}

impl Drop for MachineDomainExitGuard {
    fn drop(&mut self) {
        for vcpu_idx in self.vcpu_range.clone() {
            self.coordinator.exit_vcpu(self.domain_id, vcpu_idx);
            self.scheduler.mark_exited(vcpu_idx);
        }
        if self.remaining_machines.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.coordinator.mark_domain_exited(self.domain_id);
        }
    }
}

/// Manages multiple named [`Machine`] instances connected via virtual
/// interconnects and orchestrated uniformly through a
/// [`TimeDomainCoordinator`] when virtual time is enabled.
pub struct MultiMachineSession {
    machines: Vec<(String, Machine)>,
    uart_links: Vec<UartLinkEntry>,
    can_buses: BTreeMap<String, CanBusEntry>,
    eth_hubs: BTreeMap<String, EthHubEntry>,
    domain_groups: Vec<(String, Vec<String>)>,
    vtime_config: Option<VirtualTimeConfig>,
    coordinator: Option<Arc<TimeDomainCoordinator>>,
    domain_clocks: BTreeMap<String, Arc<VirtualClock>>,
    stop_handle: SessionStopHandle,
}

impl MultiMachineSession {
    /// Create an empty multi machine session.
    #[must_use]
    pub fn new() -> Self {
        Self {
            machines: Vec::new(),
            uart_links: Vec::new(),
            can_buses: BTreeMap::new(),
            eth_hubs: BTreeMap::new(),
            domain_groups: Vec::new(),
            vtime_config: None,
            coordinator: None,
            domain_clocks: BTreeMap::new(),
            stop_handle: SessionStopHandle::default(),
        }
    }

    /// Enable deterministic coordinated virtual time across all machines in
    /// this session.
    #[must_use]
    pub fn with_virtual_time(mut self, config: VirtualTimeConfig) -> Self {
        self.set_virtual_time(config);
        self
    }

    /// Configure deterministic coordinated virtual time across all machines
    /// in this session.
    pub fn set_virtual_time(&mut self, config: VirtualTimeConfig) {
        self.vtime_config = Some(config);
    }

    /// Return the active or most recent [`TimeDomainCoordinator`], if virtual
    /// time was run on this session.
    #[must_use]
    pub fn coordinator(&self) -> Option<Arc<TimeDomainCoordinator>> {
        self.coordinator.as_ref().map(Arc::clone)
    }

    /// Return the [`VirtualClock`] assigned to `machine_name` during the most
    /// recent virtual time run.
    #[must_use]
    pub fn machine_clock(
        &self,
        machine_name: &str,
    ) -> Option<Arc<VirtualClock>> {
        self.domain_clocks.get(machine_name).map(Arc::clone)
    }

    /// Add a named [`Machine`] to this session.
    ///
    /// # Errors
    ///
    /// Returns [`PlatformError::Runtime`] if `name` is already registered.
    pub fn add_machine(
        &mut self,
        name: impl Into<String>,
        machine: Machine,
    ) -> Result<(), PlatformError> {
        let name = name.into();
        if self.machines.iter().any(|(existing, _)| existing == &name) {
            return Err(PlatformError::Runtime {
                reason: format!(
                    "duplicate machine name '{name}' in multi machine session"
                ),
            });
        }
        self.stop_handle
            .stop_signals
            .lock()
            .expect("session stop_signals lock")
            .push(Arc::clone(machine.stop_signal()));
        self.machines.push((name, machine));
        Ok(())
    }

    /// Group `machine_names` into a single shared [`TimeDomain`] instead of
    /// assigning one independent [`TimeDomain`] per machine.
    ///
    /// # Errors
    ///
    /// Returns [`PlatformError::Runtime`] if `machine_names` is empty, names
    /// an unknown machine, contains duplicates, or overlaps an existing group.
    pub fn group_machines_in_domain(
        &mut self,
        domain_name: impl Into<String>,
        machine_names: &[&str],
    ) -> Result<(), PlatformError> {
        if machine_names.is_empty() {
            return Err(PlatformError::Runtime {
                reason: String::from(
                    "shared time domain group requires at least one machine",
                ),
            });
        }
        let mut seen = HashSet::new();
        let mut members = Vec::with_capacity(machine_names.len());
        for &name in machine_names {
            if !self.machines.iter().any(|(existing, _)| existing == name) {
                return Err(PlatformError::Runtime {
                    reason: format!("unknown machine '{name}'"),
                });
            }
            if !seen.insert(name) {
                return Err(PlatformError::Runtime {
                    reason: format!("duplicate machine '{name}' in group"),
                });
            }
            if self
                .domain_groups
                .iter()
                .any(|(_, g)| g.iter().any(|m| m == name))
            {
                return Err(PlatformError::Runtime {
                    reason: format!(
                        "machine '{name}' already belongs to a time domain \
                         group"
                    ),
                });
            }
            members.push(name.to_string());
        }
        self.domain_groups.push((domain_name.into(), members));
        Ok(())
    }

    /// Return a reference to the machine registered under `name`.
    #[must_use]
    pub fn machine(&self, name: &str) -> Option<&Machine> {
        self.machines
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, m)| m)
    }

    /// Return a mutable reference to the machine registered under `name`.
    #[must_use]
    pub fn machine_mut(&mut self, name: &str) -> Option<&mut Machine> {
        self.machines
            .iter_mut()
            .find(|(n, _)| n == name)
            .map(|(_, m)| m)
    }

    /// Return the names of all registered machines in registration order.
    #[must_use]
    pub fn machine_names(&self) -> Vec<&str> {
        self.machines.iter().map(|(n, _)| n.as_str()).collect()
    }

    /// Connect two machines' serial ports with a zero latency cross wired
    /// [`VirtualUartLink`].
    ///
    /// # Errors
    ///
    /// Returns [`PlatformError::Runtime`] if either machine is missing or
    /// both endpoints name the same serial port, or a serial attachment
    /// error if the serial alias index does not exist.
    pub fn connect_uart_link(
        &mut self,
        machine_a: &str,
        serial_a: usize,
        machine_b: &str,
        serial_b: usize,
    ) -> Result<Arc<VirtualUartLink>, PlatformError> {
        self.connect_uart_link_with_latency(
            machine_a, serial_a, machine_b, serial_b, 0,
        )
    }

    /// Connect two machines' serial ports with a cross wired
    /// [`VirtualUartLink`] carrying virtual propagation `latency_ps`.
    ///
    /// # Errors
    ///
    /// Returns [`PlatformError::Runtime`] if either machine is missing or
    /// both endpoints name the same serial port, or a serial attachment
    /// error if the serial alias index does not exist.
    pub fn connect_uart_link_with_latency(
        &mut self,
        machine_a: &str,
        serial_a: usize,
        machine_b: &str,
        serial_b: usize,
        latency_ps: u128,
    ) -> Result<Arc<VirtualUartLink>, PlatformError> {
        if machine_a == machine_b && serial_a == serial_b {
            return Err(PlatformError::Runtime {
                reason: format!(
                    "cannot connect {machine_a}:serial{serial_a} to itself"
                ),
            });
        }
        let idx_a = self
            .machines
            .iter()
            .position(|(n, _)| n == machine_a)
            .ok_or_else(|| PlatformError::Runtime {
                reason: format!("unknown machine '{machine_a}'"),
            })?;
        let idx_b = self
            .machines
            .iter()
            .position(|(n, _)| n == machine_b)
            .ok_or_else(|| PlatformError::Runtime {
                reason: format!("unknown machine '{machine_b}'"),
            })?;

        let link = VirtualUartLink::new();
        self.machines[idx_a]
            .1
            .attach_serial_chardev(serial_a, link.endpoint_a())?;
        self.machines[idx_b]
            .1
            .attach_serial_chardev(serial_b, link.endpoint_b())?;
        self.uart_links.push(UartLinkEntry {
            machine_a: machine_a.to_string(),
            machine_b: machine_b.to_string(),
            latency_ps,
            link: Arc::clone(&link),
        });
        Ok(link)
    }

    /// Register or retrieve a named [`VirtualCanBus`] managed by this session.
    pub fn register_can_bus(
        &mut self,
        name: impl Into<String>,
    ) -> Arc<VirtualCanBus> {
        let name = name.into();
        let entry = self.can_buses.entry(name).or_insert_with(|| CanBusEntry {
            bus: VirtualCanBus::new(),
            members: Vec::new(),
            latency_ps: 0,
        });
        Arc::clone(&entry.bus)
    }

    /// Associate `machines` with a named [`VirtualCanBus`] and virtual
    /// propagation `latency_ps` for [`TimeDomainCoordinator`] link
    /// registration and timed frame delivery.
    ///
    /// # Errors
    ///
    /// Returns [`PlatformError::Runtime`] if any machine name is unknown.
    pub fn connect_can_bus_machines(
        &mut self,
        name: impl Into<String>,
        machines: &[&str],
        latency_ps: u128,
    ) -> Result<Arc<VirtualCanBus>, PlatformError> {
        for &m in machines {
            if !self.machines.iter().any(|(existing, _)| existing == m) {
                return Err(PlatformError::Runtime {
                    reason: format!("unknown machine '{m}'"),
                });
            }
        }
        let name = name.into();
        let entry = self.can_buses.entry(name).or_insert_with(|| CanBusEntry {
            bus: VirtualCanBus::new(),
            members: Vec::new(),
            latency_ps,
        });
        entry.latency_ps = latency_ps;
        for &m in machines {
            if !entry.members.iter().any(|existing| existing == m) {
                entry.members.push(m.to_string());
            }
        }
        Ok(Arc::clone(&entry.bus))
    }

    /// Look up a previously registered [`VirtualCanBus`] by name.
    #[must_use]
    pub fn can_bus(&self, name: &str) -> Option<Arc<VirtualCanBus>> {
        self.can_buses.get(name).map(|e| Arc::clone(&e.bus))
    }

    /// Register or retrieve a named [`VirtualEthernetHub`] managed by this
    /// session.
    pub fn register_eth_hub(
        &mut self,
        name: impl Into<String>,
    ) -> Arc<VirtualEthernetHub> {
        let name = name.into();
        let entry = self.eth_hubs.entry(name).or_insert_with(|| EthHubEntry {
            hub: VirtualEthernetHub::new(),
            members: Vec::new(),
            latency_ps: 0,
        });
        Arc::clone(&entry.hub)
    }

    /// Associate `machines` with a named [`VirtualEthernetHub`] and virtual
    /// propagation `latency_ps` for [`TimeDomainCoordinator`] link
    /// registration and timed frame delivery.
    ///
    /// # Errors
    ///
    /// Returns [`PlatformError::Runtime`] if any machine name is unknown.
    pub fn connect_eth_hub_machines(
        &mut self,
        name: impl Into<String>,
        machines: &[&str],
        latency_ps: u128,
    ) -> Result<Arc<VirtualEthernetHub>, PlatformError> {
        for &m in machines {
            if !self.machines.iter().any(|(existing, _)| existing == m) {
                return Err(PlatformError::Runtime {
                    reason: format!("unknown machine '{m}'"),
                });
            }
        }
        let name = name.into();
        let entry = self.eth_hubs.entry(name).or_insert_with(|| EthHubEntry {
            hub: VirtualEthernetHub::new(),
            members: Vec::new(),
            latency_ps,
        });
        entry.latency_ps = latency_ps;
        for &m in machines {
            if !entry.members.iter().any(|existing| existing == m) {
                entry.members.push(m.to_string());
            }
        }
        Ok(Arc::clone(&entry.hub))
    }

    /// Look up a previously registered [`VirtualEthernetHub`] by name.
    #[must_use]
    pub fn eth_hub(&self, name: &str) -> Option<Arc<VirtualEthernetHub>> {
        self.eth_hubs.get(name).map(|e| Arc::clone(&e.hub))
    }

    /// Return a thread safe handle that can stop all machines concurrently.
    #[must_use]
    pub fn stop_handle(&self) -> SessionStopHandle {
        self.stop_handle.clone()
    }

    /// Request a coordinated stop across all machines in this session.
    pub fn stop_all(&self) {
        self.stop_handle.stop_all();
    }

    /// Run all machines concurrently on scoped threads and return per machine
    /// execution results keyed by machine name.
    ///
    /// When virtual time is configured on this session, one
    /// [`TimeDomainCoordinator`] manages all machine [`TimeDomain`] instances,
    /// handling both zero latency lockstep and non zero latency parallel
    /// domains uniformly with timed delivery across UART, CAN, and Ethernet
    /// interconnects.
    ///
    /// # Errors
    ///
    /// Returns [`PlatformError::Runtime`] if any machine fails to start or
    /// panics during execution.
    pub fn run_all(
        &mut self,
    ) -> Result<BTreeMap<String, MachineRunResult>, PlatformError> {
        if self.machines.is_empty() {
            return Ok(BTreeMap::new());
        }

        let mut exit_bindings: HashMap<String, MachineDomainExitGuard> =
            HashMap::new();

        let coordinated = if let Some(cfg) = self.vtime_config {
            let coordinator = TimeDomainCoordinator::new();
            let vcpu_counts: HashMap<String, usize> = self
                .machines
                .iter()
                .map(|(n, m)| (n.clone(), m.cpus().len()))
                .collect();

            struct AssignedDomain {
                domain: Arc<TimeDomain>,
                base_vcpu_idx: usize,
                remaining_machines: Arc<AtomicUsize>,
            }

            let mut assignments: HashMap<String, AssignedDomain> =
                HashMap::new();

            for (group_name, members) in &self.domain_groups {
                let total_vcpus: usize = members
                    .iter()
                    .map(|m| vcpu_counts.get(m).copied().unwrap_or(0))
                    .sum();
                let domain =
                    coordinator.add_domain(group_name, cfg, total_vcpus);
                let remaining_machines =
                    Arc::new(AtomicUsize::new(members.len()));
                let mut base = 0usize;
                for m in members {
                    let count = vcpu_counts.get(m).copied().unwrap_or(0);
                    assignments.insert(
                        m.clone(),
                        AssignedDomain {
                            domain: Arc::clone(&domain),
                            base_vcpu_idx: base,
                            remaining_machines: Arc::clone(&remaining_machines),
                        },
                    );
                    base += count;
                }
            }

            for (name, machine) in &self.machines {
                if assignments.contains_key(name) {
                    continue;
                }
                let count = machine.cpus().len();
                let domain = coordinator.add_domain(name, cfg, count);
                assignments.insert(
                    name.clone(),
                    AssignedDomain {
                        domain,
                        base_vcpu_idx: 0,
                        remaining_machines: Arc::new(AtomicUsize::new(1)),
                    },
                );
            }

            self.domain_clocks.clear();
            for (name, machine) in &mut self.machines {
                let assigned = &assignments[name];
                self.domain_clocks
                    .insert(name.clone(), Arc::clone(&assigned.domain.clock));
                machine.set_time_domain(
                    Arc::clone(&coordinator),
                    Arc::clone(&assigned.domain),
                    assigned.base_vcpu_idx,
                );
                let count = vcpu_counts.get(name).copied().unwrap_or(0);
                exit_bindings.insert(
                    name.clone(),
                    MachineDomainExitGuard {
                        coordinator: Arc::clone(&coordinator),
                        scheduler: Arc::clone(&assigned.domain.scheduler),
                        domain_id: assigned.domain.id,
                        vcpu_range: assigned.base_vcpu_idx
                            ..(assigned.base_vcpu_idx + count),
                        remaining_machines: Arc::clone(
                            &assigned.remaining_machines,
                        ),
                    },
                );
            }

            for entry in &self.uart_links {
                let dom_a = &assignments[&entry.machine_a].domain;
                let dom_b = &assignments[&entry.machine_b].domain;
                if dom_a.id != dom_b.id {
                    coordinator.add_link(dom_a.id, dom_b.id, entry.latency_ps);
                }
                if entry.latency_ps > 0 {
                    let tag_ab = format!(
                        "uart-link-{}-to-{}",
                        entry.machine_a, entry.machine_b
                    );
                    let tag_ba = format!(
                        "uart-link-{}-to-{}",
                        entry.machine_b, entry.machine_a
                    );
                    entry.link.set_timed_delivery_a_to_b(
                        entry.latency_ps,
                        Some(make_uart_timed_deliver(
                            Arc::clone(&dom_a.clock),
                            Arc::clone(&dom_b.clock),
                            tag_ab,
                        )),
                    );
                    entry.link.set_timed_delivery_b_to_a(
                        entry.latency_ps,
                        Some(make_uart_timed_deliver(
                            Arc::clone(&dom_b.clock),
                            Arc::clone(&dom_a.clock),
                            tag_ba,
                        )),
                    );
                } else {
                    entry.link.set_timed_delivery_a_to_b(0, None);
                    entry.link.set_timed_delivery_b_to_a(0, None);
                }
            }

            for (bus_name, entry) in &self.can_buses {
                let mut domains_by_id: BTreeMap<usize, Arc<VirtualClock>> =
                    BTreeMap::new();
                let mut machine_clocks: BTreeMap<
                    String,
                    (usize, Arc<VirtualClock>),
                > = BTreeMap::new();
                for m in &entry.members {
                    if let Some(a) = assignments.get(m) {
                        domains_by_id
                            .entry(a.domain.id)
                            .or_insert_with(|| Arc::clone(&a.domain.clock));
                        machine_clocks.insert(
                            m.clone(),
                            (a.domain.id, Arc::clone(&a.domain.clock)),
                        );
                    }
                }
                let ids: Vec<usize> = domains_by_id.keys().copied().collect();
                for i in 0..ids.len() {
                    for j in (i + 1)..ids.len() {
                        coordinator.add_link(ids[i], ids[j], entry.latency_ps);
                    }
                }
                if entry.latency_ps > 0 && !domains_by_id.is_empty() {
                    entry.bus.set_timed_delivery(
                        entry.latency_ps,
                        Some(make_bus_timed_deliver(
                            machine_clocks,
                            domains_by_id,
                            format!("can-bus-{bus_name}"),
                        )),
                    );
                } else {
                    entry.bus.set_timed_delivery(0, None);
                }
            }

            for (hub_name, entry) in &self.eth_hubs {
                let mut domains_by_id: BTreeMap<usize, Arc<VirtualClock>> =
                    BTreeMap::new();
                let mut machine_clocks: BTreeMap<
                    String,
                    (usize, Arc<VirtualClock>),
                > = BTreeMap::new();
                for m in &entry.members {
                    if let Some(a) = assignments.get(m) {
                        domains_by_id
                            .entry(a.domain.id)
                            .or_insert_with(|| Arc::clone(&a.domain.clock));
                        machine_clocks.insert(
                            m.clone(),
                            (a.domain.id, Arc::clone(&a.domain.clock)),
                        );
                    }
                }
                let ids: Vec<usize> = domains_by_id.keys().copied().collect();
                for i in 0..ids.len() {
                    for j in (i + 1)..ids.len() {
                        coordinator.add_link(ids[i], ids[j], entry.latency_ps);
                    }
                }
                if !domains_by_id.is_empty() {
                    entry.hub.set_timed_delivery(
                        entry.latency_ps,
                        Some(make_bus_timed_deliver(
                            machine_clocks,
                            domains_by_id,
                            format!("eth-hub-{hub_name}"),
                        )),
                    );
                } else {
                    entry.hub.set_timed_delivery(0, None);
                }
            }

            self.coordinator = Some(Arc::clone(&coordinator));
            *self
                .stop_handle
                .coordinator
                .lock()
                .expect("session coordinator lock") =
                Some(Arc::clone(&coordinator));
            true
        } else {
            false
        };

        let mut results = BTreeMap::new();
        let mut first_err: Option<PlatformError> = None;

        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(self.machines.len());
            for (name, machine) in &mut self.machines {
                let name_ref = name.as_str();
                let exit_guard = exit_bindings.remove(name);
                handles.push((
                    name_ref,
                    scope.spawn(move || {
                        let _guard = exit_guard;
                        machine.run()
                    }),
                ));
            }
            for (name, handle) in handles {
                match handle.join() {
                    Ok(Ok(res)) => {
                        results.insert(name.to_string(), res);
                    }
                    Ok(Err(err)) => {
                        first_err.get_or_insert(err);
                    }
                    Err(payload) => {
                        let msg = if let Some(s) =
                            payload.downcast_ref::<&str>()
                        {
                            (*s).to_string()
                        } else if let Some(s) = payload.downcast_ref::<String>()
                        {
                            s.clone()
                        } else {
                            String::from("unknown panic payload")
                        };
                        first_err.get_or_insert(PlatformError::Runtime {
                            reason: format!(
                                "machine '{name}' thread panicked: {msg}"
                            ),
                        });
                    }
                }
            }
        });

        if coordinated {
            *self
                .stop_handle
                .coordinator
                .lock()
                .expect("session coordinator lock") = None;
            for entry in &self.uart_links {
                entry.link.set_timed_delivery_a_to_b(0, None);
                entry.link.set_timed_delivery_b_to_a(0, None);
            }
            for entry in self.can_buses.values() {
                entry.bus.set_timed_delivery(0, None);
            }
            for entry in self.eth_hubs.values() {
                entry.hub.set_timed_delivery(0, None);
            }
            for (_, machine) in &mut self.machines {
                machine.clear_time_domain();
            }
        }

        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(results)
    }
}

impl Default for MultiMachineSession {
    fn default() -> Self {
        Self::new()
    }
}
