from dataclasses import dataclass
import struct
from typing import Optional

import gdb

from helper import gdb_bridge
from helper.constants import (
    AUTO_AS_LOCALS,
    AUTO_CPU_LOCALS,
    AUTO_IR_LOCALS,
    AUTO_MACHINE_LOCALS,
    AUTO_STATS_LOCALS,
    AUTO_TB_LOCALS,
    LOONGARCH_FAST_TLB_INVALID_TAG,
    LOONGARCH_FAST_TLB_MMIO_ADDEND,
    LOONGARCH_FAST_TLB_SIZE,
    LOONGARCH_GPR_NAMES,
    REMOTE_RISCV_CSRS,
    RISCV_EXCEPTION_NAMES,
    RISCV_GPR_NAMES,
    RISCV_INTERRUPT_NAMES,
    RISCV_PMP_COUNT,
    RISCV_PRIV_NAMES,
    RISCV_SATP_MODES,
    RISCV_TLB_INVALID_TAG,
    RISCV_TLB_MMIO_ADDEND,
    RISCV_TLB_NOTDIRTY_BIT,
    RISCV_TLB_SIZE,
)
from helper.layout import (
    IntrospectionError,
    read_rust_string,
    read_scalar,
    read_vec,
    strip_pointer,
    unwrap_arc,
    unwrap_atomic,
    unwrap_box,
    unwrap_option,
    unwrap_std_rwlock,
    unwrap_unsafe_cell,
    vtable_symbol_name,
)


@dataclass(frozen=True)
class RegSnapshot:
    arch: str
    pc: int
    gprs: tuple
    extra: tuple


@dataclass(frozen=True)
class CsrRow:
    name: str
    value: int
    decoded: str


@dataclass(frozen=True)
class TlbRow:
    slot: int
    va: int
    perms: str
    target: str


@dataclass(frozen=True)
class PmpRow:
    index: int
    mode: str
    perms: str
    start: Optional[int]
    end: Optional[int]
    raw_cfg: int
    raw_addr: Optional[int]


@dataclass(frozen=True)
class MemRangeRow:
    start: int
    end: int
    size: int
    kind: str
    offset: int


@dataclass(frozen=True)
class TbRow:
    index: int
    pc: int
    phys_pc: int
    size: int
    icount: int
    flags: int
    host_offset: int
    state: str


@dataclass(frozen=True)
class StatsSnapshot:
    loop_iters: int
    jc_hit: int
    ht_hit: int
    translate: int
    chain0: int
    chain1: int
    nochain: int
    real_exit: int
    patched: int
    already: int
    hint_used: int


@dataclass(frozen=True)
class DeviceRow:
    index: int
    node_id: int
    type_name: str


@dataclass(frozen=True)
class IrOpRow:
    index: int
    opcode: str
    op_type: str
    args: str


@dataclass(frozen=True)
class PtWalkStep:
    level: int
    pte_addr: int
    pte: int
    ppn: int
    flags: str
    leaf: bool


def _type_name(val):
    return str(val.type.strip_typedefs())


def _try_eval_local(names):
    for name in names:
        try:
            return gdb.parse_and_eval(name)
        except gdb.error:
            continue
    return None


def _try_field(val, name):
    try:
        return val[name]
    except (gdb.error, KeyError):
        return None


def _unwrap_wrapper(val):
    cur = strip_pointer(val)
    for _ in range(4):
        tname = _type_name(cur)
        if "Arc<" in tname:
            cur = unwrap_arc(cur)
        elif "Box<" in tname:
            cur = unwrap_box(cur)
        elif "Option<" in tname:
            is_some, inner = unwrap_option(cur)
            if not is_some:
                raise IntrospectionError("Option is None")
            cur = inner
        else:
            break
        cur = strip_pointer(cur)
    return cur


def unwrap_riscv_cpu(val):
    # COUPLED -> guest/riscv/src/riscv/cpu.rs, system/src/cpus.rs
    cur = _unwrap_wrapper(val)
    tname = _type_name(cur)
    if "RiscvCpu" in tname:
        return cur
    if "FullSystemCpu" in tname and "LoongArch" not in tname:
        return cur["cpu"]
    cpu_field = _try_field(cur, "cpu")
    if cpu_field is not None and "RiscvCpu" in _type_name(cpu_field):
        return cpu_field
    raise IntrospectionError(f"cannot extract RiscvCpu from {tname}")


