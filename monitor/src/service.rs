// MonitorService: shared backend for MMP and HMP.

use std::sync::Arc;

use machina_core::monitor::{CpuSnapshot, MonitorState, VmState};
use machina_core::stimulus::{StimulusAction, StimulusQueue};
use machina_core::vtime::VirtualClock;
use machina_memory::fault_inject::{FaultInjector, FaultRule};
use machina_util::trace;

/// Default ring buffer capacity enabled automatically when tracing starts.
const DEFAULT_TRACE_RING_CAP: usize = 4096;

/// Callback delivering immediate bytes to a serial UART receive FIFO.
pub type UartInjectorFn =
    Arc<dyn Fn(usize, &[u8]) -> Result<(), String> + Send + Sync>;

/// Callback driving an external GPIO input pin on a named device.
pub type GpioInjectorFn =
    Arc<dyn Fn(&str, u32, bool) -> Result<(), String> + Send + Sync>;

/// Central monitor service shared by all transports.
pub struct MonitorService {
    pub state: Arc<MonitorState>,
    /// Total guest RAM in bytes, populated by `main.rs` after CLI
    /// parsing and read by `info memory` / `query-memory`. `0` until
    /// it is explicitly set, which is the case in unit tests that do
    /// not exercise memory aware commands.
    ram_size_bytes: u64,
    fault_injector: Option<Arc<FaultInjector>>,
    stimulus_queue: Option<Arc<StimulusQueue>>,
    vclock: Option<Arc<VirtualClock>>,
    uart_injector: Option<UartInjectorFn>,
    gpio_injector: Option<GpioInjectorFn>,
}

impl MonitorService {
    #[must_use]
    pub fn new(state: Arc<MonitorState>) -> Self {
        Self {
            state,
            ram_size_bytes: 0,
            fault_injector: None,
            stimulus_queue: None,
            vclock: None,
            uart_injector: None,
            gpio_injector: None,
        }
    }

    /// Record the guest RAM size in bytes so the monitor can report
    /// it through `info memory`.
    pub fn set_ram_size(&mut self, bytes: u64) {
        self.ram_size_bytes = bytes;
    }

    /// Guest RAM size in bytes as last set by `set_ram_size`.
    #[must_use]
    pub const fn ram_size(&self) -> u64 {
        self.ram_size_bytes
    }

    /// Attach the machine MMIO fault injector.
    pub fn set_fault_injector(&mut self, injector: Arc<FaultInjector>) {
        self.fault_injector = Some(injector);
    }

    /// Return the attached MMIO fault injector, if configured.
    #[must_use]
    pub fn fault_injector(&self) -> Option<Arc<FaultInjector>> {
        self.fault_injector.as_ref().map(Arc::clone)
    }

    /// Attach the deterministic stimulus queue for timed injections.
    pub fn set_stimulus_queue(&mut self, queue: Arc<StimulusQueue>) {
        self.stimulus_queue = Some(queue);
    }

    /// Return the attached stimulus queue, if configured.
    #[must_use]
    pub fn stimulus_queue(&self) -> Option<Arc<StimulusQueue>> {
        self.stimulus_queue.as_ref().map(Arc::clone)
    }

    /// Attach the shared virtual clock for time queries.
    pub fn set_virtual_clock(&mut self, vclock: Arc<VirtualClock>) {
        self.vclock = Some(vclock);
    }

    /// Return the attached virtual clock, if configured.
    #[must_use]
    pub fn virtual_clock(&self) -> Option<Arc<VirtualClock>> {
        self.vclock.as_ref().map(Arc::clone)
    }

    /// Attach an immediate UART receive injection callback.
    pub fn set_uart_injector(&mut self, injector: UartInjectorFn) {
        self.uart_injector = Some(injector);
    }

    /// Attach an immediate GPIO pin injection callback.
    pub fn set_gpio_injector(&mut self, injector: GpioInjectorFn) {
        self.gpio_injector = Some(injector);
    }

    #[must_use]
    pub fn query_status(&self) -> bool {
        // Only report paused when actually parked.
        let s = self.state.vm_state();
        s == VmState::Running || s == VmState::PauseRequested
    }

    pub fn stop(&self) {
        self.state.request_stop();
    }

    pub fn cont(&self) {
        self.state.request_cont();
    }

    pub fn quit(&self) {
        self.state.request_quit();
    }

    #[must_use]
    pub fn query_cpus(&self) -> Vec<CpuInfo> {
        let running = self.query_status();
        let snap = self.state.read_snapshot();
        vec![CpuInfo {
            cpu_index: 0,
            // PC is only accurate when paused.
            pc: if running {
                0
            } else {
                snap.as_ref().map_or(0, |s| s.pc)
            },
            halted: if running {
                false
            } else {
                snap.as_ref().is_some_and(|s| s.halted)
            },
            arch: "riscv64".to_string(),
        }]
    }

    #[must_use]
    pub fn take_snapshot(&self) -> Option<CpuSnapshot> {
        self.state.read_snapshot()
    }

    /// Return current `(ticks, insns)` when virtual time is attached.
    #[must_use]
    pub fn query_vtime(&self) -> Option<(u64, u64)> {
        self.vclock.as_ref().map(|c| (c.ticks(), c.insns()))
    }

    /// Return current virtual time in nanoseconds when virtual time is
    /// attached.
    #[must_use]
    pub fn query_vtime_ns(&self) -> Option<u64> {
        self.vclock.as_ref().map(|c| c.now_ns())
    }

    /// Enable per device MMIO tracing for `name`.
    pub fn trace_device_add(&self, name: &str) {
        ensure_ring_buffer();
        trace::enable_device_trace(name);
    }

