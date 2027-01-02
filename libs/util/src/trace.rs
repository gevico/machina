//! Unified thread local and shared event tracer for debugging and analysis.
//!
//! ## Multithreading model
//!
//! 1. All trace emitters share a single internal sink dispatcher
//!    (`emit_line`) gated by fast relaxed atomic checks, ensuring zero
//!    formatting or locking overhead when tracing is disabled.
//! 2. [`init_trace`] opens a thread local [`TRACE_FILE`] and sets the global
//!    [`ENABLED`] gate. Threads without a local file silently drop local file
//!    output even while [`trace_enabled`] reports `true`.
//! 3. [`init_shared_trace`] and [`enable_ring_buffer`] configure the shared
//!    thread safe [`TRACE_HUB`], capturing events from every thread into a
//!    shared file and/or a bounded in memory ring buffer.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError, RwLock};

static ENABLED: AtomicBool = AtomicBool::new(false);
static SHARED_FILE_ENABLED: AtomicBool = AtomicBool::new(false);
static RING_ENABLED: AtomicBool = AtomicBool::new(false);
static DEVICE_TRACE_ENABLED: AtomicBool = AtomicBool::new(false);
static FUNC_TRACE_ENABLED: AtomicBool = AtomicBool::new(false);

struct TraceHub {
    file: Option<File>,
    ring: VecDeque<String>,
    ring_cap: usize,
}

impl TraceHub {
    const fn new() -> Self {
        Self {
            file: None,
            ring: VecDeque::new(),
            ring_cap: 0,
        }
    }
}

struct DeviceTraceFilter {
    all: bool,
    patterns: Vec<String>,
}

impl DeviceTraceFilter {
    const fn new() -> Self {
        Self {
            all: false,
            patterns: Vec::new(),
        }
    }
}

static TRACE_HUB: Mutex<TraceHub> = Mutex::new(TraceHub::new());
static DEVICE_FILTER: RwLock<DeviceTraceFilter> =
    RwLock::new(DeviceTraceFilter::new());

thread_local! {
    static TRACE_FILE: RefCell<Option<File>> =
        const { RefCell::new(None) };
}

/// Open a trace file for the **current thread** and enable tracing globally.
///
/// Each thread that should produce local file output must call this on
/// itself with its own path; the local trace destination is thread local.
///
/// # Errors
///
/// Returns an error if the file cannot be created.
pub fn init_trace(path: &str) -> std::io::Result<()> {
    let file = File::create(path)?;
    TRACE_FILE.with(|f| {
        *f.borrow_mut() = Some(file);
    });
    ENABLED.store(true, Ordering::Relaxed);
    Ok(())
}

/// Fast check whether *some* thread has enabled local tracing.
///
/// Returns `false` when no thread has ever called [`init_trace`]. A `true`
/// result does **not** mean the calling thread has a local trace file open:
/// a thread that has not called [`init_trace`] drops thread local file output
/// even when this returns `true`.
#[inline]
pub fn trace_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Open a global thread safe trace file shared by all threads.
///
/// # Errors
///
/// Returns an error if the file cannot be created.
pub fn init_shared_trace(path: impl AsRef<Path>) -> std::io::Result<()> {
    let file = File::create(path)?;
    let mut hub = TRACE_HUB.lock().unwrap_or_else(PoisonError::into_inner);
    hub.file = Some(file);
    SHARED_FILE_ENABLED.store(true, Ordering::Release);
    Ok(())
}

/// Close and disable the shared trace file sink.
pub fn disable_shared_trace() {
    let mut hub = TRACE_HUB.lock().unwrap_or_else(PoisonError::into_inner);
    hub.file = None;
    SHARED_FILE_ENABLED.store(false, Ordering::Release);
}

/// Fast check whether the shared trace file sink is enabled.
#[inline]
pub fn shared_trace_enabled() -> bool {
    SHARED_FILE_ENABLED.load(Ordering::Relaxed)
}

