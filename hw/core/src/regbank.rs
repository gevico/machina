//! Declarative register and bitfield modeling for MMIO peripherals.

use std::collections::HashMap;

/// Width of a hardware register in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum RegWidth {
    U8 = 1,
    U16 = 2,
    U32 = 4,
    U64 = 8,
}

impl RegWidth {
    /// Returns the register width in bytes.
    #[must_use]
    pub const fn bytes(&self) -> u32 {
        *self as u32
    }

    /// Returns a bitmask covering all bits of this register width.
    #[must_use]
    pub const fn mask(&self) -> u64 {
        match self {
            Self::U8 => 0xff,
            Self::U16 => 0xffff,
            Self::U32 => 0xffff_ffff,
            Self::U64 => u64::MAX,
        }
    }

    /// Returns the register width in bits.
    #[must_use]
    pub const fn bits(&self) -> u8 {
        match self {
            Self::U8 => 8,
            Self::U16 => 16,
            Self::U32 => 32,
            Self::U64 => 64,
        }
    }
}

/// Access policy for a register or bitfield.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FieldAccess {
    /// Read only; writes are ignored.
    Ro,
    /// Read and write.
    Rw,
    /// Write only; reads return zero.
    Wo,
    /// Write 1 to clear bits; reads return current bits.
    W1c,
    /// Write 1 to set bits; reads return current bits.
    W1s,
    /// Read clears the field bits; writes are ignored.
    Rc,
    /// Reserved; reads return zero and writes are ignored.
    Reserved,
}

/// Specification of a single bitfield inside a register.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldSpec {
    pub name: &'static str,
    pub lsb: u8,
    pub width: u8,
    pub access: FieldAccess,
    pub reset: u64,
}

impl FieldSpec {
    /// Creates a bitfield specification with a default reset value of zero.
    #[must_use]
    pub const fn new(
        name: &'static str,
        lsb: u8,
        width: u8,
        access: FieldAccess,
    ) -> Self {
        Self {
            name,
            lsb,
            width,
            access,
            reset: 0,
        }
    }

    /// Sets the reset value of this bitfield.
    #[must_use]
    pub const fn with_reset(mut self, val: u64) -> Self {
        self.reset = val;
        self
    }

    /// Returns the unshifted mask of `self.width` bits.
    #[must_use]
    pub const fn mask(&self) -> u64 {
        if self.width == 0 {
            0
        } else if self.width >= 64 {
            u64::MAX
        } else {
            (1u64 << self.width) - 1
        }
    }

    /// Returns the bitfield mask shifted to `self.lsb`.
    #[must_use]
    pub const fn shifted_mask(&self) -> u64 {
        if self.lsb >= 64 {
            0
        } else {
            self.mask() << self.lsb
        }
    }
}

/// Specification of a single memory mapped register.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisterSpec {
    pub name: &'static str,
    pub offset: u64,
    pub width: RegWidth,
    pub allowed_widths: u8,
    pub reset_value: u64,
    pub fields: Vec<FieldSpec>,
    pub raw_access: FieldAccess,
}

impl RegisterSpec {
    /// Creates a register specification allowing only its natural width.
    #[must_use]
    pub const fn new(name: &'static str, offset: u64, width: RegWidth) -> Self {
        Self {
            name,
            offset,
            width,
            allowed_widths: width as u8,
            reset_value: 0,
            fields: Vec::new(),
            raw_access: FieldAccess::Rw,
        }
    }

    /// Sets the base reset value for the register.
    #[must_use]
    pub const fn reset(mut self, val: u64) -> Self {
        self.reset_value = val;
        self
    }

    /// Sets the whole register access mode when no bitfields are declared.
    #[must_use]
    pub const fn access(mut self, mode: FieldAccess) -> Self {
        self.raw_access = mode;
        self
    }

    /// Configures the allowed byte access widths for this register.
    #[must_use]
    pub fn allow_sizes(mut self, sizes: &[u32]) -> Self {
        let mut mask = 0u8;
        for &size in sizes {
            if matches!(size, 1 | 2 | 4 | 8) {
                mask |= size as u8;
            }
        }
        self.allowed_widths = mask;
        self
    }

    /// Appends a bitfield specification to this register.
    #[must_use]
    pub fn field(mut self, field: FieldSpec) -> Self {
        self.fields.push(field);
        self
    }

