use std::sync::{Arc, Mutex};

use machina_core::device_cell::DeviceRegs;
use machina_core::vtime::VirtualClock;
use machina_hw_core::bus::SysBusDeviceState;
use machina_hw_core::clock::DeviceClock;
use machina_hw_core::irq::InterruptSource;
use machina_hw_core::regbank::{
    FieldAccess, FieldSpec, RegWidth, RegisterBank, RegisterSpec,
};
use machina_hw_timer::{policy, Ptimer, PtimerCallback};
use machina_memory::region::MmioOps;

pub const CR: u64 = 0x00;
pub const TORR: u64 = 0x04;
pub const CCVR: u64 = 0x08;
pub const CRR: u64 = 0x0c;
pub const STAT: u64 = 0x10;
pub const EOI: u64 = 0x14;
pub const PROT_LEVEL: u64 = 0x1c;
pub const COMP_PARAM_5: u64 = 0xe4;
pub const COMP_PARAM_4: u64 = 0xe8;
pub const COMP_PARAM_3: u64 = 0xec;
pub const COMP_PARAM_2: u64 = 0xf0;
pub const COMP_PARAM_1: u64 = 0xf4;
pub const COMP_VERSION: u64 = 0xf8;
pub const COMP_TYPE: u64 = 0xfc;
pub const MMIO_SIZE: u64 = 0x100;

pub const CR_RPL_MASK: u32 = 0x7;
pub const CR_RPL_SHIFT: u32 = 2;
pub const CR_RMOD: u32 = 1 << 1;
pub const CR_WDT_EN: u32 = 1 << 0;
pub const TORR_TOP_MASK: u32 = 0xf;
pub const STAT_INT: u32 = 1 << 0;
pub const CRR_RESTART: u32 = 0x76;

pub const DEFAULT_FREQ: u32 = 32_768;
pub const RPL_16_CYCLES: u32 = 0x3;
pub const CNT_WIDTH_SHIFT: u32 = 24;
pub const DFLT_TOP_INIT_SHIFT: u32 = 20;
pub const DFLT_TOP_SHIFT: u32 = 16;
pub const DFLT_RPL_SHIFT: u32 = 10;
pub const APB_DATA_WIDTH_SHIFT: u32 = 8;
pub const USE_FIX_TOP: u32 = 1 << 6;
pub const COMP_PARAM_1_VAL: u32 = (32 << CNT_WIDTH_SHIFT)
    | (RPL_16_CYCLES << DFLT_RPL_SHIFT)
    | (2 << APB_DATA_WIDTH_SHIFT)
    | USE_FIX_TOP;
pub const COMP_TYPE_VAL: u32 = 0x4457_0120;
pub const COMP_VERSION_VAL: u32 = 0x3131_302a;

struct K230WdtRegs {
    bank: RegisterBank,
    timeout_value: u32,
    interrupt_pending: bool,
    enabled: bool,
}