def unwrap_loongarch_cpu(val):
    # COUPLED -> guest/loongarch/src/loongarch/cpu.rs, system/src/loongarch_cpu.rs
    cur = _unwrap_wrapper(val)
    tname = _type_name(cur)
    if "LoongArchCpu" in tname:
        return cur
    if "LoongArchFullSystemCpu" in tname:
        return cur["cpu"]
    cpu_field = _try_field(cur, "cpu")
    if cpu_field is not None and "LoongArchCpu" in _type_name(cpu_field):
        return cpu_field
    raise IntrospectionError(f"cannot extract LoongArchCpu from {tname}")


def unwrap_address_space(val):
    # COUPLED -> memory/src/address_space.rs, platform/src/machine.rs
    cur = _unwrap_wrapper(val)
    tname = _type_name(cur)
    if "AddressSpace" in tname:
        return cur
    as_field = _try_field(cur, "address_space")
    if as_field is not None:
        return unwrap_address_space(as_field)
    raise IntrospectionError(f"cannot extract AddressSpace from {tname}")


def unwrap_flat_view(val):
    # COUPLED -> memory/src/address_space.rs, memory/src/flat_view.rs
    cur = _unwrap_wrapper(val)
    if "FlatView" in _type_name(cur):
        return cur
    space = unwrap_address_space(cur)
    return unwrap_std_rwlock(space["flat_view"])


def unwrap_tb_store(val):
    # COUPLED -> accel/src/exec/tb_store.rs, accel/src/exec/mod.rs
    cur = _unwrap_wrapper(val)
    tname = _type_name(cur)
    if "TbStore" in tname:
        return cur
    if "ExecEnv<" in tname:
        cur = unwrap_arc(cur["shared"])
        tname = _type_name(cur)
    if "SharedState<" in tname:
        return cur["tb_store"]
    store = _try_field(cur, "tb_store")
    if store is not None:
        return store
    raise IntrospectionError(f"cannot extract TbStore from {tname}")


def unwrap_exec_stats(val):
    # COUPLED -> accel/src/exec/mod.rs
    cur = _unwrap_wrapper(val)
    tname = _type_name(cur)
    if "ExecStats" in tname:
        return cur
    if "ExecEnv<" in tname:
        return cur["per_cpu"]["stats"]
    if "PerCpuState" in tname:
        return cur["stats"]
    stats = _try_field(cur, "stats")
    if stats is not None:
        return stats
    raise IntrospectionError(f"cannot extract ExecStats from {tname}")


def unwrap_machine(val):
    # COUPLED -> platform/src/machine.rs
    cur = _unwrap_wrapper(val)
    if "Machine" in _type_name(cur):
        return cur
    raise IntrospectionError(f"cannot extract Machine from {_type_name(cur)}")


def unwrap_ir_context(val):
    # COUPLED -> accel/src/ir/context.rs
    cur = _unwrap_wrapper(val)
    tname = _type_name(cur)
    if tname.endswith("::Context") or "ir::context::Context" in tname:
        return cur
    ir_ctx = _try_field(cur, "ir_ctx")
    if ir_ctx is not None:
        return ir_ctx
    raise IntrospectionError(f"cannot extract ir::Context from {tname}")


def is_remote_riscv_target():
    try:
        arch = gdb.selected_frame().architecture().name()
        return "riscv" in arch.lower()
    except gdb.error:
        return False


def _read_remote_reg(frame, name):
    try:
        val = frame.read_register(name)
        return int(val) & ((1 << 64) - 1)
    except (gdb.error, ValueError):
        return None


def decode_riscv_mstatus(val):
    mpp = RISCV_PRIV_NAMES.get((val >> 11) & 0x3, str((val >> 11) & 0x3))
    spp = "S" if (val >> 8) & 1 else "U"
    fs = (val >> 13) & 0x3
    vs = (val >> 9) & 0x3
    flags = []
    if val & (1 << 3):
        flags.append("MIE")
    if val & (1 << 1):
        flags.append("SIE")
    if val & (1 << 7):
        flags.append("MPIE")
    if val & (1 << 5):
        flags.append("SPIE")
    if val & (1 << 17):
        flags.append("MPRV")
    if val & (1 << 18):
        flags.append("SUM")
    if val & (1 << 19):
        flags.append("MXR")
    if val & (1 << 20):
        flags.append("TVM")
    if val & (1 << 21):
        flags.append("TW")
    if val & (1 << 22):
        flags.append("TSR")
    fstr = ",".join(flags) if flags else "-"
    return f"MPP={mpp} SPP={spp} FS={fs} VS={vs} [{fstr}]"