    /// Disable per device MMIO tracing for `name`.
    pub fn trace_device_remove(&self, name: &str) {
        trace::disable_device_trace(name);
    }

    /// Enable per device MMIO tracing for all devices.
    pub fn trace_device_all(&self) {
        ensure_ring_buffer();
        trace::enable_device_trace("*");
    }

    /// Clear all per device MMIO trace filters.
    pub fn trace_device_clear(&self) {
        trace::clear_device_trace();
    }

    /// List all active per device MMIO trace patterns.
    #[must_use]
    pub fn trace_device_list(&self) -> Vec<String> {
        trace::list_traced_devices()
    }

    /// Enable or disable ELF function entry tracing.
    pub fn trace_funcs_set(&self, enabled: bool) {
        if enabled {
            ensure_ring_buffer();
        }
        trace::set_func_trace(enabled);
    }

    /// Return whether ELF function entry tracing is enabled.
    #[must_use]
    pub fn trace_funcs_enabled(&self) -> bool {
        trace::func_trace_enabled()
    }

    /// Return up to `limit` most recent buffered trace lines.
    #[must_use]
    pub fn trace_log(&self, limit: usize) -> Vec<String> {
        trace::recent_events(limit)
    }

    /// Install an MMIO fault injection rule and return its assigned ID.
    ///
    /// # Errors
    ///
    /// Returns an error if no fault injector is attached.
    pub fn inject_fault(&self, rule: FaultRule) -> Result<u64, String> {
        let Some(ref injector) = self.fault_injector else {
            return Err("fault injector not attached".to_string());
        };
        Ok(injector.add_rule(rule))
    }

    /// Remove a fault rule by ID.
    ///
    /// # Errors
    ///
    /// Returns an error if no fault injector is attached.
    pub fn remove_fault(&self, id: u64) -> Result<bool, String> {
        let Some(ref injector) = self.fault_injector else {
            return Err("fault injector not attached".to_string());
        };
        Ok(injector.remove_rule(id))
    }

    /// Remove all configured MMIO fault rules.
    ///
    /// # Errors
    ///
    /// Returns an error if no fault injector is attached.
    pub fn clear_faults(&self) -> Result<(), String> {
        let Some(ref injector) = self.fault_injector else {
            return Err("fault injector not attached".to_string());
        };
        injector.clear();
        Ok(())
    }

    /// Return all installed MMIO fault rules.
    ///
    /// # Errors
    ///
    /// Returns an error if no fault injector is attached.
    pub fn list_faults(&self) -> Result<Vec<FaultRule>, String> {
        let Some(ref injector) = self.fault_injector else {
            return Err("fault injector not attached".to_string());
        };
        Ok(injector.list_rules())
    }

    /// Deliver `bytes` immediately to the UART receive FIFO at `serial_idx`.
    ///
    /// # Errors
    ///
    /// Returns an error if no UART injector is attached or delivery fails.
    pub fn inject_uart(
        &self,
        serial_idx: usize,
        bytes: &[u8],
    ) -> Result<(), String> {
        let Some(ref injector) = self.uart_injector else {
            return Err("UART injector not attached".to_string());
        };
        injector(serial_idx, bytes)
    }

    /// Schedule `bytes` for UART receive delivery at virtual `tick`.
    ///
    /// # Errors
    ///
    /// Returns an error if no stimulus queue or active virtual clock is
    /// attached.
    pub fn inject_uart_at(
        &self,
        tick: u64,
        serial_idx: usize,
        bytes: Vec<u8>,
    ) -> Result<u64, String> {
        let Some(ref queue) = self.stimulus_queue else {
            return Err("stimulus queue not attached".to_string());
        };
        let Some(ref vclock) = self.vclock else {
            return Err("virtual clock not active".to_string());
        };
        let freq_hz = vclock.config().freq_hz;
        Ok(queue.schedule_at_tick(
            tick,
            freq_hz,
            StimulusAction::UartRx {
                serial: serial_idx,
                bytes,
            },
        ))
    }

    /// Drive an external GPIO input `pin` on `device` immediately.
    ///
    /// # Errors
    ///
    /// Returns an error if no GPIO injector is attached or delivery fails.
    pub fn inject_gpio(
        &self,
        device: &str,
        pin: u32,
        level: bool,
    ) -> Result<(), String> {
        let Some(ref injector) = self.gpio_injector else {
            return Err("GPIO injector not attached".to_string());
        };
        injector(device, pin, level)
    }

    /// Schedule an external GPIO pin transition at virtual `tick`.
    ///
    /// # Errors
    ///
    /// Returns an error if no stimulus queue or active virtual clock is
    /// attached.
    pub fn inject_gpio_at(
        &self,
        tick: u64,
        device: String,
        pin: u32,
        level: bool,
    ) -> Result<u64, String> {
        let Some(ref queue) = self.stimulus_queue else {
            return Err("stimulus queue not attached".to_string());
        };
        let Some(ref vclock) = self.vclock else {
            return Err("virtual clock not active".to_string());
        };
        let freq_hz = vclock.config().freq_hz;
        Ok(queue.schedule_at_tick(
            tick,
            freq_hz,
            StimulusAction::GpioPin { device, pin, level },
        ))
    }
}

fn ensure_ring_buffer() {
    if !trace::ring_buffer_enabled() {
        trace::enable_ring_buffer(DEFAULT_TRACE_RING_CAP);
    }
}

pub struct CpuInfo {
    pub cpu_index: u32,
    pub pc: u64,
    pub halted: bool,
    pub arch: String,
}
