import os
import struct
import traceback

import gdb

from helper import runtime

checks = []


def check(name, cond, detail=""):
    checks.append((name, bool(cond), detail))


def check_registration():
    pp_out = gdb.execute("info pretty-printer", to_string=True)
    for needle in (
        "machina",
        "AtomicScalar",
        "GuestAddr",
        "DeviceRegs",
        "ParkingLotMutex",
        "ParkingLotRwLock",
        "ExitFlagSlot",
        "TlbEntry",
        "TranslationBlock",
    ):
        check(f"printer registered: {needle}", needle in pp_out, pp_out)

    for fn_name in (
        "machina_rv_cpu",
        "machina_la_cpu",
        "machina_as",
        "machina_flat_view",
        "machina_tb",
    ):
        out = gdb.execute(f"help function {fn_name}", to_string=True)
        check(f"convenience function registered: ${fn_name}", bool(out.strip()))

    ver_out = gdb.execute("machina-version", to_string=True)
    check("machina-version prints version", "Machina " in ver_out, ver_out)


def check_decoders():
    mstatus = (3 << 11) | (1 << 8) | (1 << 3) | (1 << 18) | (3 << 13)
    mstr = runtime.decode_riscv_mstatus(mstatus)
    check(
        "decode_riscv_mstatus decodes MPP/SPP/MIE/SUM/FS",
        all(tok in mstr for tok in ("MPP=M", "SPP=S", "FS=3", "MIE", "SUM")),
        mstr,
    )

    satp = (8 << 60) | (7 << 44) | 0x80002
    sstr = runtime.decode_riscv_satp(satp)
    check(
        "decode_riscv_satp decodes Sv39 asid and root",
        "Sv39" in sstr and "asid=7" in sstr and "root=0x80002000" in sstr,
        sstr,
    )

    check(
        "decode_riscv_cause decodes exception",
        runtime.decode_riscv_cause(13) == "LoadPageFault",
    )
    check(
        "decode_riscv_cause decodes interrupt",
        runtime.decode_riscv_cause((1 << 63) | 7) == "IRQ:MTI",
    )

    pmp_napot = runtime._decode_pmp_entry(0, 0x1F, 0x2000_0007, 0)
    check(
        "decode PMP NAPOT range",
        pmp_napot.mode == "NAPOT"
        and pmp_napot.perms == "RWX"
        and pmp_napot.start == 0x8000_0000
        and pmp_napot.end == 0x8000_0040,
        str(pmp_napot),
    )

    crmd = runtime.decode_loongarch_crmd(0x1C)
    check(
        "decode_loongarch_crmd decodes PLV/IE/DA/PG",
        crmd == "PLV=0 IE=1 DA=1 PG=1",
        crmd,
    )


