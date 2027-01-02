//! Centralized regression tests for RegisterBank and refactored peripherals.

use std::sync::{Arc, Mutex};

use machina_hw_core::irq::{InterruptSource, IrqSink};
use machina_hw_core::regbank::{
    FieldAccess, FieldSpec, RegWidth, RegisterBank, RegisterSpec,
};
use machina_hw_gpio::sifive_gpio::{SiFiveGpio, SiFiveGpioMmio};
use machina_hw_watchdog::k230::{
    K230Wdt, K230WdtMmio, CCVR, COMP_PARAM_1, COMP_PARAM_1_VAL, COMP_TYPE,
    COMP_TYPE_VAL, COMP_VERSION, COMP_VERSION_VAL, CR, CRR, CRR_RESTART,
    CR_RMOD, CR_WDT_EN, EOI, PROT_LEVEL, STAT, STAT_INT, TORR, TORR_TOP_MASK,
};
use machina_memory::region::MmioOps;
use machina_util::trace;

use crate::observability::TraceTestGuard;

struct LevelSink {
    level: Mutex<bool>,
}

impl LevelSink {
    fn new() -> Self {
        Self {
            level: Mutex::new(false),
        }
    }

    fn level(&self) -> bool {
        *self.level.lock().unwrap()
    }
}

impl IrqSink for LevelSink {
    fn set_irq(&self, _irq: u32, level: bool) {
        *self.level.lock().unwrap() = level;
    }
}

#[test]
fn regbank_width_helpers() {
    assert_eq!(RegWidth::U8.bytes(), 1);
    assert_eq!(RegWidth::U8.bits(), 8);
    assert_eq!(RegWidth::U8.mask(), 0xff);

    assert_eq!(RegWidth::U16.bytes(), 2);
    assert_eq!(RegWidth::U16.bits(), 16);
    assert_eq!(RegWidth::U16.mask(), 0xffff);

    assert_eq!(RegWidth::U32.bytes(), 4);
    assert_eq!(RegWidth::U32.bits(), 32);
    assert_eq!(RegWidth::U32.mask(), 0xffff_ffff);

    assert_eq!(RegWidth::U64.bytes(), 8);
    assert_eq!(RegWidth::U64.bits(), 64);
    assert_eq!(RegWidth::U64.mask(), u64::MAX);
}