/// Enable or resize the bounded in memory trace event ring buffer.
///
/// Passing `0` disables and clears the ring buffer.
pub fn enable_ring_buffer(cap: usize) {
    let mut hub = TRACE_HUB.lock().unwrap_or_else(PoisonError::into_inner);
    hub.ring_cap = cap;
    if cap == 0 {
        hub.ring.clear();
        RING_ENABLED.store(false, Ordering::Release);
    } else {
        while hub.ring.len() > cap {
            hub.ring.pop_front();
        }
        RING_ENABLED.store(true, Ordering::Release);
    }
}

/// Fast check whether the in memory trace ring buffer is enabled.
#[inline]
pub fn ring_buffer_enabled() -> bool {
    RING_ENABLED.load(Ordering::Relaxed)
}

/// Return up to `limit` most recent formatted trace lines in chronological
/// order.
pub fn recent_events(limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let hub = TRACE_HUB.lock().unwrap_or_else(PoisonError::into_inner);
    let start = hub.ring.len().saturating_sub(limit);
    hub.ring.iter().skip(start).cloned().collect()
}

/// Clear all buffered lines in the in memory trace ring buffer.
pub fn clear_events() {
    let mut hub = TRACE_HUB.lock().unwrap_or_else(PoisonError::into_inner);
    hub.ring.clear();
}

#[inline]
fn current_thread_has_sink() -> bool {
    if shared_trace_enabled() || ring_buffer_enabled() {
        return true;
    }
    if !trace_enabled() {
        return false;
    }
    TRACE_FILE.with(|f| f.borrow().is_some())
}

fn emit_line(line: &str) {
    if shared_trace_enabled() || ring_buffer_enabled() {
        let mut hub = TRACE_HUB.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(file) = hub.file.as_mut() {
            let _ = writeln!(file, "{line}");
        }
        if hub.ring_cap > 0 {
            while hub.ring.len() >= hub.ring_cap {
                hub.ring.pop_front();
            }
            hub.ring.push_back(line.to_string());
        }
    }
    if trace_enabled() {
        TRACE_FILE.with(|f| {
            if let Some(file) = f.borrow_mut().as_mut() {
                let _ = writeln!(file, "{line}");
            }
        });
    }
}

/// Fast check whether any per device MMIO trace filter is active.
#[inline]
pub fn device_trace_enabled() -> bool {
    DEVICE_TRACE_ENABLED.load(Ordering::Relaxed)
}

/// Enable per device MMIO tracing for `name`.
///
/// `"*"` or `"all"` enables tracing for all devices; any other string
/// matches device names by exact or prefix match.
pub fn enable_device_trace(name: &str) {
    if name.is_empty() {
        return;
    }
    let mut filter = DEVICE_FILTER
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    if name == "*" || name.eq_ignore_ascii_case("all") {
        filter.all = true;
    } else if !filter.patterns.iter().any(|p| p == name) {
        filter.patterns.push(name.to_string());
        filter.patterns.sort();
    }
    DEVICE_TRACE_ENABLED.store(true, Ordering::Release);
}

/// Disable per device MMIO tracing for `name`.
pub fn disable_device_trace(name: &str) {
    let mut filter = DEVICE_FILTER
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    if name == "*" {
        filter.all = false;
    } else if name.eq_ignore_ascii_case("all") {
        filter.all = false;
        filter.patterns.clear();
    } else {
        filter.patterns.retain(|p| p != name);
    }
    let active = filter.all || !filter.patterns.is_empty();
    DEVICE_TRACE_ENABLED.store(active, Ordering::Release);
}

/// Disable all per device MMIO trace filters.
pub fn clear_device_trace() {
    let mut filter = DEVICE_FILTER
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    filter.all = false;
    filter.patterns.clear();
    DEVICE_TRACE_ENABLED.store(false, Ordering::Release);
}