    /// Computes the combined reset value from register and field defaults.
    #[must_use]
    pub fn computed_reset(&self) -> u64 {
        let mut val = self.reset_value & self.width.mask();
        for field in &self.fields {
            if field.reset != 0 {
                let fmask = field.shifted_mask();
                let fval = (field.reset & field.mask()) << field.lsb;
                val = (val & !fmask) | fval;
            }
        }
        val & self.width.mask()
    }
}

/// Declarative register storage and MMIO access engine for a peripheral.
#[derive(Clone, Debug)]
pub struct RegisterBank {
    device_name: String,
    specs: Vec<RegisterSpec>,
    values: Vec<u64>,
    offset_map: HashMap<u64, usize>,
    diag_count: u64,
}

impl RegisterBank {
    /// Constructs a register bank after validating offsets and bitfields.
    ///
    /// # Panics
    ///
    /// Panics if two registers share an offset, if a bitfield has zero width
    /// or exceeds the register width, or if two bitfields overlap.
    #[must_use]
    pub fn new(
        device_name: impl Into<String>,
        specs: Vec<RegisterSpec>,
    ) -> Self {
        let device_name = device_name.into();
        let mut offset_map = HashMap::with_capacity(specs.len());
        let mut values = Vec::with_capacity(specs.len());

        for (idx, spec) in specs.iter().enumerate() {
            assert!(
                offset_map.insert(spec.offset, idx).is_none(),
                "duplicate register offset {:#x} in {}",
                spec.offset,
                device_name
            );

            let width_bits = u16::from(spec.width.bits());
            let mut used_mask = 0u64;
            for field in &spec.fields {
                assert!(
                    field.width > 0,
                    "zero width field '{}' in register '{}' of {}",
                    field.name,
                    spec.name,
                    device_name
                );
                assert!(
                    u16::from(field.lsb) + u16::from(field.width) <= width_bits,
                    "field '{}' exceeds width of register '{}' in {}",
                    field.name,
                    spec.name,
                    device_name
                );
                let fmask = field.shifted_mask();
                assert!(
                    used_mask & fmask == 0,
                    "overlapping field '{}' in register '{}' of {}",
                    field.name,
                    spec.name,
                    device_name
                );
                used_mask |= fmask;
            }

            values.push(spec.computed_reset());
        }

        Self {
            device_name,
            specs,
            values,
            offset_map,
            diag_count: 0,
        }
    }

    /// Restores every register in the bank to its computed reset value.
    pub fn reset(&mut self) {
        for (slot, spec) in self.values.iter_mut().zip(&self.specs) {
            *slot = spec.computed_reset();
        }
    }

    /// Returns whether a register is mapped at `offset`.
    #[must_use]
    pub fn has_offset(&self, offset: u64) -> bool {
        self.offset_map.contains_key(&offset)
    }

    /// Performs an MMIO read at `offset` with access width `size`.
    pub fn read(&mut self, offset: u64, size: u32) -> Option<u64> {
        let Some(&idx) = self.offset_map.get(&offset) else {
            self.diag_count += 1;
            machina_util::trace::trace_reg_diag(
                &self.device_name,
                offset,
                size,
                0,
                false,
                "unmapped",
            );
            return None;
        };

        let spec = &self.specs[idx];
        if !size_allowed(spec.allowed_widths, size) {
            self.diag_count += 1;
            machina_util::trace::trace_reg_diag(
                &self.device_name,
                offset,
                size,
                0,
                false,
                "invalid_width",
            );
            return None;
        }

        let raw = self.values[idx] & spec.width.mask();
        let out = if spec.fields.is_empty() {
            match spec.raw_access {
                FieldAccess::Wo | FieldAccess::Reserved => 0,
                FieldAccess::Rc => {
                    self.values[idx] = 0;
                    raw
                }
                FieldAccess::Ro
                | FieldAccess::Rw
                | FieldAccess::W1c
                | FieldAccess::W1s => raw,
            }
        } else {
            let mut val = 0u64;
            let mut clear_mask = 0u64;
            for field in &spec.fields {
                let fmask = field.shifted_mask();
                match field.access {
                    FieldAccess::Wo | FieldAccess::Reserved => {}
                    FieldAccess::Rc => {
                        val |= raw & fmask;
                        clear_mask |= fmask;
                    }
                    FieldAccess::Ro
                    | FieldAccess::Rw
                    | FieldAccess::W1c
                    | FieldAccess::W1s => {
                        val |= raw & fmask;
                    }
                }
            }
            if clear_mask != 0 {
                self.values[idx] &= !clear_mask;
            }
            val
        };

        Some(out & size_mask(size) & spec.width.mask())
    }