def check_live_remote_guest():
    # `riscv64-ref -bios none` starts at MROM 0x1000 and jumps to RAM_BASE.
    gdb.execute("break *0x80000000", to_string=True)
    gdb.execute("continue", to_string=True)
    gdb.execute("delete breakpoints", to_string=True)

    # Step three real guest instructions at 0x80000000:
    #   0x80000000: addi a0, x0, 0x42
    #   0x80000004: addi a1, x0, 0x123
    #   0x80000008: csrrw x0, mscratch, a0
    gdb.execute("stepi", to_string=True)
    gdb.execute("stepi", to_string=True)
    gdb.execute("stepi", to_string=True)

    regs_out = gdb.execute("machina-regs", to_string=True)
    check(
        "machina-regs reports advanced pc=0x8000000c",
        "pc=0x000000008000000c" in regs_out,
        regs_out,
    )
    check(
        "machina-regs displays a0=0x42",
        "x10 (a0  ) = 0x0000000000000042" in regs_out,
        regs_out,
    )
    check(
        "machina-regs displays a1=0x123",
        "x11 (a1  ) = 0x0000000000000123" in regs_out,
        regs_out,
    )

    csrs_out = gdb.execute("machina-csrs", to_string=True)
    check(
        "machina-csrs displays decoded mstatus",
        "mstatus" in csrs_out and "MPP=" in csrs_out,
        csrs_out,
    )
    check(
        "machina-csrs displays updated mscratch=0x42",
        "mscratch" in csrs_out and "0x0000000000000042" in csrs_out,
        csrs_out,
    )

    # Install a real Sv39 page table in live guest RAM via RSP memory writes:
    #   L2 at 0x80002000 -> L1 at 0x80003000 -> L0 at 0x80004000
    #   VA 0x1000 (VPN2=0, VPN1=0, VPN0=1) -> PA 0x80000000 (V|R|W|X|A|D)
    inf = gdb.selected_inferior()
    l2_pa = 0x8000_2000
    l1_pa = 0x8000_3000
    l0_pa = 0x8000_4000
    pte_l2 = ((l1_pa >> 12) << 10) | 0x1
    pte_l1 = ((l0_pa >> 12) << 10) | 0x1
    pte_l0 = ((0x8000_0000 >> 12) << 10) | 0xCF
    inf.write_memory(l2_pa, struct.pack("<Q", pte_l2))
    inf.write_memory(l1_pa, struct.pack("<Q", pte_l1))
    inf.write_memory(l0_pa + 8, struct.pack("<Q", pte_l0))
    inf.write_memory(l0_pa + 9 * 8, struct.pack("<Q", 0))

    satp_val = (8 << 60) | (l2_pa >> 12)
    gdb.execute(f"set $satp = 0x{satp_val:x}", to_string=True)

    walk_ok = gdb.execute("machina-ptwalk 0x1234", to_string=True)
    check(
        "machina-ptwalk resolves Sv39 mapped VA 0x1234 -> 0x80000234",
        "Result: GPA 0x0000000080000234" in walk_ok and "LEAF" in walk_ok,
        walk_ok,
    )

    walk_miss = gdb.execute("machina-ptwalk 0x9000", to_string=True)
    check(
        "machina-ptwalk reports unmapped VA 0x9000",
        "Result: UNMAPPED" in walk_miss,
        walk_miss,
    )

    walk_noncanon = gdb.execute("machina-ptwalk 0x800000001234", to_string=True)
    check(
        "machina-ptwalk rejects non-canonical Sv39 VA 0x800000001234",
        "Result: UNMAPPED" in walk_noncanon and "non-canonical" in walk_noncanon,
        walk_noncanon,
    )

    # Install an invalid W=1, R=0 leaf PTE at VPN0=2 (VA 0x2000).
    pte_bad_rw = ((0x8000_0000 >> 12) << 10) | 0xC5  # V|W|A|D (R=0)
    inf.write_memory(l0_pa + 2 * 8, struct.pack("<Q", pte_bad_rw))
    walk_bad_rw = gdb.execute("machina-ptwalk 0x2000", to_string=True)
    check(
        "machina-ptwalk rejects invalid W=1/R=0 PTE",
        "Result: UNMAPPED" in walk_bad_rw and "W=1, R=0" in walk_bad_rw,
        walk_bad_rw,
    )

    # Install a misaligned 2 MiB superpage PTE at L1[1] (VA 0x200000) with PPN[0]=1.
    pte_misaligned_super = (((0x8000_1000 >> 12) << 10) | 0xCF)
    inf.write_memory(l1_pa + 1 * 8, struct.pack("<Q", pte_misaligned_super))
    walk_misaligned = gdb.execute("machina-ptwalk 0x200000", to_string=True)
    check(
        "machina-ptwalk rejects misaligned 2 MiB superpage PTE",
        "Result: UNMAPPED" in walk_misaligned and "misaligned superpage" in walk_misaligned,
        walk_misaligned,
    )

    # Test each reserved non-leaf PTE bit (U=0x10, A=0x40, D=0x80) separately.
    for slot, bit_name, flags in (
        (2, "U", 0x11),
        (3, "A", 0x41),
        (4, "D", 0x81),
    ):
        pte_bad = ((l0_pa >> 12) << 10) | flags
        inf.write_memory(l1_pa + slot * 8, struct.pack("<Q", pte_bad))
        va = slot * 0x200000
        walk_bad = gdb.execute(f"machina-ptwalk 0x{va:x}", to_string=True)
        check(
            f"machina-ptwalk rejects non-leaf PTE with {bit_name} bit set",
            "Result: UNMAPPED" in walk_bad and "D/A/U" in walk_bad,
            walk_bad,
        )

    # Install a level-0 non-leaf PTE (V=1, R=W=X=0) at L0[3] (VA 0x3000).
    pte_l0_nonleaf = ((0x8000_0000 >> 12) << 10) | 0x1
    inf.write_memory(l0_pa + 3 * 8, struct.pack("<Q", pte_l0_nonleaf))
    walk_l0_nonleaf = gdb.execute("machina-ptwalk 0x3000", to_string=True)
    check(
        "machina-ptwalk rejects non-leaf PTE at level 0",
        "Result: UNMAPPED" in walk_l0_nonleaf and "level 0" in walk_l0_nonleaf,
        walk_l0_nonleaf,
    )

    # Set pmpcfg2 entry 8 to NAPOT (0x18) where pmpaddr8 is not exposed by the
    # remote stub: machina-pmp must show entry 8 with both START and END
    # unavailable, not [0, 8).
    gdb.execute("set $pmpcfg2 = 0x18", to_string=True)
    pmp_out = gdb.execute("machina-pmp", to_string=True)
    entry8_lines = [
        line
        for line in pmp_out.splitlines()
        if line.strip().startswith("8 ") and "NAPOT" in line
    ]
    check(
        "machina-pmp marks unexposed remote mseccfg and pmpaddr8 unavailable",
        "mseccfg=unavailable" in pmp_out
        and len(entry8_lines) == 1
        and entry8_lines[0].count("unavailable") == 2
        and "0x0000000000000008" not in entry8_lines[0],
        pmp_out,
    )


def run_all():
    try:
        check_registration()
        check_decoders()
        check_live_remote_guest()

        passed = 0
        failed = 0
        for name, ok, detail in checks:
            if ok:
                passed += 1
                gdb.write(f"  [PASS] {name}\n")
            else:
                failed += 1
                gdb.write(f"  [FAIL] {name}\n")
                if detail:
                    gdb.write(f"         detail:\n{detail.strip()}\n")

        gdb.write(
            f"\nMachina GDB helper smoke summary: {passed} passed, {failed} failed\n"
        )
        if failed:
            gdb.execute("detach", to_string=True)
            gdb.execute("quit 1")
        marker = os.environ.get("MACHINA_SMOKE_OK")
        if marker:
            with open(marker, "w", encoding="utf-8") as f:
                f.write(f"{passed} passed\n")
        gdb.execute("detach")
        gdb.execute("quit 0")
    except BaseException:
        traceback.print_exc()
        try:
            gdb.execute("detach", to_string=True)
        except gdb.error:
            pass
        gdb.execute("quit 1")