def decode_riscv_satp(val):
    mode = (val >> 60) & 0xF
    asid = (val >> 44) & 0xFFFF
    ppn = val & ((1 << 44) - 1)
    mname = RISCV_SATP_MODES.get(mode, f"mode({mode})")
    if mode == 0:
        return "Bare"
    return f"{mname} asid={asid} root=0x{ppn << 12:x}"


def decode_riscv_cause(val):
    is_irq = bool(val & (1 << 63))
    code = val & ((1 << 63) - 1)
    if is_irq:
        return f"IRQ:{RISCV_INTERRUPT_NAMES.get(code, str(code))}"
    return RISCV_EXCEPTION_NAMES.get(code, f"exc({code})")


def decode_riscv_irq_bits(val):
    names = [
        name for bit, name in sorted(RISCV_INTERRUPT_NAMES.items())
        if val & (1 << bit)
    ]
    return ",".join(names) if names else "-"


def decode_loongarch_crmd(val):
    plv = val & 0x3
    ie = (val >> 2) & 1
    da = (val >> 3) & 1
    pg = (val >> 4) & 1
    return f"PLV={plv} IE={ie} DA={da} PG={pg}"


def resolve_cpu_value(expr_text):
    if expr_text and expr_text.strip():
        return gdb_bridge.eval_expr(expr_text.strip())
    found = _try_eval_local(AUTO_CPU_LOCALS)
    if found is not None:
        return found
    return None


def read_regs_snapshot(expr_text=""):
    val = resolve_cpu_value(expr_text)
    if val is not None:
        try:
            rv = unwrap_riscv_cpu(val)
            gprs = tuple(
                (RISCV_GPR_NAMES[i], int(rv["gpr"][i]) & ((1 << 64) - 1))
                for i in range(32)
            )
            pc = int(rv["pc"]) & ((1 << 64) - 1)
            priv = RISCV_PRIV_NAMES.get(int(rv["priv_level"]), "?")
            hart = int(rv["csr"]["hart_id"])
            extra = [
                ("priv", priv),
                ("hart", str(hart)),
                ("ram", f"0x{int(rv['ram_base']):x}..0x{int(rv['ram_end']):x}"),
            ]
            cause = int(rv["mem_fault_cause"])
            if cause != 0:
                extra.append(
                    ("fault", f"cause={cause} pc=0x{int(rv['fault_pc']):x}")
                )
            return RegSnapshot("riscv64", pc, gprs, tuple(extra))
        except IntrospectionError:
            pass

        try:
            la = unwrap_loongarch_cpu(val)
            gprs = tuple(
                (LOONGARCH_GPR_NAMES[i], int(la["gpr"][i]) & ((1 << 64) - 1))
                for i in range(32)
            )
            pc = int(la["pc"]) & ((1 << 64) - 1)
            crmd = int(la["crmd"])
            extra = (
                ("crmd", decode_loongarch_crmd(crmd)),
                ("era", f"0x{int(la['era']):x}"),
                ("asid", f"0x{int(la['asid']) & 0x3FF:x}"),
            )
            return RegSnapshot("loongarch64", pc, gprs, extra)
        except IntrospectionError:
            if expr_text and expr_text.strip():
                raise

    if is_remote_riscv_target():
        frame = gdb.selected_frame()
        pc = _read_remote_reg(frame, "pc")
        if pc is None:
            raise IntrospectionError("cannot read remote pc register")
        gprs = []
        for idx, name in enumerate(RISCV_GPR_NAMES):
            reg_val = _read_remote_reg(frame, name)
            if reg_val is None:
                reg_val = _read_remote_reg(frame, f"x{idx}")
            gprs.append((name, 0 if reg_val is None else reg_val))
        extra = [("target", "remote-riscv64")]
        satp = _read_remote_reg(frame, "satp")
        if satp is not None:
            extra.append(("satp", decode_riscv_satp(satp)))
        return RegSnapshot("riscv64", pc, tuple(gprs), tuple(extra))

    raise IntrospectionError(
        "no CPU expression in scope; pass a RiscvCpu/LoongArchCpu expression "
        "or attach to a remote Machina RISC-V gdbstub"
    )