    /// Performs an MMIO write at `offset` with access width `size`.
    pub fn write(&mut self, offset: u64, size: u32, val: u64) -> Option<u64> {
        let Some(&idx) = self.offset_map.get(&offset) else {
            self.diag_count += 1;
            machina_util::trace::trace_reg_diag(
                &self.device_name,
                offset,
                size,
                val,
                true,
                "unmapped",
            );
            return None;
        };

        let spec = &self.specs[idx];
        if !size_allowed(spec.allowed_widths, size) {
            self.diag_count += 1;
            machina_util::trace::trace_reg_diag(
                &self.device_name,
                offset,
                size,
                val,
                true,
                "invalid_width",
            );
            return None;
        }

        let reg_mask = spec.width.mask();
        let written = val & size_mask(size) & reg_mask;
        let old = self.values[idx] & reg_mask;

        let new_val = if spec.fields.is_empty() {
            match spec.raw_access {
                FieldAccess::Rw | FieldAccess::Wo => written,
                FieldAccess::Ro | FieldAccess::Reserved | FieldAccess::Rc => {
                    old
                }
                FieldAccess::W1c => old & !written,
                FieldAccess::W1s => old | written,
            }
        } else {
            let mut next = old;
            for field in &spec.fields {
                let fmask = field.shifted_mask();
                let fwritten = written & fmask;
                match field.access {
                    FieldAccess::Rw | FieldAccess::Wo => {
                        next = (next & !fmask) | fwritten;
                    }
                    FieldAccess::Ro
                    | FieldAccess::Reserved
                    | FieldAccess::Rc => {}
                    FieldAccess::W1c => {
                        next &= !fwritten;
                    }
                    FieldAccess::W1s => {
                        next |= fwritten;
                    }
                }
            }
            next
        } & reg_mask;

        self.values[idx] = new_val;
        Some(new_val)
    }

    /// Returns the raw stored register value without access side effects.
    #[must_use]
    pub fn raw(&self, offset: u64) -> u64 {
        self.offset_map
            .get(&offset)
            .map_or(0, |&idx| self.values[idx])
    }

    /// Sets the raw stored register value directly, bypassing access policy.
    pub fn set_raw(&mut self, offset: u64, val: u64) {
        if let Some(&idx) = self.offset_map.get(&offset) {
            self.values[idx] = val & self.specs[idx].width.mask();
        }
    }

    /// Reads the named bitfield directly from stored register state.
    #[must_use]
    pub fn field(&self, offset: u64, name: &str) -> u64 {
        let Some(&idx) = self.offset_map.get(&offset) else {
            return 0;
        };
        let Some(field) =
            self.specs[idx].fields.iter().find(|f| f.name == name)
        else {
            return 0;
        };
        (self.values[idx] >> field.lsb) & field.mask()
    }

    /// Updates the named bitfield directly in stored register state.
    pub fn set_field(&mut self, offset: u64, name: &str, val: u64) {
        let Some(&idx) = self.offset_map.get(&offset) else {
            return;
        };
        let Some(field) =
            self.specs[idx].fields.iter().find(|f| f.name == name)
        else {
            return;
        };
        let fmask = field.shifted_mask();
        let fval = (val & field.mask()) << field.lsb;
        self.values[idx] = (self.values[idx] & !fmask) | fval;
    }

    /// Returns the device name associated with this register bank.
    #[must_use]
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Returns the total count of unmapped and invalid width diagnostics.
    #[must_use]
    pub const fn diag_count(&self) -> u64 {
        self.diag_count
    }
}

const fn size_allowed(allowed_widths: u8, size: u32) -> bool {
    matches!(size, 1 | 2 | 4 | 8) && (allowed_widths & (size as u8)) != 0
}

const fn size_mask(size: u32) -> u64 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        4 => 0xffff_ffff,
        8 => u64::MAX,
        _ => 0,
    }
}