#[test]
fn regbank_all_field_access_modes_and_reset() {
    // Pack every FieldAccess mode into one 32 bit register:
    //   [3:0]   RW       reset 0x5
    //   [7:4]   RO       reset 0xa
    //   [11:8]  WO       reset 0x3
    //   [15:12] W1C      reset 0xf
    //   [19:16] W1S      reset 0x1
    //   [23:20] RC       reset 0x9
    //   [31:24] RESERVED reset 0xcc
    let specs = vec![RegisterSpec::new("MIXED", 0x00, RegWidth::U32)
        .field(FieldSpec::new("RW", 0, 4, FieldAccess::Rw).with_reset(0x5))
        .field(FieldSpec::new("RO", 4, 4, FieldAccess::Ro).with_reset(0xa))
        .field(FieldSpec::new("WO", 8, 4, FieldAccess::Wo).with_reset(0x3))
        .field(FieldSpec::new("W1C", 12, 4, FieldAccess::W1c).with_reset(0xf))
        .field(FieldSpec::new("W1S", 16, 4, FieldAccess::W1s).with_reset(0x1))
        .field(FieldSpec::new("RC", 20, 4, FieldAccess::Rc).with_reset(0x9))
        .field(
            FieldSpec::new("RSVD", 24, 8, FieldAccess::Reserved)
                .with_reset(0xcc),
        )];

    let mut bank = RegisterBank::new("mixed_dev", specs);
    assert_eq!(bank.device_name(), "mixed_dev");
    assert!(bank.has_offset(0x00));
    assert!(!bank.has_offset(0x04));

    // Check raw reset state before any side effect from reading RC.
    assert_eq!(bank.field(0x00, "RW"), 0x5);
    assert_eq!(bank.field(0x00, "RO"), 0xa);
    assert_eq!(bank.field(0x00, "WO"), 0x3);
    assert_eq!(bank.field(0x00, "W1C"), 0xf);
    assert_eq!(bank.field(0x00, "W1S"), 0x1);
    assert_eq!(bank.field(0x00, "RC"), 0x9);
    assert_eq!(bank.field(0x00, "RSVD"), 0xcc);

    // First read observes RC=0x9, masks WO and RESERVED to zero, and clears RC.
    let first_read = bank.read(0x00, 4).unwrap();
    let expected_first =
        0x5 | (0xa << 4) | (0xf << 12) | (0x1 << 16) | (0x9 << 20);
    assert_eq!(first_read, expected_first);
    assert_eq!(bank.field(0x00, "RC"), 0);

    // Second read observes RC already cleared.
    let second_read = bank.read(0x00, 4).unwrap();
    assert_eq!(second_read, expected_first & !(0xf << 20));

    // Re seed RC directly via set_field to verify writes ignore RC, RO, RSVD.
    bank.set_field(0x00, "RC", 0x7);

    // Write every bitfield simultaneously:
    //   RW   = 0xc
    //   RO   = 0x0 (ignored, stays 0xa)
    //   WO   = 0xe (stored, reads back as 0)
    //   W1C  = 0x5 (clears bits 0 and 2 of 0xf -> 0xa)
    //   W1S  = 0x6 (sets bits 1 and 2 on 0x1 -> 0x7)
    //   RC   = 0xf (ignored, stays 0x7)
    //   RSVD = 0xff (ignored, stays 0xcc raw)
    let write_val = 0xc
        | (0xe << 8)
        | (0x5 << 12)
        | (0x6 << 16)
        | (0xf << 20)
        | (0xff << 24);
    let after_write = bank.write(0x00, 4, write_val).unwrap();
    assert_eq!(bank.field(0x00, "RW"), 0xc);
    assert_eq!(bank.field(0x00, "RO"), 0xa);
    assert_eq!(bank.field(0x00, "WO"), 0xe);
    assert_eq!(bank.field(0x00, "W1C"), 0xa);
    assert_eq!(bank.field(0x00, "W1S"), 0x7);
    assert_eq!(bank.field(0x00, "RC"), 0x7);
    assert_eq!(bank.field(0x00, "RSVD"), 0xcc);
    assert_eq!(after_write, bank.raw(0x00));

    // Read hides WO and RSVD, returns RC=0x7, then clears RC.
    let read_after = bank.read(0x00, 4).unwrap();
    assert_eq!(
        read_after,
        0xc | (0xa << 4) | (0xa << 12) | (0x7 << 16) | (0x7 << 20)
    );
    assert_eq!(bank.field(0x00, "RC"), 0);

    // Reset restores every field to its computed reset value.
    bank.reset();
    assert_eq!(bank.field(0x00, "RW"), 0x5);
    assert_eq!(bank.field(0x00, "RO"), 0xa);
    assert_eq!(bank.field(0x00, "WO"), 0x3);
    assert_eq!(bank.field(0x00, "W1C"), 0xf);
    assert_eq!(bank.field(0x00, "W1S"), 0x1);
    assert_eq!(bank.field(0x00, "RC"), 0x9);
    assert_eq!(bank.field(0x00, "RSVD"), 0xcc);
}

