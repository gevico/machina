//! ARMv8 Architected Generic Timer.
//!
//! Built directly on Machina's unified [`ClockSource`] facade so peripheral
//! code never touches simulator virtual clock internals. Drives both the
//! EL1 Physical Timer (PPI 30) and Virtual Timer (PPI 27) comparators.

use std::sync::{Arc, Mutex, Weak};

use machina_hw_core::clock::{ClockSource, TimerToken};
use machina_hw_core::irq::InterruptSource;

/// Default architectural counter frequency (62.5 MHz, standard for ARM64 virt).
pub const ARM_TIMER_DEFAULT_FREQ_HZ: u64 = 62_500_000;

/// Timer control register bits (`CNTP_CTL_EL0` / `CNTV_CTL_EL0`).
pub const TIMER_CTL_ENABLE: u64 = 1 << 0;
pub const TIMER_CTL_IMASK: u64 = 1 << 1;
pub const TIMER_CTL_ISTATUS: u64 = 1 << 2;

#[derive(Default)]
struct ChannelState {
    ctl: u64,
    cval: u64,
    token: Option<TimerToken>,
    irq: Option<InterruptSource>,
}

impl ChannelState {
    fn is_asserted(&self, now_ticks: u64) -> bool {
        (self.ctl & TIMER_CTL_ENABLE) != 0 && now_ticks >= self.cval
    }

    fn effective_ctl(&self, now_ticks: u64) -> u64 {
        let mut ctl = self.ctl & (TIMER_CTL_ENABLE | TIMER_CTL_IMASK);
        if self.is_asserted(now_ticks) {
            ctl |= TIMER_CTL_ISTATUS;
        }
        ctl
    }

    fn irq_level(&self, now_ticks: u64) -> bool {
        self.is_asserted(now_ticks) && (self.ctl & TIMER_CTL_IMASK) == 0
    }
}

struct TimerInner {
    freq_hz: u64,
    clock: ClockSource,
    base_ns: u64,
    phys: ChannelState,
    virt: ChannelState,
    self_weak: Weak<ArmGenericTimer>,
}

/// ARMv8 Architected Generic Timer shared between a CPU cluster and the GIC.
pub struct ArmGenericTimer {
    inner: Mutex<TimerInner>,
}

impl ArmGenericTimer {
    /// Create a generic timer clocked by `clock` at `freq_hz`.
    #[must_use]
    pub fn new(freq_hz: u64, clock: ClockSource) -> Arc<Self> {
        let freq_hz = freq_hz.max(1);
        let base_ns = clock.now_ns();
        Arc::new_cyclic(|weak| Self {
            inner: Mutex::new(TimerInner {
                freq_hz,
                clock,
                base_ns,
                phys: ChannelState::default(),
                virt: ChannelState::default(),
                self_weak: weak.clone(),
            }),
        })
    }

    /// Rebind the timer onto another [`ClockSource`] (e.g., virtual time).
    pub fn attach_clock(&self, clock: ClockSource) {
        let mut inner = self.inner.lock().unwrap();
        inner.phys.token = None;
        inner.virt.token = None;
        inner.base_ns = clock.now_ns();
        inner.clock = clock;
        Self::rearm_locked(&mut inner, false);
        Self::rearm_locked(&mut inner, true);
    }

    /// Configured counter frequency (`CNTFRQ_EL0`) in Hz.
    #[must_use]
    pub fn freq_hz(&self) -> u64 {
        self.inner.lock().unwrap().freq_hz
    }

    /// Current architectural counter value (`CNTPCT_EL0` / `CNTVCT_EL0`).
    #[must_use]
    pub fn counter_ticks(&self) -> u64 {
        let inner = self.inner.lock().unwrap();
        Self::ticks_locked(&inner)
    }

    /// Connect EL1 Physical Timer interrupt output (typically PPI 30).
    pub fn connect_phys_irq(&self, source: InterruptSource) {
        let mut inner = self.inner.lock().unwrap();
        inner.phys.irq = Some(source);
        Self::sync_irq_locked(&inner, false);
    }

    /// Connect EL1 Virtual Timer interrupt output (typically PPI 27).
    pub fn connect_virt_irq(&self, source: InterruptSource) {
        let mut inner = self.inner.lock().unwrap();
        inner.virt.irq = Some(source);
        Self::sync_irq_locked(&inner, true);
    }

    /// Reset comparator registers and cancel pending timer callbacks.
    pub fn reset(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.base_ns = inner.clock.now_ns();
        inner.phys.ctl = 0;
        inner.phys.cval = 0;
        inner.phys.token = None;
        if let Some(irq) = &inner.phys.irq {
            irq.lower();
        }
        inner.virt.ctl = 0;
        inner.virt.cval = 0;
        inner.virt.token = None;
        if let Some(irq) = &inner.virt.irq {
            irq.lower();
        }
    }