def read_csrs_rows(expr_text=""):
    val = resolve_cpu_value(expr_text)
    if val is not None:
        try:
            rv = unwrap_riscv_cpu(val)
            csr = rv["csr"]
            rows = []
            fields = (
                ("mstatus", "mstatus", decode_riscv_mstatus),
                ("satp", "satp", decode_riscv_satp),
                ("misa", "misa", lambda _v: ""),
                ("mtvec", "mtvec", lambda _v: ""),
                ("stvec", "stvec", lambda _v: ""),
                ("mie", "mie", decode_riscv_irq_bits),
                ("mip", "mip", decode_riscv_irq_bits),
                ("medeleg", "medeleg", lambda _v: ""),
                ("mideleg", "mideleg", decode_riscv_irq_bits),
                ("mepc", "mepc", lambda _v: ""),
                ("mcause", "mcause", decode_riscv_cause),
                ("mtval", "mtval", lambda _v: ""),
                ("sepc", "sepc", lambda _v: ""),
                ("scause", "scause", decode_riscv_cause),
                ("stval", "stval", lambda _v: ""),
                ("cycle", "cycle", lambda _v: ""),
                ("instret", "instret", lambda _v: ""),
                ("vtype", "vtype", lambda _v: ""),
                ("vl", "vl", lambda _v: ""),
            )
            for label, field_name, decoder in fields:
                fv = _try_field(csr, field_name)
                if fv is not None:
                    raw = int(fv) & ((1 << 64) - 1)
                    rows.append(CsrRow(label, raw, decoder(raw)))
            return ("riscv64", rows)
        except IntrospectionError:
            pass

        try:
            la = unwrap_loongarch_cpu(val)
            rows = []
            fields = (
                ("crmd", decode_loongarch_crmd),
                ("prmd", lambda _v: ""),
                ("euen", lambda _v: ""),
                ("ecfg", lambda _v: ""),
                ("estat", lambda _v: ""),
                ("era", lambda _v: ""),
                ("badv", lambda _v: ""),
                ("eentry", lambda _v: ""),
                ("asid", lambda _v: ""),
                ("pgdl", lambda _v: ""),
                ("pgdh", lambda _v: ""),
                ("tcfg", lambda _v: ""),
                ("tval", lambda _v: ""),
            )
            for field_name, decoder in fields:
                fv = _try_field(la, field_name)
                if fv is not None:
                    raw = int(fv) & ((1 << 64) - 1)
                    rows.append(CsrRow(field_name, raw, decoder(raw)))
            dmw = _try_field(la, "dmw")
            if dmw is not None:
                for i in range(4):
                    raw = int(dmw[i]) & ((1 << 64) - 1)
                    rows.append(CsrRow(f"dmw{i}", raw, ""))
            return ("loongarch64", rows)
        except IntrospectionError:
            if expr_text and expr_text.strip():
                raise

    if is_remote_riscv_target():
        frame = gdb.selected_frame()
        decoders = {
            "mstatus": decode_riscv_mstatus,
            "sstatus": decode_riscv_mstatus,
            "satp": decode_riscv_satp,
            "mie": decode_riscv_irq_bits,
            "mip": decode_riscv_irq_bits,
            "sie": decode_riscv_irq_bits,
            "sip": decode_riscv_irq_bits,
            "mideleg": decode_riscv_irq_bits,
            "mcause": decode_riscv_cause,
            "scause": decode_riscv_cause,
        }
        rows = []
        for name in REMOTE_RISCV_CSRS:
            raw = _read_remote_reg(frame, name)
            if raw is not None:
                dec = decoders.get(name, lambda _v: "")
                rows.append(CsrRow(name, raw, dec(raw)))
        if not rows:
            raise IntrospectionError("remote target exposed no RISC-V CSRs")
        return ("riscv64", rows)

    raise IntrospectionError(
        "no CPU expression in scope; pass a CPU expression or connect remote"
    )


