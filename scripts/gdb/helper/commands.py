import gdb

from helper import gdb_bridge, runtime
from helper.layout import IntrospectionError


def _format_size(size):
    for unit, step in (("GiB", 1 << 30), ("MiB", 1 << 20), ("KiB", 1 << 10)):
        if size >= step and size % step == 0:
            return f"{size // step} {unit}"
    return f"0x{size:x}"


def machina_connect(arg):
    target = arg.strip() or "localhost:1234"
    if ":" not in target:
        target = f"localhost:{target}"
    try:
        gdb.execute(f"target remote {target}")
    except gdb.error as err:
        gdb_bridge.write_error(err)


def machina_regs(arg):
    try:
        snap = runtime.read_regs_snapshot(arg)
        meta = "  ".join(f"{k}={v}" for k, v in snap.extra)
        gdb.write(f"[{snap.arch}] pc=0x{snap.pc:016x}  {meta}\n")
        gprs = snap.gprs
        for i in range(0, len(gprs), 2):
            n0, v0 = gprs[i]
            left = f"x{i:<2d} ({n0:<4s}) = 0x{v0:016x}"
            if snap.arch == "loongarch64":
                left = f"r{i:<2d} ({n0:<4s}) = 0x{v0:016x}"
            if i + 1 < len(gprs):
                n1, v1 = gprs[i + 1]
                prefix = "r" if snap.arch == "loongarch64" else "x"
                right = f"{prefix}{i + 1:<2d} ({n1:<4s}) = 0x{v1:016x}"
                gdb.write(f"  {left}    {right}\n")
            else:
                gdb.write(f"  {left}\n")
    except (gdb.error, IntrospectionError) as err:
        gdb_bridge.write_error(err)


def machina_csrs(arg):
    try:
        arch, rows = runtime.read_csrs_rows(arg)
        gdb.write(f"[{arch} CSRs]\n")
        gdb_bridge.write_table(
            (
                ("CSR", 10, "<"),
                ("VALUE", 18, "<"),
                ("DECODED", None, "<"),
            ),
            ((r.name, f"0x{r.value:016x}", r.decoded) for r in rows),
        )
    except (gdb.error, IntrospectionError) as err:
        gdb_bridge.write_error(err)


def machina_tlb(arg):
    try:
        arch, rows = runtime.read_tlb_rows(arg)
        gdb.write(f"[{arch} TLB] {len(rows)} valid entries\n")
        if not rows:
            return
        gdb_bridge.write_table(
            (
                ("SLOT", 4, ">"),
                ("VA_PAGE", 18, "<"),
                ("PERMS", 5, "<"),
                ("TARGET", None, "<"),
            ),
            ((r.slot, f"0x{r.va:016x}", r.perms, r.target) for r in rows),
        )
    except (gdb.error, IntrospectionError) as err:
        gdb_bridge.write_error(err)


def machina_pmp(arg):
    try:
        mseccfg, rows = runtime.read_pmp_rows(arg)
        if mseccfg is None:
            mseccfg_text = "mseccfg=unavailable"
        else:
            flags = []
            if mseccfg & 1:
                flags.append("MML")
            if mseccfg & 2:
                flags.append("MMWP")
            if mseccfg & 4:
                flags.append("RLB")
            fstr = ",".join(flags) if flags else "-"
            mseccfg_text = f"mseccfg=0x{mseccfg:x} [{fstr}]"
        gdb.write(
            f"[riscv64 PMP] {mseccfg_text} ({len(rows)} active)\n"
        )
        if not rows:
            return
        gdb_bridge.write_table(
            (
                ("IDX", 3, ">"),
                ("MODE", 5, "<"),
                ("PERMS", 5, "<"),
                ("START", 18, "<"),
                ("END", 18, "<"),
            ),
            (
                (
                    r.index,
                    r.mode,
                    r.perms,
                    "unavailable" if r.start is None else f"0x{r.start:016x}",
                    "unavailable" if r.end is None else f"0x{r.end:016x}",
                )
                for r in rows
            ),
        )
    except (gdb.error, IntrospectionError) as err:
        gdb_bridge.write_error(err)


def machina_ptwalk(arg):
    parts = arg.strip().split(None, 1)
    if not parts:
        gdb.write("Usage: machina-ptwalk <gva> [cpu_expr]\n")
        return
    try:
        gva = gdb_bridge.parse_int_arg(parts[0], "GVA")
        cpu_expr = parts[1] if len(parts) > 1 else ""
        satp, steps, gpa, reason = runtime.walk_riscv_page_table(gva, cpu_expr)
        gdb.write(
            f"GVA 0x{gva:016x}  satp=0x{satp:016x} "
            f"({runtime.decode_riscv_satp(satp)})\n"
        )
        if steps:
            gdb_bridge.write_table(
                (
                    ("LVL", 3, ">"),
                    ("PTE_PA", 18, "<"),
                    ("PTE", 18, "<"),
                    ("FLAGS", 8, "<"),
                    ("KIND", None, "<"),
                ),
                (
                    (
                        s.level,
                        f"0x{s.pte_addr:016x}",
                        f"0x{s.pte:016x}",
                        s.flags,
                        "LEAF" if s.leaf else "PTR",
                    )
                    for s in steps
                ),
            )
        if gpa is None:
            detail = reason or "page fault"
            gdb.write(f"Result: UNMAPPED ({detail})\n")
        else:
            gdb.write(f"Result: GPA 0x{gpa:016x}\n")
    except (ValueError, gdb.error, IntrospectionError) as err:
        gdb_bridge.write_error(err)


