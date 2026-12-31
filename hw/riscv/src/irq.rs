//! Per-hart RISC-V CPU interrupt sink and exec-loop exit request handle.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use machina_core::wfi::WfiWaker;
use machina_hw_core::irq::IrqSink;

/// Callback invoked when an interrupt line is raised to break `goto_tb`
/// chains on the target hart.
pub type CpuExitRequest = Arc<dyn Fn() + Send + Sync>;

/// IRQ sink that updates a per-hart `SharedMip` (`Arc<AtomicU64>`), triggers
/// an optional exec-loop exit request, and wakes the hart's `WfiWaker`.
pub struct RiscvCpuIrqSink {
    shared_mip: Arc<AtomicU64>,
    wfi_waker: Arc<WfiWaker>,
    exit_request: Mutex<Option<CpuExitRequest>>,
}

impl RiscvCpuIrqSink {
    pub fn new(shared_mip: Arc<AtomicU64>, wfi_waker: Arc<WfiWaker>) -> Self {
        Self {
            shared_mip,
            wfi_waker,
            exit_request: Mutex::new(None),
        }
    }

    pub fn with_exit_request(
        shared_mip: Arc<AtomicU64>,
        wfi_waker: Arc<WfiWaker>,
        exit_request: CpuExitRequest,
    ) -> Self {
        Self {
            shared_mip,
            wfi_waker,
            exit_request: Mutex::new(Some(exit_request)),
        }
    }

    pub fn set_exit_request(&self, exit_request: Option<CpuExitRequest>) {
        *self.exit_request.lock().expect("exit_request lock") = exit_request;
    }
}

impl IrqSink for RiscvCpuIrqSink {
    fn set_irq(&self, irq: u32, level: bool) {
        let bit = 1u64 << irq;
        if level {
            self.shared_mip.fetch_or(bit, Ordering::SeqCst);
            // Break goto_tb chaining before waking WFI so a running hart
            // observes the new pending IRQ.
            if let Some(ref request) =
                *self.exit_request.lock().expect("exit_request lock")
            {
                request();
            }
            self.wfi_waker.wake();
        } else {
            self.shared_mip.fetch_and(!bit, Ordering::SeqCst);
        }
    }
}