def read_tlb_rows(expr_text=""):
    val = resolve_cpu_value(expr_text)
    if val is None:
        raise IntrospectionError("no CPU expression in scope")

    try:
        rv = unwrap_riscv_cpu(val)
        entries = unwrap_box(rv["mmu"]["tlb"])
        rows = []
        for idx in range(RISCV_TLB_SIZE):
            ent = entries[idx]
            ar = int(ent["addr_read"]) & ((1 << 64) - 1)
            aw = int(ent["addr_write"]) & ((1 << 64) - 1)
            ac = int(ent["addr_code"]) & ((1 << 64) - 1)
            if (
                ar == RISCV_TLB_INVALID_TAG
                and aw == RISCV_TLB_INVALID_TAG
                and ac == RISCV_TLB_INVALID_TAG
            ):
                continue
            perms = []
            va = 0
            if ar != RISCV_TLB_INVALID_TAG:
                perms.append("R")
                va = ar & ~0xFFF
            if aw != RISCV_TLB_INVALID_TAG:
                perms.append("W!" if (aw & RISCV_TLB_NOTDIRTY_BIT) else "W")
                va = aw & ~0xFFF
            if ac != RISCV_TLB_INVALID_TAG:
                perms.append("X")
                va = ac & ~0xFFF
            addend = int(ent["addend"]) & ((1 << 64) - 1)
            target = (
                "MMIO"
                if addend == RISCV_TLB_MMIO_ADDEND
                else f"addend=0x{addend:x}"
            )
            rows.append(TlbRow(idx, va, "".join(perms), target))
        return ("riscv64", rows)
    except IntrospectionError:
        pass

    la = unwrap_loongarch_cpu(val)
    entries = unwrap_box(la["mmu"]["fast_tlb"])
    rows = []
    for idx in range(LOONGARCH_FAST_TLB_SIZE):
        ent = entries[idx]
        ar = int(ent["addr_read"]) & ((1 << 64) - 1)
        aw = int(ent["addr_write"]) & ((1 << 64) - 1)
        if (
            ar == LOONGARCH_FAST_TLB_INVALID_TAG
            and aw == LOONGARCH_FAST_TLB_INVALID_TAG
        ):
            continue
        perms = []
        va = 0
        if ar != LOONGARCH_FAST_TLB_INVALID_TAG:
            perms.append("R")
            va = ar & ~0xFFF
        if aw != LOONGARCH_FAST_TLB_INVALID_TAG:
            perms.append("W")
            va = aw & ~0xFFF
        addend = int(ent["addend"]) & ((1 << 64) - 1)
        target = (
            "MMIO"
            if addend == LOONGARCH_FAST_TLB_MMIO_ADDEND
            else f"addend=0x{addend:x}"
        )
        rows.append(TlbRow(idx, va, "".join(perms), target))
    return ("loongarch64", rows)


def _decode_pmp_entry(idx, cfg, addr, prev_addr):
    mode_bits = (cfg >> 3) & 0x3
    mode_map = {0: "OFF", 1: "TOR", 2: "NA4", 3: "NAPOT"}
    mode = mode_map[mode_bits]
    perms = "".join(
        ch for bit, ch in ((7, "L"), (0, "R"), (1, "W"), (2, "X"))
        if cfg & (1 << bit)
    ) or "-"
    if mode == "OFF":
        start, end = 0, 0
    elif mode == "TOR":
        start = prev_addr << 2
        end = addr << 2
    elif mode == "NA4":
        start = addr << 2
        end = start + 4
    else:
        trailing = 0
        tmp = addr
        while (tmp & 1) != 0 and trailing < 64:
            trailing += 1
            tmp >>= 1
        size = 1 << (trailing + 3)
        base = (addr & ~((1 << trailing) - 1)) << 2
        start = base
        end = base + size
    return PmpRow(idx, mode, perms, start, end, cfg, addr)