def machina_memmap(arg):
    try:
        rows = runtime.read_memmap_rows(arg)
        gdb_bridge.write_table(
            (
                ("START", 18, "<"),
                ("END", 18, "<"),
                ("SIZE", 12, ">"),
                ("KIND", 6, "<"),
                ("OFFSET", None, "<"),
            ),
            (
                (
                    f"0x{r.start:016x}",
                    f"0x{r.end:016x}",
                    _format_size(r.size),
                    r.kind,
                    f"0x{r.offset:x}",
                )
                for r in rows
            ),
        )
    except (gdb.error, IntrospectionError) as err:
        gdb_bridge.write_error(err)


def machina_tbs(arg):
    parts = arg.strip().split()
    expr = ""
    limit = 32
    if len(parts) == 1:
        try:
            limit = int(parts[0], 0)
        except ValueError:
            expr = parts[0]
    elif len(parts) >= 2:
        try:
            limit = int(parts[-1], 0)
            expr = " ".join(parts[:-1])
        except ValueError:
            expr = arg.strip()
    try:
        total, global_gen, rows = runtime.read_tbs_snapshot(expr, limit)
        gdb.write(
            f"[TbStore] total={total} global_gen={global_gen} "
            f"(showing {len(rows)})\n"
        )
        if not rows:
            return
        gdb_bridge.write_table(
            (
                ("IDX", 5, ">"),
                ("PC", 18, "<"),
                ("PHYS_PC", 18, "<"),
                ("SIZE", 5, ">"),
                ("INSNS", 5, ">"),
                ("FLAGS", 10, "<"),
                ("STATE", None, "<"),
            ),
            (
                (
                    r.index,
                    f"0x{r.pc:016x}",
                    f"0x{r.phys_pc:016x}",
                    r.size,
                    r.icount,
                    f"0x{r.flags:08x}",
                    r.state,
                )
                for r in rows
            ),
        )
    except (gdb.error, IntrospectionError) as err:
        gdb_bridge.write_error(err)


def machina_stats(arg):
    try:
        st = runtime.read_stats_snapshot(arg)
        total = st.jc_hit + st.ht_hit + st.translate
        pct = lambda n: 0.0 if total == 0 else (n * 100.0 / total)
        gdb.write(
            f"loop_iters: {st.loop_iters}\n"
            f"  jc_hit:    {st.jc_hit} ({pct(st.jc_hit):.1f}%)\n"
            f"  ht_hit:    {st.ht_hit} ({pct(st.ht_hit):.1f}%)\n"
            f"  translate: {st.translate} ({pct(st.translate):.1f}%)\n"
            f"  chain[0]:  {st.chain0}  chain[1]: {st.chain1}  "
            f"nochain: {st.nochain}  real_exit: {st.real_exit}\n"
            f"  patched:   {st.patched}  already: {st.already}  "
            f"hint_used: {st.hint_used}\n"
        )
    except (gdb.error, IntrospectionError) as err:
        gdb_bridge.write_error(err)


def machina_devices(arg):
    try:
        board, rows = runtime.read_devices_rows(arg)
        gdb.write(f"[Machine] board={board} ({len(rows)} instances)\n")
        gdb_bridge.write_table(
            (
                ("IDX", 4, ">"),
                ("NODE", 5, ">"),
                ("DRIVER", None, "<"),
            ),
            ((r.index, r.node_id, r.type_name) for r in rows),
        )
    except (gdb.error, IntrospectionError) as err:
        gdb_bridge.write_error(err)


def machina_ir(arg):
    try:
        rows = runtime.read_ir_rows(arg)
        gdb.write(f"[TCG IR] {len(rows)} ops\n")
        gdb_bridge.write_table(
            (
                ("IDX", 4, ">"),
                ("OPCODE", 14, "<"),
                ("TYPE", 5, "<"),
                ("ARGS", None, "<"),
            ),
            ((r.index, r.opcode, r.op_type, r.args) for r in rows),
        )
    except (gdb.error, IntrospectionError) as err:
        gdb_bridge.write_error(err)


def register():
    gdb_bridge.Command("machina-connect", machina_connect)
    gdb_bridge.Command("machina-regs", machina_regs)
    gdb_bridge.Command("machina-csrs", machina_csrs)
    gdb_bridge.Command("machina-tlb", machina_tlb)
    gdb_bridge.Command("machina-pmp", machina_pmp)
    gdb_bridge.Command("machina-ptwalk", machina_ptwalk)
    gdb_bridge.Command("machina-memmap", machina_memmap)
    gdb_bridge.Command("machina-tbs", machina_tbs)
    gdb_bridge.Command("machina-stats", machina_stats)
    gdb_bridge.Command("machina-devices", machina_devices)
    gdb_bridge.Command("machina-ir", machina_ir)