#[test]
fn regbank_whole_register_access_policies_and_widths() {
    let specs = vec![
        RegisterSpec::new("RW8", 0x00, RegWidth::U8)
            .reset(0x12)
            .access(FieldAccess::Rw),
        RegisterSpec::new("RO16", 0x04, RegWidth::U16)
            .reset(0xabcd)
            .access(FieldAccess::Ro),
        RegisterSpec::new("WO32", 0x08, RegWidth::U32)
            .reset(0x1111_2222)
            .access(FieldAccess::Wo),
        RegisterSpec::new("W1C32", 0x0c, RegWidth::U32)
            .reset(0x00ff_00ff)
            .access(FieldAccess::W1c),
        RegisterSpec::new("W1S32", 0x10, RegWidth::U32)
            .reset(0x0000_0001)
            .access(FieldAccess::W1s),
        RegisterSpec::new("RC32", 0x14, RegWidth::U32)
            .reset(0xdead_beef)
            .access(FieldAccess::Rc),
        RegisterSpec::new("RSVD64", 0x18, RegWidth::U64)
            .reset(0x1122_3344_5566_7788)
            .access(FieldAccess::Reserved),
        RegisterSpec::new("FLEX32", 0x20, RegWidth::U32)
            .reset(0xaabb_ccdd)
            .access(FieldAccess::Rw)
            .allow_sizes(&[1, 2, 4]),
    ];

    let mut bank = RegisterBank::new("whole_dev", specs);

    // U8 RW truncates high bits.
    assert_eq!(bank.read(0x00, 1), Some(0x12));
    assert_eq!(bank.write(0x00, 1, 0x1ff), Some(0xff));
    assert_eq!(bank.read(0x00, 1), Some(0xff));

    // U16 RO ignores writes.
    assert_eq!(bank.write(0x04, 2, 0x0000), Some(0xabcd));
    assert_eq!(bank.read(0x04, 2), Some(0xabcd));

    // U32 WO stores value in raw state while reads return zero.
    assert_eq!(bank.read(0x08, 4), Some(0));
    assert_eq!(bank.write(0x08, 4, 0x5566_7788), Some(0x5566_7788));
    assert_eq!(bank.raw(0x08), 0x5566_7788);
    assert_eq!(bank.read(0x08, 4), Some(0));

    // U32 W1C clears written 1 bits.
    assert_eq!(bank.write(0x0c, 4, 0x000f_00f0), Some(0x00f0_000f));
    assert_eq!(bank.read(0x0c, 4), Some(0x00f0_000f));

    // U32 W1S sets written 1 bits without clearing existing ones.
    assert_eq!(bank.write(0x10, 4, 0x0000_0008), Some(0x0000_0009));
    assert_eq!(bank.read(0x10, 4), Some(0x0000_0009));

    // U32 RC returns stored bits then clears to zero; writes are ignored.
    assert_eq!(bank.write(0x14, 4, 0x1234_5678), Some(0xdead_beef));
    assert_eq!(bank.read(0x14, 4), Some(0xdead_beef));
    assert_eq!(bank.read(0x14, 4), Some(0));

    // U64 Reserved reads zero and ignores writes.
    assert_eq!(bank.read(0x18, 8), Some(0));
    assert_eq!(bank.write(0x18, 8, u64::MAX), Some(0x1122_3344_5566_7788));

    // FLEX32 allows 1, 2, and 4 byte accesses and rejects 8 byte accesses.
    assert_eq!(bank.read(0x20, 1), Some(0xdd));
    assert_eq!(bank.read(0x20, 2), Some(0xccdd));
    assert_eq!(bank.read(0x20, 4), Some(0xaabb_ccdd));
    assert_eq!(bank.read(0x20, 8), None);
    assert_eq!(bank.diag_count(), 1);

    bank.set_raw(0x20, 0x0102_0304);
    assert_eq!(bank.raw(0x20), 0x0102_0304);
    bank.reset();
    assert_eq!(bank.raw(0x20), 0xaabb_ccdd);
}

#[test]
fn regbank_diagnostics_log_unmapped_and_invalid_width() {
    let _guard = TraceTestGuard::new(128);
    let specs = vec![RegisterSpec::new("CTRL", 0x00, RegWidth::U32)];
    let mut bank = RegisterBank::new("diag_unit", specs);

    assert_eq!(bank.diag_count(), 0);
    assert_eq!(bank.read(0x10, 4), None);
    assert_eq!(bank.write(0x14, 4, 0x42), None);
    assert_eq!(bank.read(0x00, 2), None);
    assert_eq!(bank.write(0x00, 8, 0x99), None);
    assert_eq!(bank.diag_count(), 4);

    let events: Vec<String> = trace::recent_events(64)
        .into_iter()
        .filter(|e| e.contains("dev=diag_unit"))
        .collect();
    assert_eq!(events.len(), 4, "events={events:?}");
    assert!(events[0].contains("REG_DIAG R dev=diag_unit"));
    assert!(events[0].contains("off=0x10"));
    assert!(events[0].contains("reason=unmapped"));

    assert!(events[1].contains("REG_DIAG W dev=diag_unit"));
    assert!(events[1].contains("off=0x14"));
    assert!(events[1].contains("val=0x0000000000000042"));
    assert!(events[1].contains("reason=unmapped"));

    assert!(events[2].contains("REG_DIAG R dev=diag_unit"));
    assert!(events[2].contains("off=0x0"));
    assert!(events[2].contains("size=2"));
    assert!(events[2].contains("reason=invalid_width"));

    assert!(events[3].contains("REG_DIAG W dev=diag_unit"));
    assert!(events[3].contains("size=8"));
    assert!(events[3].contains("reason=invalid_width"));
}