    /// Read `CNTP_CTL_EL0` (`is_virt == false`) or `CNTV_CTL_EL0` (`true`).
    #[must_use]
    pub fn read_ctl(&self, is_virt: bool) -> u64 {
        let inner = self.inner.lock().unwrap();
        let now = Self::ticks_locked(&inner);
        let ch = if is_virt { &inner.virt } else { &inner.phys };
        ch.effective_ctl(now)
    }

    /// Write `CNTP_CTL_EL0` or `CNTV_CTL_EL0`.
    pub fn write_ctl(&self, is_virt: bool, value: u64) {
        let mut inner = self.inner.lock().unwrap();
        let ch = if is_virt {
            &mut inner.virt
        } else {
            &mut inner.phys
        };
        ch.ctl = value & (TIMER_CTL_ENABLE | TIMER_CTL_IMASK);
        Self::rearm_locked(&mut inner, is_virt);
    }

    /// Read `CNTP_CVAL_EL0` or `CNTV_CVAL_EL0`.
    #[must_use]
    pub fn read_cval(&self, is_virt: bool) -> u64 {
        let inner = self.inner.lock().unwrap();
        if is_virt {
            inner.virt.cval
        } else {
            inner.phys.cval
        }
    }

    /// Write `CNTP_CVAL_EL0` or `CNTV_CVAL_EL0`.
    pub fn write_cval(&self, is_virt: bool, cval: u64) {
        let mut inner = self.inner.lock().unwrap();
        if is_virt {
            inner.virt.cval = cval;
        } else {
            inner.phys.cval = cval;
        }
        Self::rearm_locked(&mut inner, is_virt);
    }

    /// Read `CNTP_TVAL_EL0` or `CNTV_TVAL_EL0` (signed 32-bit remaining ticks).
    #[must_use]
    pub fn read_tval(&self, is_virt: bool) -> u64 {
        let inner = self.inner.lock().unwrap();
        let now = Self::ticks_locked(&inner);
        let cval = if is_virt {
            inner.virt.cval
        } else {
            inner.phys.cval
        };
        u64::from(cval.wrapping_sub(now) as u32)
    }

    /// Write `CNTP_TVAL_EL0` or `CNTV_TVAL_EL0` (sets `CVAL = now + sext32`).
    pub fn write_tval(&self, is_virt: bool, tval: u64) {
        let mut inner = self.inner.lock().unwrap();
        let now = Self::ticks_locked(&inner);
        let delta = i64::from(tval as i32) as u64;
        let cval = now.wrapping_add(delta);
        if is_virt {
            inner.virt.cval = cval;
        } else {
            inner.phys.cval = cval;
        }
        Self::rearm_locked(&mut inner, is_virt);
    }

    /// Refresh IRQ output levels against the current clock reading.
    pub fn poll(&self) {
        let inner = self.inner.lock().unwrap();
        Self::sync_irq_locked(&inner, false);
        Self::sync_irq_locked(&inner, true);
    }

    fn ticks_locked(inner: &TimerInner) -> u64 {
        let elapsed_ns = inner.clock.now_ns().saturating_sub(inner.base_ns);
        ((u128::from(elapsed_ns) * u128::from(inner.freq_hz))
            / 1_000_000_000u128) as u64
    }

    fn sync_irq_locked(inner: &TimerInner, is_virt: bool) {
        let now = Self::ticks_locked(inner);
        let ch = if is_virt { &inner.virt } else { &inner.phys };
        if let Some(irq) = &ch.irq {
            irq.set(ch.irq_level(now));
        }
    }

    fn rearm_locked(inner: &mut TimerInner, is_virt: bool) {
        let now = Self::ticks_locked(inner);
        let freq_hz = inner.freq_hz;
        let weak = inner.self_weak.clone();
        let clock = inner.clock.clone();

        let (enabled, cval, level) = {
            let ch = if is_virt {
                &mut inner.virt
            } else {
                &mut inner.phys
            };
            ch.token = None;
            ((ch.ctl & TIMER_CTL_ENABLE) != 0, ch.cval, ch.irq_level(now))
        };

        {
            let ch = if is_virt { &inner.virt } else { &inner.phys };
            if let Some(irq) = &ch.irq {
                irq.set(level);
            }
        }

        if enabled && cval > now {
            let delta_ticks = cval - now;
            let delay_ns = ((u128::from(delta_ticks) * 1_000_000_000u128)
                .div_ceil(u128::from(freq_hz)))
            .min(u128::from(u64::MAX)) as u64;
            let token = clock.schedule_after_ns(delay_ns.max(1), move || {
                if let Some(timer) = weak.upgrade() {
                    timer.poll();
                }
            });
            let ch = if is_virt {
                &mut inner.virt
            } else {
                &mut inner.phys
            };
            ch.token = Some(token);
        }
    }
}
