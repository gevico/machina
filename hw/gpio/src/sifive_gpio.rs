use std::sync::Arc;

use machina_core::device_cell::DeviceRegs;
use machina_hw_core::bus::SysBusDeviceState;
use machina_hw_core::irq::InterruptSource;
use machina_hw_core::regbank::{
    FieldAccess, RegWidth, RegisterBank, RegisterSpec,
};
use machina_memory::region::MmioOps;

const SIFIVE_GPIO_PINS: usize = 32;

// Register offsets
const REG_VALUE: u64 = 0x000;
const REG_INPUT_EN: u64 = 0x004;
const REG_OUTPUT_EN: u64 = 0x008;
const REG_PORT: u64 = 0x00C;
const REG_PUE: u64 = 0x010;
const REG_DS: u64 = 0x014;
const REG_RISE_IE: u64 = 0x018;
const REG_RISE_IP: u64 = 0x01C;
const REG_FALL_IE: u64 = 0x020;
const REG_FALL_IP: u64 = 0x024;
const REG_HIGH_IE: u64 = 0x028;
const REG_HIGH_IP: u64 = 0x02C;
const REG_LOW_IE: u64 = 0x030;
const REG_LOW_IP: u64 = 0x034;
const REG_IOF_EN: u64 = 0x038;
const REG_IOF_SEL: u64 = 0x03C;
const REG_OUT_XOR: u64 = 0x040;

fn access_mask(size: u32) -> u64 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        4 => 0xffff_ffff,
        _ => u64::MAX,
    }
}

fn read_unaligned(
    mmio: &SiFiveGpioMmio,
    offset: u64,
    size: u32,
) -> Option<u64> {
    if !needs_unaligned_split(offset, size) {
        return None;
    }

    let mut value = 0u64;
    let mut done = 0u32;
    while done < size {
        let cur = offset + u64::from(done);
        let chunk = aligned_chunk_size(cur, size - done);
        value |= (mmio.read(cur, chunk) & access_mask(chunk)) << (done * 8);
        done += chunk;
    }
    Some(value)
}

fn write_unaligned(
    mmio: &SiFiveGpioMmio,
    offset: u64,
    size: u32,
    val: u64,
) -> bool {
    if !needs_unaligned_split(offset, size) {
        return false;
    }

    let mut done = 0u32;
    while done < size {
        let cur = offset + u64::from(done);
        let chunk = aligned_chunk_size(cur, size - done);
        let chunk_value = (val >> (done * 8)) & access_mask(chunk);
        mmio.write(cur, chunk, chunk_value);
        done += chunk;
    }
    true
}

fn needs_unaligned_split(offset: u64, size: u32) -> bool {
    matches!(size, 2 | 4 | 8) && !offset.is_multiple_of(u64::from(size))
}

fn aligned_chunk_size(offset: u64, remaining: u32) -> u32 {
    for size in [8u32, 4, 2, 1] {
        if remaining >= size && offset.is_multiple_of(u64::from(size)) {
            return size;
        }
    }
    1
}

struct SiFiveGpioRegs {
    bank: RegisterBank,
    // External input
    input_mask: u32,
    ext_input: u32,
}