#[test]
#[should_panic(expected = "duplicate register offset")]
fn regbank_rejects_duplicate_offset() {
    let _ = RegisterBank::new(
        "dup",
        vec![
            RegisterSpec::new("A", 0x04, RegWidth::U32),
            RegisterSpec::new("B", 0x04, RegWidth::U32),
        ],
    );
}

#[test]
#[should_panic(expected = "zero width field")]
fn regbank_rejects_zero_width_field() {
    let _ = RegisterBank::new(
        "zero_w",
        vec![RegisterSpec::new("A", 0x00, RegWidth::U32)
            .field(FieldSpec::new("BAD", 0, 0, FieldAccess::Rw))],
    );
}

#[test]
#[should_panic(expected = "exceeds width")]
fn regbank_rejects_field_exceeding_width() {
    let _ = RegisterBank::new(
        "overflow",
        vec![RegisterSpec::new("A", 0x00, RegWidth::U16)
            .field(FieldSpec::new("WIDE", 12, 8, FieldAccess::Rw))],
    );
}

#[test]
#[should_panic(expected = "overlapping field")]
fn regbank_rejects_overlapping_fields() {
    let _ = RegisterBank::new(
        "overlap",
        vec![RegisterSpec::new("A", 0x00, RegWidth::U32)
            .field(FieldSpec::new("F1", 0, 4, FieldAccess::Rw))
            .field(FieldSpec::new("F2", 3, 4, FieldAccess::Rw))],
    );
}

#[test]
fn refactored_k230_wdt_behavior_reset_and_diagnostics() {
    let _guard = TraceTestGuard::new(128);
    let wdt = K230Wdt::new_named("k230-wdt-diag");
    let sink = Arc::new(LevelSink::new());
    wdt.connect_irq(InterruptSource::new(
        Arc::clone(&sink) as Arc<dyn IrqSink>,
        0,
    ));
    let mmio = K230WdtMmio(Arc::clone(&wdt));

    // Verify reset defaults from RegisterBank declarations.
    assert_eq!(mmio.read(CR, 4), 0);
    assert_eq!(mmio.read(TORR, 4), 0);
    assert_eq!(mmio.read(CCVR, 4), u64::from(u32::MAX));
    assert_eq!(mmio.read(PROT_LEVEL, 4), 0x2);
    assert_eq!(mmio.read(COMP_PARAM_1, 4), u64::from(COMP_PARAM_1_VAL));
    assert_eq!(mmio.read(COMP_VERSION, 4), u64::from(COMP_VERSION_VAL));
    assert_eq!(mmio.read(COMP_TYPE, 4), u64::from(COMP_TYPE_VAL));

    // Read only component ID ignores guest writes.
    mmio.write(COMP_TYPE, 4, 0);
    assert_eq!(mmio.read(COMP_TYPE, 4), u64::from(COMP_TYPE_VAL));

    // Enable interrupt mode with TOP=0 (65536 ticks) and fire timeout.
    mmio.write(TORR, 4, 0x10); // masked to TOP=0
    assert_eq!(mmio.read(TORR, 4), 0);
    mmio.write(TORR, 4, u64::from(TORR_TOP_MASK));
    assert_eq!(mmio.read(TORR, 4), u64::from(TORR_TOP_MASK));
    mmio.write(TORR, 4, 1);
    mmio.write(CR, 4, u64::from(CR_RMOD | CR_WDT_EN));
    assert_eq!(wdt.step_timer(1 << 17), 1);
    assert_eq!(mmio.read(STAT, 4), u64::from(STAT_INT));
    assert!(sink.level());

    // CRR is write only: reads return 0, writing restart magic clears IRQ.
    assert_eq!(mmio.read(CRR, 4), 0);
    mmio.write(CRR, 4, u64::from(CRR_RESTART));
    assert_eq!(mmio.read(STAT, 4), 0);
    assert!(!sink.level());

    // Trigger again and verify reset_runtime restores defaults and lowers IRQ.
    assert_eq!(wdt.step_timer(1 << 17), 1);
    assert!(sink.level());
    mmio.write(PROT_LEVEL, 4, 0x7);
    assert_eq!(mmio.read(PROT_LEVEL, 4), 0x7);

    wdt.reset_runtime();
    assert!(!sink.level());
    assert_eq!(mmio.read(CR, 4), 0);
    assert_eq!(mmio.read(TORR, 4), 0);
    assert_eq!(mmio.read(CCVR, 4), u64::from(u32::MAX));
    assert_eq!(mmio.read(STAT, 4), 0);
    assert_eq!(mmio.read(PROT_LEVEL, 4), 0x2);

    // Trigger EOI write path after another timeout.
    mmio.write(TORR, 4, 1);
    mmio.write(CR, 4, u64::from(CR_RMOD | CR_WDT_EN));
    assert_eq!(wdt.step_timer(1 << 17), 1);
    assert!(sink.level());
    mmio.write(EOI, 4, 1);
    assert!(!sink.level());
    assert_eq!(mmio.read(STAT, 4), 0);

    // Exercise invalid width and unmapped offset diagnostics.
    trace::clear_events();
    assert_eq!(mmio.read(CR, 2), 0);
    assert_eq!(mmio.read(0x40, 4), 0);
    mmio.write(0x44, 4, 0x1234);

    let events: Vec<String> = trace::recent_events(64)
        .into_iter()
        .filter(|e| e.contains("dev=k230-wdt-diag"))
        .collect();
    assert_eq!(events.len(), 3, "events={events:?}");
    assert!(events[0].contains("dev=k230-wdt-diag"));
    assert!(events[0].contains("reason=invalid_width"));
    assert!(events[1].contains("off=0x40"));
    assert!(events[1].contains("reason=unmapped"));
    assert!(events[2].contains("off=0x44"));
    assert!(events[2].contains("reason=unmapped"));
}