impl K230WdtRegs {
    fn new(name: &str) -> Self {
        let specs =
            vec![
                RegisterSpec::new("CR", CR, RegWidth::U32)
                    .field(FieldSpec::new("WDT_EN", 0, 1, FieldAccess::Rw))
                    .field(FieldSpec::new("RMOD", 1, 1, FieldAccess::Rw))
                    .field(FieldSpec::new("RPL", 2, 3, FieldAccess::Rw)),
                RegisterSpec::new("TORR", TORR, RegWidth::U32)
                    .field(FieldSpec::new("TOP", 0, 4, FieldAccess::Rw)),
                RegisterSpec::new("CCVR", CCVR, RegWidth::U32)
                    .reset(u64::from(u32::MAX))
                    .access(FieldAccess::Ro),
                RegisterSpec::new("CRR", CRR, RegWidth::U32)
                    .field(FieldSpec::new("RESTART", 0, 8, FieldAccess::Wo)),
                RegisterSpec::new("STAT", STAT, RegWidth::U32)
                    .field(FieldSpec::new("INT", 0, 1, FieldAccess::Ro)),
                RegisterSpec::new("EOI", EOI, RegWidth::U32)
                    .access(FieldAccess::Rc),
                RegisterSpec::new("PROT_LEVEL", PROT_LEVEL, RegWidth::U32)
                    .field(
                        FieldSpec::new("LEVEL", 0, 3, FieldAccess::Rw)
                            .with_reset(0x2),
                    ),
                RegisterSpec::new("COMP_PARAM_5", COMP_PARAM_5, RegWidth::U32)
                    .access(FieldAccess::Ro),
                RegisterSpec::new("COMP_PARAM_4", COMP_PARAM_4, RegWidth::U32)
                    .access(FieldAccess::Ro),
                RegisterSpec::new("COMP_PARAM_3", COMP_PARAM_3, RegWidth::U32)
                    .access(FieldAccess::Ro),
                RegisterSpec::new("COMP_PARAM_2", COMP_PARAM_2, RegWidth::U32)
                    .reset(u64::from(u32::MAX))
                    .access(FieldAccess::Ro),
                RegisterSpec::new("COMP_PARAM_1", COMP_PARAM_1, RegWidth::U32)
                    .reset(u64::from(COMP_PARAM_1_VAL))
                    .access(FieldAccess::Ro),
                RegisterSpec::new("COMP_VERSION", COMP_VERSION, RegWidth::U32)
                    .reset(u64::from(COMP_VERSION_VAL))
                    .access(FieldAccess::Ro),
                RegisterSpec::new("COMP_TYPE", COMP_TYPE, RegWidth::U32)
                    .reset(u64::from(COMP_TYPE_VAL))
                    .access(FieldAccess::Ro),
            ];
        Self {
            bank: RegisterBank::new(name, specs),
            timeout_value: 0,
            interrupt_pending: false,
            enabled: false,
        }
    }

    fn reset(&mut self) {
        self.bank.reset();
        self.timeout_value = 0;
        self.interrupt_pending = false;
        self.enabled = false;
    }
}

#[derive(machina_hw_core::SysBusDevice)]
#[mom(state = state, lock = "parking_lot", irq = "manual", before_unrealize = [lower_irq, stop_timer])]
pub struct K230Wdt {
    state: parking_lot::Mutex<SysBusDeviceState>,
    regs: DeviceRegs<K230WdtRegs>,
    irq: parking_lot::Mutex<Option<InterruptSource>>,
    timer: Arc<Ptimer>,
}

impl K230Wdt {
    pub fn new() -> Arc<Self> {
        Self::new_named("k230-wdt")
    }

    pub fn new_named(local_id: &str) -> Arc<Self> {
        Arc::new_cyclic(|weak: &std::sync::Weak<Self>| {
            let weak = weak.clone();
            let callback: PtimerCallback = Arc::new(move || {
                if let Some(wdt) = weak.upgrade() {
                    wdt.handle_timeout(false);
                }
            });
            Self {
                state: parking_lot::Mutex::new(SysBusDeviceState::new(
                    local_id,
                )),
                regs: DeviceRegs::new(K230WdtRegs::new(local_id)),
                irq: parking_lot::Mutex::new(None),
                timer: Ptimer::new(
                    Some(callback),
                    policy::NO_IMMEDIATE_TRIGGER
                        | policy::NO_IMMEDIATE_RELOAD
                        | policy::NO_COUNTER_ROUND_DOWN,
                ),
            }
        })
    }

    pub fn reset_runtime(&self) {
        self.regs.lock().reset();
        self.stop_timer();
        self.lower_irq();
    }

    pub fn connect_irq(&self, irq: InterruptSource) {
        *self.irq.lock() = Some(irq);
    }

    /// Attach a [`VirtualClock`] so watchdog expirations are scheduled on its
    /// discrete event queue under this device's local identifier.
    pub fn attach_virtual_clock(&self, clock: Arc<VirtualClock>) {
        let tag = self.object_info().local_id;
        self.timer.attach_virtual_clock(clock, tag);
    }

    /// Detach any attached [`VirtualClock`] and cancel pending expirations.
    pub fn detach_virtual_clock(&self) {
        self.timer.detach_virtual_clock();
    }

    /// Return the attached [`VirtualClock`], if any.
    #[must_use]
    pub fn virtual_clock(&self) -> Option<Arc<VirtualClock>> {
        self.timer.virtual_clock()
    }

    /// Attach a [`DeviceClock`] so frequency scaling and clock gating control
    /// the underlying watchdog countdown timer.
    pub fn attach_device_clock(&self, clock: Arc<Mutex<DeviceClock>>) {
        self.timer.attach_device_clock(clock);
    }