impl SiFiveGpioRegs {
    fn new(name: &str) -> Self {
        let reg = |reg_name, offset, access| {
            RegisterSpec::new(reg_name, offset, RegWidth::U32)
                .access(access)
                .allow_sizes(&[1, 2, 4])
        };
        let specs = vec![
            reg("VALUE", REG_VALUE, FieldAccess::Ro),
            reg("INPUT_EN", REG_INPUT_EN, FieldAccess::Rw),
            reg("OUTPUT_EN", REG_OUTPUT_EN, FieldAccess::Rw),
            reg("PORT", REG_PORT, FieldAccess::Rw),
            reg("PUE", REG_PUE, FieldAccess::Rw),
            reg("DS", REG_DS, FieldAccess::Rw),
            reg("RISE_IE", REG_RISE_IE, FieldAccess::Rw),
            reg("RISE_IP", REG_RISE_IP, FieldAccess::W1c),
            reg("FALL_IE", REG_FALL_IE, FieldAccess::Rw),
            reg("FALL_IP", REG_FALL_IP, FieldAccess::W1c),
            reg("HIGH_IE", REG_HIGH_IE, FieldAccess::Rw),
            reg("HIGH_IP", REG_HIGH_IP, FieldAccess::W1c),
            reg("LOW_IE", REG_LOW_IE, FieldAccess::Rw),
            reg("LOW_IP", REG_LOW_IP, FieldAccess::W1c),
            reg("IOF_EN", REG_IOF_EN, FieldAccess::Rw),
            reg("IOF_SEL", REG_IOF_SEL, FieldAccess::Rw),
            reg("OUT_XOR", REG_OUT_XOR, FieldAccess::Rw),
        ];
        Self {
            bank: RegisterBank::new(name, specs),
            input_mask: 0,
            ext_input: 0,
        }
    }

    fn reset(&mut self) {
        self.bank.reset();
        self.input_mask = 0;
        self.ext_input = 0;
    }

    fn extract_bit(val: u32, i: usize) -> bool {
        ((val >> i) & 1) != 0
    }

    fn deposit_bit(val: u32, i: usize, bit: bool) -> u32 {
        if bit {
            val | (1 << i)
        } else {
            val & !(1 << i)
        }
    }

    fn update(&mut self) {
        let mut value = self.bank.raw(REG_VALUE) as u32;
        let input_en_reg = self.bank.raw(REG_INPUT_EN) as u32;
        let output_en_reg = self.bank.raw(REG_OUTPUT_EN) as u32;
        let port_reg = self.bank.raw(REG_PORT) as u32;
        let pue_reg = self.bank.raw(REG_PUE) as u32;
        let out_xor_reg = self.bank.raw(REG_OUT_XOR) as u32;
        let mut high_ip_reg = self.bank.raw(REG_HIGH_IP) as u32;
        let mut low_ip_reg = self.bank.raw(REG_LOW_IP) as u32;
        let mut rise_ip_reg = self.bank.raw(REG_RISE_IP) as u32;
        let mut fall_ip_reg = self.bank.raw(REG_FALL_IP) as u32;

        for i in 0..SIFIVE_GPIO_PINS {
            let prev_ival = Self::extract_bit(value, i);
            let input = Self::extract_bit(self.ext_input, i);
            let in_mask = Self::extract_bit(self.input_mask, i);
            let port = Self::extract_bit(port_reg, i);
            let out_xor = Self::extract_bit(out_xor_reg, i);
            let pull = Self::extract_bit(pue_reg, i);
            let output_en = Self::extract_bit(output_en_reg, i);
            let input_en = Self::extract_bit(input_en_reg, i);

            let oval = output_en && (port ^ out_xor);
            let actual_value = if in_mask {
                input
            } else if output_en {
                oval
            } else {
                pull
            };

            let ival = input_en && actual_value;

            // Edge and level interrupts
            let high_ip = Self::extract_bit(high_ip_reg, i) || ival;
            high_ip_reg = Self::deposit_bit(high_ip_reg, i, high_ip);

            let low_ip = Self::extract_bit(low_ip_reg, i) || !ival;
            low_ip_reg = Self::deposit_bit(low_ip_reg, i, low_ip);

            let rise_ip =
                Self::extract_bit(rise_ip_reg, i) || (ival && !prev_ival);
            rise_ip_reg = Self::deposit_bit(rise_ip_reg, i, rise_ip);

            let fall_ip =
                Self::extract_bit(fall_ip_reg, i) || (!ival && prev_ival);
            fall_ip_reg = Self::deposit_bit(fall_ip_reg, i, fall_ip);

            value = Self::deposit_bit(value, i, ival);
        }

        self.bank.set_raw(REG_VALUE, u64::from(value));
        self.bank.set_raw(REG_HIGH_IP, u64::from(high_ip_reg));
        self.bank.set_raw(REG_LOW_IP, u64::from(low_ip_reg));
        self.bank.set_raw(REG_RISE_IP, u64::from(rise_ip_reg));
        self.bank.set_raw(REG_FALL_IP, u64::from(fall_ip_reg));
    }

