# Single source of truth for Machina Rust layout knowledge and arch constants.
# Update coupled Rust definitions whenever entries here change.

# Crate prefixes
CRATE_CORE = "machina_core"
CRATE_MEMORY = "machina_memory"
CRATE_ACCEL = "machina_accel"
CRATE_RISCV = "machina_guest_riscv"
CRATE_LOONGARCH = "machina_guest_loongarch"
CRATE_SYSTEM = "machina_system"
CRATE_PLATFORM = "machina_platform"

# COUPLED -> guest/riscv/src/riscv/cpu.rs
RISCV_CPU_TYPE = f"{CRATE_RISCV}::riscv::cpu::RiscvCpu"
RISCV_FULL_SYSTEM_CPU_TYPE = f"{CRATE_SYSTEM}::cpus::FullSystemCpu"

# COUPLED -> guest/loongarch/src/loongarch/cpu.rs
LOONGARCH_CPU_TYPE = f"{CRATE_LOONGARCH}::loongarch::cpu::LoongArchCpu"
LOONGARCH_FULL_SYSTEM_CPU_TYPE = (
    f"{CRATE_SYSTEM}::loongarch_cpu::LoongArchFullSystemCpu"
)

# COUPLED -> memory/src/address_space.rs
ADDRESS_SPACE_TYPE = f"{CRATE_MEMORY}::address_space::AddressSpace"

# COUPLED -> accel/src/exec/tb_store.rs
TB_STORE_TYPE = f"{CRATE_ACCEL}::exec::tb_store::TbStore"

# COUPLED -> platform/src/machine.rs
MACHINE_TYPE = f"{CRATE_PLATFORM}::machine::Machine"

# COUPLED -> guest/riscv/src/riscv/mmu.rs
RISCV_TLB_SIZE = 256
RISCV_TLB_INVALID_TAG = (1 << 64) - 1
RISCV_TLB_MMIO_ADDEND = (1 << 64) - 1
RISCV_TLB_NOTDIRTY_BIT = 1 << 5

# COUPLED -> guest/loongarch/src/loongarch/mmu.rs
LOONGARCH_FAST_TLB_SIZE = 256
LOONGARCH_FAST_TLB_INVALID_TAG = (1 << 64) - 1
LOONGARCH_FAST_TLB_MMIO_ADDEND = (1 << 64) - 1

# COUPLED -> guest/riscv/src/riscv/pmp.rs
RISCV_PMP_COUNT = 16

# RISC-V GPR ABI names
RISCV_GPR_NAMES = (
    "zero", "ra", "sp", "gp", "tp", "t0", "t1", "t2",
    "s0", "s1", "a0", "a1", "a2", "a3", "a4", "a5",
    "a6", "a7", "s2", "s3", "s4", "s5", "s6", "s7",
    "s8", "s9", "s10", "s11", "t3", "t4", "t5", "t6",
)

# LoongArch GPR ABI names
LOONGARCH_GPR_NAMES = (
    "zero", "ra", "tp", "sp", "a0", "a1", "a2", "a3",
    "a4", "a5", "a6", "a7", "t0", "t1", "t2", "t3",
    "t4", "t5", "t6", "t7", "t8", "u0", "fp", "s0",
    "s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8",
)

RISCV_PRIV_NAMES = {
    0: "U",
    1: "S",
    3: "M",
}

RISCV_SATP_MODES = {
    0: "Bare",
    8: "Sv39",
    9: "Sv48",
    10: "Sv57",
}

RISCV_EXCEPTION_NAMES = {
    0: "InstructionMisaligned",
    1: "InstructionAccessFault",
    2: "IllegalInstruction",
    3: "Breakpoint",
    4: "LoadMisaligned",
    5: "LoadAccessFault",
    6: "StoreMisaligned",
    7: "StoreAccessFault",
    8: "EcallFromU",
    9: "EcallFromS",
    11: "EcallFromM",
    12: "InstructionPageFault",
    13: "LoadPageFault",
    15: "StorePageFault",
}

RISCV_INTERRUPT_NAMES = {
    1: "SSI",
    3: "MSI",
    5: "STI",
    7: "MTI",
    9: "SEI",
    11: "MEI",
    13: "LCOFI",
}

# COUPLED -> system/src/gdb_csr.rs
REMOTE_RISCV_CSRS = (
    "mstatus",
    "misa",
    "medeleg",
    "mideleg",
    "mie",
    "mtvec",
    "mcounteren",
    "mscratch",
    "mepc",
    "mcause",
    "mtval",
    "mip",
    "sstatus",
    "sie",
    "stvec",
    "scounteren",
    "sscratch",
    "sepc",
    "scause",
    "stval",
    "sip",
    "satp",
)

# Common local variable names inspected when a command takes no expression
AUTO_CPU_LOCALS = ("self", "fs", "cpu", "rv", "la", "sys")
AUTO_AS_LOCALS = ("self", "space", "address_space", "as_", "machine")
AUTO_TB_LOCALS = ("self", "shared", "env", "tb_store", "store")
AUTO_STATS_LOCALS = ("per_cpu", "env", "self", "stats")
AUTO_MACHINE_LOCALS = ("self", "machine")
AUTO_IR_LOCALS = ("ir", "ir_ctx", "ctx", "self")