def read_pmp_rows(expr_text=""):
    val = resolve_cpu_value(expr_text)
    if val is not None:
        rv = unwrap_riscv_cpu(val)
        pmp = rv["pmp"]
        entries = pmp["entries"]
        mseccfg = int(pmp["mseccfg"])
        rows = []
        prev_addr = 0
        for idx in range(RISCV_PMP_COUNT):
            cfg = int(entries[idx]["cfg"]) & 0xFF
            addr = int(entries[idx]["addr"]) & ((1 << 64) - 1)
            row = _decode_pmp_entry(idx, cfg, addr, prev_addr)
            if row.mode != "OFF":
                rows.append(row)
            prev_addr = addr
        return (mseccfg, rows)

    if is_remote_riscv_target():
        frame = gdb.selected_frame()
        cfg0 = _read_remote_reg(frame, "pmpcfg0")
        cfg2 = _read_remote_reg(frame, "pmpcfg2")
        if cfg0 is None and cfg2 is None:
            raise IntrospectionError(
                "remote target does not expose pmpcfg CSRs; inspect host RiscvCpu"
            )
        mseccfg = _read_remote_reg(frame, "mseccfg")
        rows = []
        prev_addr = 0
        for idx in range(RISCV_PMP_COUNT):
            cfg_word = cfg0 if idx < 8 else cfg2
            if cfg_word is None:
                prev_addr = None
                continue
            cfg = (cfg_word >> ((idx % 8) * 8)) & 0xFF
            addr = _read_remote_reg(frame, f"pmpaddr{idx}")
            mode_bits = (cfg >> 3) & 0x3
            if addr is None:
                if mode_bits != 0:
                    mode_names = ("OFF", "TOR", "NA4", "NAPOT")
                    perms = (
                        ("R" if cfg & 1 else "-")
                        + ("W" if cfg & 2 else "-")
                        + ("X" if cfg & 4 else "-")
                        + ("L" if cfg & 0x80 else "")
                    )
                    rows.append(
                        PmpRow(
                            idx,
                            mode_names[mode_bits],
                            perms,
                            None,
                            None,
                            cfg,
                            None,
                        )
                    )
                prev_addr = None
                continue
            if mode_bits == 1 and idx > 0 and prev_addr is None:
                perms = (
                    ("R" if cfg & 1 else "-")
                    + ("W" if cfg & 2 else "-")
                    + ("X" if cfg & 4 else "-")
                    + ("L" if cfg & 0x80 else "")
                )
                rows.append(
                    PmpRow(idx, "TOR", perms, None, addr << 2, cfg, addr)
                )
            else:
                row = _decode_pmp_entry(idx, cfg, addr, prev_addr or 0)
                if row.mode != "OFF":
                    rows.append(row)
            prev_addr = addr
        return (mseccfg, rows)

    raise IntrospectionError("no RiscvCpu in scope")


def _read_guest_u64_remote(gpa):
    inf = gdb.selected_inferior()
    data = bytes(inf.read_memory(gpa, 8))
    return struct.unpack("<Q", data)[0]


def _read_guest_u64_host(rv_cpu, gpa):
    ram_base = int(rv_cpu["ram_base"]) & ((1 << 64) - 1)
    ram_end = int(rv_cpu["ram_end"]) & ((1 << 64) - 1)
    guest_base = int(rv_cpu["guest_base"]) & ((1 << 64) - 1)
    if gpa < ram_base or gpa + 8 > ram_end:
        raise IntrospectionError(
            f"PTE address 0x{gpa:x} outside RAM 0x{ram_base:x}..0x{ram_end:x}"
        )
    host_addr = (guest_base + gpa) & ((1 << 64) - 1)
    inf = gdb.selected_inferior()
    data = bytes(inf.read_memory(host_addr, 8))
    return struct.unpack("<Q", data)[0]


def walk_riscv_page_table(gva, expr_text=""):
    val = resolve_cpu_value(expr_text)
    if val is not None:
        rv = unwrap_riscv_cpu(val)
        satp = int(rv["csr"]["satp"]) & ((1 << 64) - 1)
        read_u64 = lambda pa: _read_guest_u64_host(rv, pa)
    elif is_remote_riscv_target():
        frame = gdb.selected_frame()
        satp = _read_remote_reg(frame, "satp")
        if satp is None:
            raise IntrospectionError("cannot read remote satp CSR")
        read_u64 = _read_guest_u64_remote
    else:
        raise IntrospectionError("no RiscvCpu or remote RISC-V target active")

    mode = (satp >> 60) & 0xF
    levels_by_mode = {8: 3, 9: 4, 10: 5}
    if mode == 0:
        return (satp, [], gva, None)
    if mode not in levels_by_mode:
        raise IntrospectionError(f"unsupported satp mode {mode}")

    levels = levels_by_mode[mode]
    va_bits = 12 + levels * 9
    sign_bit = (gva >> (va_bits - 1)) & 1
    upper = gva >> va_bits
    expected_upper = ((1 << (64 - va_bits)) - 1) if sign_bit else 0
    if upper != expected_upper:
        return (satp, [], None, f"non-canonical Sv{va_bits} address")

    table_pa = (satp & ((1 << 44) - 1)) << 12
    steps = []
    for level in range(levels - 1, -1, -1):
        shift = 12 + level * 9
        vpn = (gva >> shift) & 0x1FF
        pte_addr = table_pa + vpn * 8
        pte = read_u64(pte_addr)
        ppn = (pte >> 10) & ((1 << 44) - 1)
        flags = "".join(
            ch
            for bit, ch in (
                (0, "V"), (1, "R"), (2, "W"), (3, "X"),
                (4, "U"), (5, "G"), (6, "A"), (7, "D"),
            )
            if pte & (1 << bit)
        ) or "-"
        valid = bool(pte & 1)
        readable = bool(pte & 2)
        writable = bool(pte & 4)
        executable = bool(pte & 8)
        invalid_rw = valid and writable and not readable
        leaf = valid and not invalid_rw and (readable or executable)
        steps.append(PtWalkStep(level, pte_addr, pte, ppn, flags, leaf))
        if not valid:
            return (satp, steps, None, "PTE V=0 (not present)")
        if invalid_rw:
            return (satp, steps, None, "invalid PTE (W=1, R=0)")
        if leaf:
            if level > 0 and (ppn & ((1 << (level * 9)) - 1)) != 0:
                return (satp, steps, None, "misaligned superpage PPN")
            page_mask = (1 << shift) - 1
            gpa = ((ppn << 12) & ~page_mask) | (gva & page_mask)
            return (satp, steps, gpa, None)
        if pte & 0xD0:
            return (satp, steps, None, "invalid non-leaf PTE (D/A/U set)")
        if level == 0:
            return (satp, steps, None, "non-leaf PTE at level 0")
        table_pa = ppn << 12

    return (satp, steps, None, "page walk terminated without leaf")


