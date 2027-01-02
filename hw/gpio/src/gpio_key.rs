// GPIO key device.
//
// Models a human keypress: every GPIO input callback raises the
// outbound IRQ and schedules/rearms a 100ms timer, matching
// the reference behavior. Reset cancels the pending timer without
// lowering the IRQ line.

use std::sync::Arc;

use machina_hw_core::bus::SysBusDeviceState;
use machina_hw_core::clock::{ClockSource, TimerToken};
use machina_hw_core::irq::IrqLine;

const GPIO_KEY_LATENCY_NS: u64 = 100_000_000; // 100ms

#[derive(machina_hw_core::SysBusDevice)]
#[mom(state = state, lock = "parking_lot_child")]
pub struct GpioKey {
    state: parking_lot::Mutex<SysBusDeviceState>,
    irq: IrqLine,
    clock: ClockSource,
    timer: parking_lot::Mutex<Option<TimerToken>>,
}

impl GpioKey {
    pub fn new(irq: IrqLine, clock: ClockSource) -> Arc<Self> {
        Self::new_named("gpio_key", irq, clock)
    }

    pub fn new_named(
        local_id: &str,
        irq: IrqLine,
        clock: ClockSource,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: parking_lot::Mutex::new(SysBusDeviceState::new(local_id)),
            irq,
            clock,
            timer: parking_lot::Mutex::new(None),
        })
    }

    /// GPIO input: every callback models a keypress.
    ///
    /// Raises IRQ and schedules/rearms the 100ms timer regardless
    /// of the input level.
    pub fn set_gpio(&self, _level: bool) {
        self.cancel_timer();
        self.irq.raise();

        let irq = self.irq.clone();
        let token =
            self.clock.schedule_after_ns(GPIO_KEY_LATENCY_NS, move || {
                irq.lower();
            });

        *self.timer.lock() = Some(token);
    }

    /// Reset: cancel the pending timer without lowering IRQ.
    pub fn reset_runtime(&self) {
        self.cancel_timer();
    }

    fn cancel_timer(&self) {
        let mut slot = self.timer.lock();
        if let Some(token) = slot.take() {
            token.cancel();
        }
    }
}

impl Drop for GpioKey {
    fn drop(&mut self) {
        self.cancel_timer();
    }
}