    /// Detach any attached [`DeviceClock`].
    pub fn detach_device_clock(&self) {
        self.timer.detach_device_clock();
    }

    /// Return the attached [`DeviceClock`], if any.
    #[must_use]
    pub fn device_clock(&self) -> Option<Arc<Mutex<DeviceClock>>> {
        self.timer.device_clock()
    }

    pub fn read(&self, offset: u64, size: u32) -> u64 {
        let mut regs = self.regs.lock();
        let Some(value) = regs.bank.read(offset, size) else {
            return 0;
        };
        if offset == CCVR && regs.enabled {
            return u64::from(self.timer.get_count() as u32);
        }
        value
    }

    pub fn write(&self, offset: u64, size: u32, val: u64) {
        let new_val = {
            let mut regs = self.regs.lock();
            let Some(new_val) = regs.bank.write(offset, size, val) else {
                return;
            };
            match offset {
                CR => {
                    regs.enabled = regs.bank.field(CR, "WDT_EN") != 0;
                }
                TORR => {
                    let top = regs.bank.field(TORR, "TOP") as u32;
                    regs.timeout_value = calculate_timeout(top);
                    let timeout = regs.timeout_value;
                    regs.bank.set_raw(CCVR, u64::from(timeout));
                }
                CRR if new_val == u64::from(CRR_RESTART) => {
                    let timeout = regs.timeout_value;
                    regs.bank.set_raw(CCVR, u64::from(timeout));
                }
                _ => {}
            }
            new_val
        };

        match offset {
            CR | TORR => self.update_timer(),
            CRR if new_val == u64::from(CRR_RESTART) => {
                self.clear_interrupt();
                self.update_timer();
            }
            EOI => self.clear_interrupt(),
            _ => {}
        }
    }

    pub fn trigger_timeout(&self) {
        self.handle_timeout(true);
    }

    pub fn step_timer(&self, ticks: u64) -> u64 {
        self.timer.step(ticks)
    }

    fn handle_timeout(&self, reload_timer: bool) {
        let mut raise = false;
        let timeout = {
            let mut regs = self.regs.lock();
            if !regs.enabled {
                return;
            }
            if regs.bank.field(CR, "RMOD") != 0 {
                regs.bank.set_field(STAT, "INT", 1);
                regs.interrupt_pending = true;
                raise = true;
            }
            let timeout = regs.timeout_value;
            regs.bank.set_raw(CCVR, u64::from(timeout));
            timeout
        };

        if reload_timer || self.timer.get_limit() != u64::from(timeout) {
            self.update_timer();
        }
        if raise {
            self.raise_irq();
        }
    }

    fn update_timer(&self) {
        let (enabled, timeout_value, current_count) = {
            let regs = self.regs.lock();
            (regs.enabled, regs.timeout_value, regs.bank.raw(CCVR) as u32)
        };

        self.timer.begin();
        self.timer.stop();
        if enabled && timeout_value > 0 {
            if self.timer.device_clock().is_none() {
                self.timer.set_freq(DEFAULT_FREQ);
            }
            self.timer.set_limit(u64::from(current_count), true);
            self.timer.run(false);
        }
        self.timer.commit();
    }

    fn stop_timer(&self) {
        self.timer.begin();
        self.timer.stop();
        self.timer.commit();
    }

    fn clear_interrupt(&self) {
        {
            let mut regs = self.regs.lock();
            regs.bank.set_field(STAT, "INT", 0);
            regs.interrupt_pending = false;
        }
        self.lower_irq();
    }

    fn raise_irq(&self) {
        if let Some(ref irq) = *self.irq.lock() {
            irq.raise();
        }
    }

    fn lower_irq(&self) {
        if let Some(ref irq) = *self.irq.lock() {
            irq.lower();
        }
    }
}

fn calculate_timeout(top_value: u32) -> u32 {
    if top_value <= 15 {
        1 << (16 + top_value)
    } else {
        1 << 31
    }
}

pub struct K230WdtMmio(pub Arc<K230Wdt>);

impl MmioOps for K230WdtMmio {
    fn read(&self, offset: u64, size: u32) -> u64 {
        self.0.read(offset, size)
    }

    fn write(&self, offset: u64, size: u32, val: u64) {
        self.0.write(offset, size, val);
    }
}