def read_memmap_rows(expr_text=""):
    if expr_text and expr_text.strip():
        val = gdb_bridge.eval_expr(expr_text.strip())
    else:
        val = _try_eval_local(AUTO_AS_LOCALS)
        if val is None:
            raise IntrospectionError(
                "no AddressSpace or Machine in scope; pass an expression"
            )
    fv = unwrap_flat_view(val)
    ranges = read_vec(fv["ranges"])
    rows = []
    for item in ranges:
        start = read_scalar(item["addr"])
        size = int(item["size"])
        end = start + size
        offset = int(item["offset_in_region"])
        kind_text = str(item["kind"])
        if "Ram" in kind_text:
            kind = "RAM"
        elif "Rom" in kind_text:
            kind = "ROM"
        elif "Io" in kind_text:
            kind = "MMIO"
        else:
            kind = kind_text.split("{", 1)[0].strip()
        rows.append(MemRangeRow(start, end, size, kind, offset))
    return rows


def _unwrap_tb_slot(slot):
    cur = unwrap_unsafe_cell(slot)
    for _ in range(4):
        names = field_names(cur)
        if "pc" in names and "phys_pc" in names:
            return cur
        if "value" in names:
            cur = cur["value"]
            continue
        break
    return cur


def _read_tb_entries(store):
    total = unwrap_atomic(store["len"])
    tbs_field = store["tbs"]
    names = field_names(tbs_field)
    if "data_ptr" in names and "length" in names:
        cap = int(tbs_field["length"])
        count = min(total, cap)
        data_ptr = tbs_field["data_ptr"]
        return [_unwrap_tb_slot((data_ptr + idx).dereference()) for idx in range(count)]
    tbs_vec = read_vec(unwrap_unsafe_cell(tbs_field))
    count = min(total, len(tbs_vec))
    return [tbs_vec[idx] for idx in range(count)]


def read_tbs_snapshot(expr_text="", limit=32):
    if expr_text and expr_text.strip():
        val = gdb_bridge.eval_expr(expr_text.strip())
    else:
        val = _try_eval_local(AUTO_TB_LOCALS)
        if val is None:
            raise IntrospectionError(
                "no TbStore or SharedState in scope; pass an expression"
            )
    store = unwrap_tb_store(val)
    global_gen = unwrap_atomic(store["global_gen"])
    tbs_list = _read_tb_entries(store)
    count = len(tbs_list)
    start_idx = max(0, count - limit) if limit > 0 else 0
    rows = []
    for idx in range(start_idx, count):
        tb = tbs_list[idx]
        invalid = bool(unwrap_atomic(tb["invalid"]))
        tb_gen = unwrap_atomic(tb["gen"])
        if invalid:
            state = "invalid"
        elif tb_gen != global_gen:
            state = f"stale(g={tb_gen})"
        else:
            state = "valid"
        rows.append(
            TbRow(
                index=idx,
                pc=int(tb["pc"]) & ((1 << 64) - 1),
                phys_pc=int(tb["phys_pc"]) & ((1 << 64) - 1),
                size=int(tb["size"]),
                icount=int(tb["icount"]),
                flags=int(tb["flags"]),
                host_offset=unwrap_atomic(tb["host_offset"]),
                state=state,
            )
        )
    return (count, global_gen, rows)