#[test]
fn refactored_sifive_gpio_behavior_reset_and_diagnostics() {
    let _guard = TraceTestGuard::new(128);
    let gpio = Arc::new(SiFiveGpio::new_named("sifive-gpio-diag"));
    let sink = Arc::new(LevelSink::new());
    gpio.connect_output(
        2,
        InterruptSource::new(Arc::clone(&sink) as Arc<dyn IrqSink>, 2),
    );
    let mmio = SiFiveGpioMmio(Arc::clone(&gpio));

    // VALUE is read only.
    mmio.write(0x000, 4, 0xffff_ffff);
    assert_eq!(mmio.read(0x000, 4), 0);

    // Configure pin 2 as input with rising edge interrupt enabled.
    mmio.write(0x004, 4, 1 << 2); // INPUT_EN
    mmio.write(0x018, 4, 1 << 2); // RISE_IE
    assert!(!sink.level());

    // Drive external input pin 2 high -> VALUE reflects bit 2 and IRQ raises.
    gpio.set_input(2, true);
    assert_eq!(mmio.read(0x000, 4), 1 << 2);
    assert_eq!(mmio.read(0x01c, 4), 1 << 2); // RISE_IP
    assert!(sink.level());

    // Clear RISE_IP via W1C semantics.
    mmio.write(0x01c, 4, 1 << 2);
    assert_eq!(mmio.read(0x01c, 4), 0);
    assert!(!sink.level());

    // Re trigger IRQ, then verify reset_runtime clears registers and IRQ.
    gpio.set_input(2, false);
    gpio.set_input(2, true);
    assert!(sink.level());
    mmio.write(0x008, 4, 0x0f); // OUTPUT_EN
    mmio.write(0x00c, 4, 0x0a); // PORT

    gpio.reset_runtime();
    assert!(!sink.level());
    assert_eq!(mmio.read(0x000, 4), 0);
    assert_eq!(mmio.read(0x004, 4), 0);
    assert_eq!(mmio.read(0x008, 4), 0);
    assert_eq!(mmio.read(0x00c, 4), 0);
    assert_eq!(mmio.read(0x018, 4), 0);
    assert_eq!(mmio.read(0x01c, 4), 0);

    // Unmapped offset accesses emit RegisterBank diagnostics.
    trace::clear_events();
    assert_eq!(mmio.read(0x80, 4), 0);
    mmio.write(0x84, 4, 0x55);

    let events: Vec<String> = trace::recent_events(64)
        .into_iter()
        .filter(|e| e.contains("dev=sifive-gpio-diag"))
        .collect();
    assert_eq!(events.len(), 2, "events={events:?}");
    assert!(events[0].contains("dev=sifive-gpio-diag"));
    assert!(events[0].contains("off=0x80"));
    assert!(events[0].contains("reason=unmapped"));
    assert!(events[1].contains("dev=sifive-gpio-diag"));
    assert!(events[1].contains("off=0x84"));
    assert!(events[1].contains("reason=unmapped"));
}
