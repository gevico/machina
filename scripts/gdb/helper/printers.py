import gdb
import gdb.printing

from helper.constants import (
    LOONGARCH_FAST_TLB_INVALID_TAG,
    LOONGARCH_FAST_TLB_MMIO_ADDEND,
    RISCV_TLB_INVALID_TAG,
    RISCV_TLB_MMIO_ADDEND,
    RISCV_TLB_NOTDIRTY_BIT,
)
from helper.layout import (
    IntrospectionError,
    read_scalar,
    unwrap_arc,
    unwrap_atomic,
    unwrap_device_regs,
    unwrap_parking_lot_mutex,
    unwrap_parking_lot_rwlock,
)


class AtomicPrinter:
    def __init__(self, val):
        self.val = val

    def to_string(self):
        try:
            raw = unwrap_atomic(self.val)
            type_name = str(self.val.type)
            if "AtomicBool" in type_name or "Atomic<bool>" in type_name:
                return "true" if raw else "false"
            return str(raw)
        except (IntrospectionError, gdb.error):
            return None

    def children(self):
        return []


class GuestAddrPrinter:
    def __init__(self, val):
        self.val = val

    def to_string(self):
        try:
            raw = read_scalar(self.val)
            type_name = str(self.val.type.strip_typedefs())
            short = type_name.rsplit("::", 1)[-1]
            return f"{short}(0x{raw:x})"
        except (IntrospectionError, gdb.error):
            return None

    def children(self):
        return []


class DeviceRegsPrinter:
    def __init__(self, val):
        self.val = val

    def to_string(self):
        try:
            locked, _inner = unwrap_device_regs(self.val)
            short = str(self.val.type.strip_typedefs()).rsplit("::", 1)[-1]
            short = short.split("<", 1)[0]
            return f"{short}(locked={'true' if locked else 'false'})"
        except (IntrospectionError, gdb.error):
            return None

    def children(self):
        try:
            _locked, inner = unwrap_device_regs(self.val)
            return [("value", inner)]
        except (IntrospectionError, gdb.error):
            return []


class ParkingLotMutexPrinter:
    def __init__(self, val):
        self.val = val

    def to_string(self):
        try:
            locked, _inner = unwrap_parking_lot_mutex(self.val)
            return f"Mutex(locked={'true' if locked else 'false'})"
        except (IntrospectionError, gdb.error):
            return None

    def children(self):
        try:
            _locked, inner = unwrap_parking_lot_mutex(self.val)
            return [("value", inner)]
        except (IntrospectionError, gdb.error):
            return []


class ParkingLotRwLockPrinter:
    def __init__(self, val):
        self.val = val

    def to_string(self):
        return "RwLock"

    def children(self):
        try:
            return [("value", unwrap_parking_lot_rwlock(self.val))]
        except (IntrospectionError, gdb.error):
            return []


class ExitFlagSlotPrinter:
    def __init__(self, val):
        self.val = val

    def to_string(self):
        try:
            atom = unwrap_arc(self.val["flag"])
            raw = unwrap_atomic(atom)
            pending = raw < 0
            return f"ExitFlagSlot(pending={'true' if pending else 'false'})"
        except (IntrospectionError, gdb.error):
            return None

    def children(self):
        return []


class TlbEntryPrinter:
    def __init__(self, val):
        self.val = val

    def to_string(self):
        try:
            ar = int(self.val["addr_read"])
            aw = int(self.val["addr_write"])
            addend = int(self.val["addend"])
            type_name = str(self.val.type)
            is_la = "FastTlbEntry" in type_name
            inv = (
                LOONGARCH_FAST_TLB_INVALID_TAG
                if is_la
                else RISCV_TLB_INVALID_TAG
            )
            mmio_sentinel = (
                LOONGARCH_FAST_TLB_MMIO_ADDEND
                if is_la
                else RISCV_TLB_MMIO_ADDEND
            )
            ac = inv
            if not is_la:
                try:
                    ac = int(self.val["addr_code"])
                except gdb.error:
                    ac = inv

            if ar == inv and aw == inv and ac == inv:
                return "TlbEntry(empty)"

            flags = []
            va = 0
            if ar != inv:
                flags.append("R")
                va = ar & ~0xFFF
            if aw != inv:
                flags.append(
                    "W!" if (not is_la and (aw & RISCV_TLB_NOTDIRTY_BIT))
                    else "W"
                )
                va = aw & ~0xFFF
            if ac != inv:
                flags.append("X")
                va = ac & ~0xFFF
            dst = "MMIO" if addend == mmio_sentinel else f"+0x{addend:x}"
            return f"TlbEntry(va=0x{va:x} {''.join(flags)} {dst})"
        except gdb.error:
            return None

    def children(self):
        return []


class TranslationBlockPrinter:
    def __init__(self, val):
        self.val = val

    def to_string(self):
        try:
            pc = int(self.val["pc"])
            phys = int(self.val["phys_pc"])
            size = int(self.val["size"])
            icount = int(self.val["icount"])
            invalid = bool(unwrap_atomic(self.val["invalid"]))
            state = "invalid" if invalid else "valid"
            return (
                f"TB(pc=0x{pc:x} phys=0x{phys:x} "
                f"size={size} insns={icount} {state})"
            )
        except (IntrospectionError, gdb.error):
            return None

    def children(self):
        return []


def build_printer():
    pp = gdb.printing.RegexpCollectionPrettyPrinter("machina")
    pp.add_printer(
        "AtomicScalar",
        r"^core::sync::atomic::Atomic(Bool|I8|I16|I32|I64|Isize|"
        r"U8|U16|U32|U64|Usize|<.*>)$",
        AtomicPrinter,
    )
    pp.add_printer(
        "GuestAddr",
        r"^machina_core::address::(GPA|GVA|HVA)$",
        GuestAddrPrinter,
    )
    pp.add_printer(
        "DeviceRegs",
        r"^machina_core::device_cell::(DeviceRegs|DeviceRefCell|DeviceCell)<.*>$",
        DeviceRegsPrinter,
    )
    pp.add_printer(
        "ParkingLotMutex",
        r"^lock_api::mutex::Mutex<parking_lot::raw_mutex::RawMutex,.*>$",
        ParkingLotMutexPrinter,
    )
    pp.add_printer(
        "ParkingLotRwLock",
        r"^lock_api::rwlock::RwLock<parking_lot::raw_rwlock::RawRwLock,.*>$",
        ParkingLotRwLockPrinter,
    )
    pp.add_printer(
        "ExitFlagSlot",
        r"^machina_accel::exec::exit_flag::ExitFlagSlot$",
        ExitFlagSlotPrinter,
    )
    pp.add_printer(
        "TlbEntry",
        r"^machina_guest_(riscv::riscv::mmu::TlbEntry|"
        r"loongarch::loongarch::mmu::FastTlbEntry)$",
        TlbEntryPrinter,
    )
    pp.add_printer(
        "TranslationBlock",
        r"^machina_accel::ir::tb::TranslationBlock$",
        TranslationBlockPrinter,
    )
    return pp


def register():
    objfile = gdb.current_objfile()
    scope = objfile if objfile is not None else gdb.current_progspace()
    gdb.printing.register_pretty_printer(
        scope, build_printer(), replace=True
    )