    fn irq_pending(&self, i: usize) -> bool {
        let pin = 1u32 << i;
        let mut pending = (self.bank.raw(REG_HIGH_IP) as u32)
            & (self.bank.raw(REG_HIGH_IE) as u32);
        pending |= (self.bank.raw(REG_LOW_IP) as u32)
            & (self.bank.raw(REG_LOW_IE) as u32);
        pending |= (self.bank.raw(REG_RISE_IP) as u32)
            & (self.bank.raw(REG_RISE_IE) as u32);
        pending |= (self.bank.raw(REG_FALL_IP) as u32)
            & (self.bank.raw(REG_FALL_IE) as u32);
        (pending & pin) != 0
    }
}

#[derive(machina_hw_core::SysBusDevice)]
#[mom(state = state, lock = "parking_lot", before_unrealize = lower_outputs)]
pub struct SiFiveGpio {
    state: parking_lot::Mutex<SysBusDeviceState>,
    regs: DeviceRegs<SiFiveGpioRegs>,
    outputs: parking_lot::Mutex<[Option<InterruptSource>; SIFIVE_GPIO_PINS]>,
}

impl SiFiveGpio {
    #[must_use]
    pub fn new() -> Self {
        Self::new_named("sifive_gpio")
    }

    #[must_use]
    pub fn new_named(local_id: &str) -> Self {
        Self {
            state: parking_lot::Mutex::new(SysBusDeviceState::new(local_id)),
            regs: DeviceRegs::new(SiFiveGpioRegs::new(local_id)),
            outputs: parking_lot::Mutex::new(
                [const { None }; SIFIVE_GPIO_PINS],
            ),
        }
    }

    pub fn connect_output(&self, pin: usize, irq: InterruptSource) {
        self.outputs.lock()[pin] = Some(irq);
    }

    pub fn reset_runtime(&self) {
        self.regs.borrow().reset();
        self.lower_outputs();
    }

    fn lower_outputs(&self) {
        for l in self.outputs.lock().iter().flatten() {
            l.lower();
        }
    }

    fn update_irqs(&self) {
        let regs = self.regs.borrow();
        for (i, line) in self.outputs.lock().iter().enumerate() {
            if let Some(ref l) = line {
                l.set(regs.irq_pending(i));
            }
        }
    }

    /// Set GPIO input pin from external source.
    pub fn set_input(&self, pin: usize, level: bool) {
        let mut regs = self.regs.borrow();
        regs.input_mask =
            SiFiveGpioRegs::deposit_bit(regs.input_mask, pin, true);
        regs.ext_input =
            SiFiveGpioRegs::deposit_bit(regs.ext_input, pin, level);
        regs.update();
        drop(regs);
        self.update_irqs();
    }
}

impl Default for SiFiveGpio {
    fn default() -> Self {
        Self::new()
    }
}

pub struct SiFiveGpioMmio(pub Arc<SiFiveGpio>);

impl MmioOps for SiFiveGpioMmio {
    fn read(&self, offset: u64, size: u32) -> u64 {
        if let Some(value) = read_unaligned(self, offset, size) {
            return value;
        }

        if size == 8 {
            let lo = self.read(offset, 4);
            let hi = self.read(offset.wrapping_add(4), 4);
            return lo | (hi << 32);
        }

        let mut regs = self.0.regs.borrow();
        regs.bank.read(offset, size).unwrap_or(0)
    }

    fn write(&self, offset: u64, size: u32, val: u64) {
        if write_unaligned(self, offset, size, val) {
            return;
        }

        if size == 8 {
            self.write(offset, 4, val);
            self.write(offset.wrapping_add(4), 4, val >> 32);
            return;
        }

        if offset == REG_VALUE {
            return;
        }

        let mut regs = self.0.regs.borrow();
        if regs.bank.write(offset, size, val).is_none() {
            return;
        }
        regs.update();
        drop(regs);
        self.0.update_irqs();
    }
}