/// Return all currently enabled device trace patterns.
pub fn list_traced_devices() -> Vec<String> {
    let filter = DEVICE_FILTER.read().unwrap_or_else(PoisonError::into_inner);
    let mut list =
        Vec::with_capacity(filter.patterns.len() + usize::from(filter.all));
    if filter.all {
        list.push("*".to_string());
    }
    list.extend(filter.patterns.iter().cloned());
    list
}

/// Return whether MMIO accesses to `device` match the active device trace
/// filter.
pub fn is_device_traced(device: &str) -> bool {
    if !device_trace_enabled() {
        return false;
    }
    let filter = DEVICE_FILTER.read().unwrap_or_else(PoisonError::into_inner);
    if filter.all {
        return true;
    }
    filter.patterns.iter().any(|pat| {
        let prefix = pat.strip_suffix('*').unwrap_or(pat.as_str());
        device.starts_with(prefix)
    })
}

/// Record a per device MMIO access when `device` matches the active device
/// trace filter.
pub fn trace_device_mmio(
    device: &str,
    addr: u64,
    offset: u64,
    size: u32,
    val: u64,
    is_write: bool,
) {
    if !is_device_traced(device) || !current_thread_has_sink() {
        return;
    }
    let dir = if is_write { 'W' } else { 'R' };
    let line = format!(
        "DEV_MMIO {dir} dev={device} addr=0x{addr:016x} \
         off=0x{offset:x} size={size} val=0x{val:016x}"
    );
    emit_line(&line);
}

/// Record a device register diagnostic event when any trace sink is active.
pub fn trace_reg_diag(
    device: &str,
    offset: u64,
    size: u32,
    val: u64,
    is_write: bool,
    reason: &str,
) {
    if !current_thread_has_sink() {
        return;
    }
    let dir = if is_write { 'W' } else { 'R' };
    let line = format!(
        "REG_DIAG {dir} dev={device} off=0x{offset:x} \
         size={size} val=0x{val:016x} reason={reason}"
    );
    emit_line(&line);
}

/// Enable or disable ELF function entry tracing.
pub fn set_func_trace(enabled: bool) {
    FUNC_TRACE_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Fast check whether ELF function entry tracing is enabled.
#[inline]
pub fn func_trace_enabled() -> bool {
    FUNC_TRACE_ENABLED.load(Ordering::Relaxed)
}

/// Record entry into a guest function symbol.
pub fn trace_func_entry(vcpu: u32, pc: u64, symbol: &str, vtime: Option<u64>) {
    if !func_trace_enabled() || !current_thread_has_sink() {
        return;
    }
    let line = match vtime {
        Some(t) => {
            format!("FUNC cpu={vcpu} pc=0x{pc:016x} sym={symbol} vtime={t}")
        }
        None => format!("FUNC cpu={vcpu} pc=0x{pc:016x} sym={symbol}"),
    };
    emit_line(&line);
}

/// Record a CSR write.
pub fn trace_csr(name: &str, val: u64) {
    if !current_thread_has_sink() {
        return;
    }
    let line = format!("CSR {name} <- 0x{val:016x}");
    emit_line(&line);
}

/// Record an exception event.
pub fn trace_exception(cause: u64, pc: u64) {
    if !current_thread_has_sink() {
        return;
    }
    let line = format!("EXC cause={cause} pc=0x{pc:016x}");
    emit_line(&line);
}

/// Record translation of a guest TB.
pub fn trace_tb(pc: u64, flags: u32) {
    if !current_thread_has_sink() {
        return;
    }
    let line = format!("TB pc=0x{pc:016x} flags=0x{flags:08x}");
    emit_line(&line);
}

/// Record an MMIO access.
pub fn trace_mmio(addr: u64, size: u32, val: u64, is_write: bool) {
    if !current_thread_has_sink() {
        return;
    }
    let dir = if is_write { 'W' } else { 'R' };
    let line =
        format!("MMIO {dir} addr=0x{addr:016x} size={size} val=0x{val:016x}");
    emit_line(&line);
}