def read_stats_snapshot(expr_text=""):
    if expr_text and expr_text.strip():
        val = gdb_bridge.eval_expr(expr_text.strip())
    else:
        val = _try_eval_local(AUTO_STATS_LOCALS)
        if val is None:
            raise IntrospectionError(
                "no ExecStats or PerCpuState in scope; pass an expression"
            )
    st = unwrap_exec_stats(val)
    return StatsSnapshot(
        loop_iters=int(st["loop_iters"]),
        jc_hit=int(st["jc_hit"]),
        ht_hit=int(st["ht_hit"]),
        translate=int(st["translate"]),
        chain0=int(st["chain_exit"][0]),
        chain1=int(st["chain_exit"][1]),
        nochain=int(st["nochain_exit"]),
        real_exit=int(st["real_exit"]),
        patched=int(st["chain_patched"]),
        already=int(st["chain_already"]),
        hint_used=int(st["hint_used"]),
    )


def read_devices_rows(expr_text=""):
    if expr_text and expr_text.strip():
        val = gdb_bridge.eval_expr(expr_text.strip())
    else:
        val = _try_eval_local(AUTO_MACHINE_LOCALS)
        if val is None:
            raise IntrospectionError(
                "no Machine in scope; pass a Machine expression"
            )
    machine = unwrap_machine(val)
    board = read_rust_string(machine["board"])
    instances = read_vec(machine["instances"])
    rows = []
    for idx, inst in enumerate(instances):
        node_id = read_scalar(inst["node"])
        sym = vtable_symbol_name(inst["device"])
        if sym:
            type_name = sym.split("+", 1)[0].strip()
        else:
            type_name = "<dyn DtDevice>"
        rows.append(DeviceRow(idx, node_id, type_name))
    return (board, rows)


def read_ir_rows(expr_text=""):
    if expr_text and expr_text.strip():
        val = gdb_bridge.eval_expr(expr_text.strip())
    else:
        val = _try_eval_local(AUTO_IR_LOCALS)
        if val is None:
            raise IntrospectionError(
                "no ir::Context in scope; pass a Context expression"
            )
    ctx = unwrap_ir_context(val)
    ops = read_vec(ctx["ops"])
    rows = []
    for idx, op in enumerate(ops):
        opc = str(op["opc"]).rsplit("::", 1)[-1]
        ty = str(op["op_type"]).rsplit("::", 1)[-1]
        nargs = int(op["nargs"])
        arg_vals = [f"t{read_scalar(op['args'][i])}" for i in range(nargs)]
        rows.append(IrOpRow(idx, opc, ty, ", ".join(arg_vals)))
    return rows


def _fn_rv_cpu(val):
    try:
        return gdb_bridge.to_pointer(unwrap_riscv_cpu(val))
    except (gdb.error, IntrospectionError) as err:
        raise gdb.GdbError(str(err))


def _fn_la_cpu(val):
    try:
        return gdb_bridge.to_pointer(unwrap_loongarch_cpu(val))
    except (gdb.error, IntrospectionError) as err:
        raise gdb.GdbError(str(err))


def _fn_as(val):
    try:
        return gdb_bridge.to_pointer(unwrap_address_space(val))
    except (gdb.error, IntrospectionError) as err:
        raise gdb.GdbError(str(err))


def _fn_flat_view(val):
    try:
        return gdb_bridge.to_pointer(unwrap_flat_view(val))
    except (gdb.error, IntrospectionError) as err:
        raise gdb.GdbError(str(err))


def _fn_tb(store_val, idx):
    try:
        store = unwrap_tb_store(store_val)
        tbs = _read_tb_entries(store)
        index = int(idx)
        if index < 0 or index >= len(tbs):
            raise gdb.GdbError(
                f"TB index {index} out of bounds (len {len(tbs)})"
            )
        return gdb_bridge.to_pointer(tbs[index])
    except (gdb.error, IntrospectionError) as err:
        raise gdb.GdbError(str(err))


def register():
    gdb_bridge.Function("machina_rv_cpu", _fn_rv_cpu)
    gdb_bridge.Function("machina_la_cpu", _fn_la_cpu)
    gdb_bridge.Function("machina_as", _fn_as)
    gdb_bridge.Function("machina_flat_view", _fn_flat_view)
    gdb_bridge.Function("machina_tb", _fn_tb)
