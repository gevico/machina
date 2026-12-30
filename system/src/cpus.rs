// FullSystemCpu: GuestCpu bridge for full-system emulation.
//
// Owns a RiscvCpu with guest_base set for JIT memory
// access. The machine's IRQ sinks update mip on a shared
// AtomicU64, which the exec loop polls via
// pending_interrupt().

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::Arc;

use machina_core::wfi::WfiWaker;

use crate::power::CpuPowerState;

use machina_accel::exec::{AtomicTbLock, AtomicTbLockGuard, SharedAtomicLock};
use machina_accel::ir::context::Context;
use machina_accel::ir::tb::{EXCP_RISCV_EBREAK, EXCP_RISCV_ECALL, EXCP_UNDEF};
use machina_accel::{ArchExitAction, GuestCpu};
use machina_gdbstub::handler::{GdbTarget, StopReason};
use machina_guest_riscv::riscv::cpu::RiscvCpu;
use machina_guest_riscv::riscv::csr::PrivLevel;
use machina_guest_riscv::riscv::exception::Exception;
use machina_guest_riscv::riscv::{RiscvDisasContext, RiscvTranslator};
use machina_guest_riscv::{DisasJumpType, TranslatorOps};

const NUM_GPRS: usize = 32;
const NUM_FPRS: usize = 32;
/// Total GDB registers: x0-x31 + pc + f0-f31 = 65.
const GDB_NUM_REGS: usize = NUM_GPRS + 1 + NUM_FPRS;
// RAM_BASE is no longer hardcoded here — it is passed
// as `ram_base` to FullSystemCpu::new by the board.
const MSTATUS_MPRV: u64 = 1 << 17;
const MSTATUS_MPP_MASK: u64 = 0x3 << 11;
const MSTATUS_MPP_SHIFT: u32 = 11;

unsafe fn acquire_cpu_atomic_lock(
    atomic_lock_ptr: u64,
) -> Option<AtomicTbLockGuard<'static>> {
    if atomic_lock_ptr == 0 {
        return None;
    }
    // SAFETY: `atomic_lock_ptr` is populated from an `Arc<AtomicTbLock>`
    // held by `FullSystemCpu`, which outlives every JIT helper call.
    let lock = &*(atomic_lock_ptr as *const AtomicTbLock);
    lock.lock_if_not_held()
}

#[inline]
unsafe fn cpu_atomic_lock_ref(
    atomic_lock_ptr: u64,
) -> Option<&'static AtomicTbLock> {
    if atomic_lock_ptr == 0 {
        None
    } else {
        // SAFETY: `atomic_lock_ptr` points to the live `AtomicTbLock` owned
        // by `FullSystemCpu` for the duration of helper execution.
        Some(&*(atomic_lock_ptr as *const AtomicTbLock))
    }
}

fn effective_data_priv(priv_level: PrivLevel, mstatus: u64) -> PrivLevel {
    if priv_level == PrivLevel::Machine && (mstatus & MSTATUS_MPRV) != 0 {
        return match (mstatus & MSTATUS_MPP_MASK) >> MSTATUS_MPP_SHIFT {
            0 => PrivLevel::User,
            1 => PrivLevel::Supervisor,
            _ => PrivLevel::Machine,
        };
    }
    priv_level
}

fn should_flush_data_tlb_on_status_write(csr_addr: u16) -> bool {
    use machina_guest_riscv::riscv::csr::{
        CSR_MENVCFG, CSR_MSECCFG, CSR_MSTATUS, CSR_SSTATUS,
    };
    matches!(
        csr_addr,
        CSR_MSTATUS | CSR_SSTATUS | CSR_MENVCFG | CSR_MSECCFG
    )
}

fn writes_instret_counter(csr_addr: u16, funct3: u32, rs1_idx: usize) -> bool {
    use machina_guest_riscv::riscv::csr::{CSR_INSTRET, CSR_MINSTRET};
    const CSR_MINSTRETH: u16 = 0xB82;

    let writes = match funct3 {
        1 | 5 => true,
        2 | 3 | 6 | 7 => rs1_idx != 0,
        _ => false,
    };
    writes && matches!(csr_addr, CSR_INSTRET | CSR_MINSTRET | CSR_MINSTRETH)
}

/// Compute the byte offset of the TLB Box pointer from
/// the start of RiscvCpu (env pointer). Used by the JIT
/// to emit inline TLB lookups.
pub fn tlb_ptr_offset() -> usize {
    let dummy = RiscvCpu::new();
    let base = &dummy as *const RiscvCpu as usize;
    let field = &dummy.mmu.tlb as *const _ as usize;
    let offset = field - base;
    // Verify: loading from [env + offset] should yield
    // the pointer to the TlbEntry array.
    let env_ptr = &dummy as *const RiscvCpu as *const u8;
    let loaded = unsafe { *(env_ptr.add(offset) as *const usize) };
    let actual = &*dummy.mmu.tlb as *const _ as usize;
    debug_assert_eq!(loaded, actual, "TLB Box ptr offset mismatch");
    offset
}

/// Re-export TLB layout constants for JIT configuration.
pub use machina_guest_riscv::riscv::mmu::tlb_offsets;
pub use machina_guest_riscv::riscv::mmu::TLB_SIZE;

/// Compute the byte offset of `mem_fault_cause` within
/// RiscvCpu. Used by the JIT to check for helper faults.
pub fn fault_cause_offset() -> usize {
    let dummy = RiscvCpu::new();
    let base = &dummy as *const RiscvCpu as usize;
    let field = &dummy.mem_fault_cause as *const u64 as usize;
    field - base
}

/// Byte offset of `neg_align` within RiscvCpu.
pub fn neg_align_offset() -> i32 {
    machina_guest_riscv::riscv::cpu::NEG_ALIGN_OFFSET as i32
}

/// Byte offset of `fault_pc` within RiscvCpu.
pub fn fault_pc_offset() -> usize {
    let dummy = RiscvCpu::new();
    let base = &dummy as *const RiscvCpu as usize;
    let field = &dummy.fault_pc as *const u64 as usize;
    let off = field - base;
    // Verify no overlap with adjacent fields.
    let fc_off = fault_cause_offset();
    debug_assert!(off.abs_diff(fc_off) >= 8, "fault_pc overlaps fault_cause",);
    off
}

/// Last translated TB PC for crash diagnosis.
pub static LAST_TB_PC: AtomicU64 = AtomicU64::new(0);

/// Shared mip register for IRQ delivery from devices.
pub type SharedMip = Arc<AtomicU64>;

pub fn new_shared_mip() -> SharedMip {
    Arc::new(AtomicU64::new(0))
}

/// Full-system CPU wrapper bridging RiscvCpu to the
/// execution loop via the GuestCpu trait.
pub struct FullSystemCpu {
    pub cpu: RiscvCpu,
    ram_ptr: *const u8,
    ram_size: u64,
    mrom_ptr: *const u8,
    mrom_base: u64,
    mrom_size: u64,
    shared_mip: SharedMip,
    wfi_waker: Arc<WfiWaker>,
    stop_flag: Arc<AtomicBool>,
    run_gate: Option<Arc<AtomicBool>>,
    power_state: Arc<CpuPowerState>,
    monitor_state: Option<Arc<machina_core::monitor::MonitorState>>,
    gdb_state: Option<Arc<crate::gdb::GdbState>>,
    gdb_cpu_idx: usize,
    exit_guard: Arc<std::sync::Mutex<usize>>,
    // HTIF tohost: offset within RAM to poll for exit.
    htif_tohost_off: Option<u64>,
    htif_exit_code: Arc<AtomicU64>,
    /// When true, MTI from the timer is converted to STIP
    /// in handle_interrupt so S-mode sees STI instead of
    /// a raw M-mode timer interrupt.  Set by builtin mode.
    pub builtin_mode: bool,
    instret_write_suppression: bool,
    atomic_lock: Option<SharedAtomicLock>,
    code_pages_registry:
        Option<Arc<machina_accel::exec::consistency::CodePageRegistry>>,
    last_res_epoch: u64,
    registered_cpu_addr: u64,
    peer_waker_handle: Option<Arc<dyn Fn() + Send + Sync>>,
    timebase_hz: u64,
}

impl Drop for FullSystemCpu {
    fn drop(&mut self) {
        self.clear_cpu_reservation();
        *self.exit_guard.lock().expect("exit_guard lock") = 0;
    }
}

// SAFETY: ram_ptr points to mmap'd memory owned by
// Arc<RamBlock> that outlives FullSystemCpu.
unsafe impl Send for FullSystemCpu {}

impl FullSystemCpu {
    /// Create a full-system CPU bridge.
    ///
    /// # Safety
    /// `ram_ptr` must point to valid mmap'd memory of
    /// `ram_size` bytes backing guest RAM at `ram_base`.
    /// `as_ptr` must point to an AddressSpace that
    /// outlives FullSystemCpu.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn new(
        mut cpu: RiscvCpu,
        ram_ptr: *const u8,
        ram_base: u64,
        ram_size: u64,
        shared_mip: SharedMip,
        wfi_waker: Arc<WfiWaker>,
        as_ptr: *const machina_memory::address_space::AddressSpace,
        stop_flag: Arc<AtomicBool>,
    ) -> Self {
        cpu.guest_base =
            (ram_ptr as usize).wrapping_sub(ram_base as usize) as u64;
        cpu.as_ptr = as_ptr as u64;
        cpu.ram_base = ram_base;
        cpu.ram_end = ram_base + ram_size;
        Self {
            cpu,
            ram_ptr,
            ram_size,
            mrom_ptr: std::ptr::null(),
            mrom_base: 0,
            mrom_size: 0,
            shared_mip,
            wfi_waker,
            stop_flag,
            run_gate: None,
            power_state: Arc::new(CpuPowerState::new_powered_on()),
            monitor_state: None,
            gdb_state: None,
            gdb_cpu_idx: 0,
            exit_guard: Arc::new(std::sync::Mutex::new(0)),
            htif_tohost_off: None,
            htif_exit_code: Arc::new(AtomicU64::new(0)),
            builtin_mode: false,
            instret_write_suppression: false,
            atomic_lock: None,
            code_pages_registry: None,
            last_res_epoch: 0,
            registered_cpu_addr: 0,
            peer_waker_handle: None,
            timebase_hz: 10_000_000,
        }
    }

    /// Configure HTIF tohost polling address (GPA).
    /// The address must be 8-byte aligned and lie completely within RAM.
    pub fn set_htif_tohost(&mut self, gpa: u64) {
        let Some(off) = gpa.checked_sub(self.cpu.ram_base) else {
            return;
        };
        if off.is_multiple_of(8)
            && off.checked_add(8).is_some_and(|end| end <= self.ram_size)
        {
            self.htif_tohost_off = Some(off);
        }
    }

    /// Return a clone of the HTIF exit code atomic.
    /// Value 0 = not exited.  1 = pass.
    /// Other (test_num << 1 | 1) = fail.
    pub fn htif_exit_code(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.htif_exit_code)
    }

    /// Set code-page bitmap pointer for store helper.
    pub fn set_code_pages(
        &mut self,
        ptr: *const std::sync::atomic::AtomicU8,
        len: usize,
    ) {
        self.cpu.code_pages_ptr = ptr as u64;
        self.cpu.code_pages_len = len as u64;
    }

    /// Attach the shared platform [`CodePageRegistry`] for both lock-free
    /// below-4 GiB bitmap checks and above-4 GiB high-page SMC tracking.
    pub fn set_code_pages_registry(
        &mut self,
        registry: Arc<machina_accel::exec::consistency::CodePageRegistry>,
    ) {
        self.cpu.code_pages_ptr = registry.bitmap_ptr() as u64;
        self.cpu.code_pages_len = registry.bitmap_len() as u64;
        self.cpu.code_pages_registry_ptr = Arc::as_ptr(&registry) as u64;
        self.code_pages_registry = Some(registry);
    }

    /// Attach the platform-wide shared atomic lock so direct helper
    /// invocations serialize with all engines sharing this lock.
    pub fn set_atomic_lock(&mut self, lock: SharedAtomicLock) {
        self.cpu.atomic_lock_ptr = Arc::as_ptr(&lock) as u64;
        self.last_res_epoch = lock.reservation_epoch();
        self.registered_cpu_addr = 0;
        self.peer_waker_handle = None;
        self.atomic_lock = Some(lock);
    }

    /// Register this CPU's exit-request callback with the shared atomic lock
    /// using its current pinned address so sibling-hart LR reservations break
    /// direct `goto_tb` chains and flush writable TLB tags.
    pub fn register_atomic_peer_waker(&mut self) {
        let cur_addr = &self.cpu as *const RiscvCpu as u64;
        if self.registered_cpu_addr == cur_addr {
            return;
        }
        let Some(lock) = self.atomic_lock.as_ref().map(Arc::clone) else {
            return;
        };
        let waker = self.exit_request_handle();
        lock.register_peer_waker(cur_addr, Arc::downgrade(&waker));
        self.peer_waker_handle = Some(waker);
        self.registered_cpu_addr = cur_addr;
    }

    /// Set the timebase frequency in Hz used to compute Sstc WFI deadlines.
    pub fn set_timebase_hz(&mut self, hz: u64) {
        if hz > 0 {
            self.timebase_hz = hz;
        }
    }

    /// Attach monitor state for pause/resume control.
    pub fn set_monitor_state(
        &mut self,
        ms: Arc<machina_core::monitor::MonitorState>,
    ) {
        self.monitor_state = Some(ms);
    }

    /// Attach GDB state for debug control.
    pub fn set_gdb_state(&mut self, gs: Arc<crate::gdb::GdbState>) {
        self.gdb_state = Some(gs);
    }

    /// Set the global 0-indexed CPU slot used in [`crate::gdb::GdbState`]
    /// snapshots and register restores.
    pub fn set_gdb_cpu_idx(&mut self, idx: usize) {
        self.gdb_cpu_idx = idx;
    }

    /// Install or clear the transient run gate used by `CpuManager` for
    /// `BufferFull` TB flush barriers.
    pub fn set_run_gate(&mut self, run_gate: Option<Arc<AtomicBool>>) {
        self.run_gate = run_gate;
    }

    /// Replace the per-vCPU power state (for example, to start powered off).
    pub fn set_power_state(&mut self, power_state: Arc<CpuPowerState>) {
        self.power_state = power_state;
    }

    /// Return a shareable handle to this vCPU's power state.
    pub fn power_state(&self) -> Arc<CpuPowerState> {
        Arc::clone(&self.power_state)
    }

    /// Apply a fresh power-on entry PC (and optional SBI HSM opaque argument)
    /// before re-entering the exec loop.
    pub(crate) fn apply_power_on_entry(
        &mut self,
        entry_pc: u64,
        opaque: Option<u64>,
    ) {
        self.cpu.pc = entry_pc;
        self.cpu.halted.store(false, Ordering::Relaxed);
        self.cpu.mem_fault_cause = 0;
        self.cpu.mem_fault_tval = 0;
        self.cpu.fault_pc = 0;
        if let Some(arg) = opaque {
            // SBI HSM HART_START entry contract: S-mode, satp=0, sstatus.SIE=0,
            // a0=hartid, a1=opaque, with open PMP and delegated traps in
            // builtin SBI mode.
            self.cpu.set_priv(PrivLevel::Machine);
            self.cpu.csr.satp = 0;
            self.cpu.mmu.set_satp(0);
            self.cpu.csr.mstatus &= !(1u64 << 1);
            if self.builtin_mode {
                for (addr, val) in [
                    (0x3A0u16, 0x1Fu64),
                    (0x3B0u16, u64::MAX),
                    (0x302u16, 0xB1FFu64),
                    (0x303u16, 0x0222u64),
                    (0x304u16, 1u64 << 7),
                ] {
                    let _ = self.cpu.try_csr_write(addr, val);
                }
                self.cpu
                    .pmp
                    .sync_from_csr(&self.cpu.csr.pmpcfg, &self.cpu.csr.pmpaddr);
            }
            self.cpu.gpr[10] = self.cpu.csr.hart_id;
            self.cpu.gpr[11] = arg;
            self.cpu.set_priv(PrivLevel::Supervisor);
        }
        self.cpu.mmu.flush();
    }

    fn run_gate_open(&self) -> bool {
        self.run_gate
            .as_ref()
            .is_none_or(|gate| gate.load(Ordering::Acquire))
    }

    fn should_exit_control(&self) -> bool {
        !self.stop_flag.load(Ordering::Acquire)
            || !self.run_gate_open()
            || !self.power_state.should_run()
    }

    /// Compute effective `mip` incorporating shared device IRQs and Sstc STIP.
    fn effective_mip(&self) -> u64 {
        let mut dev_mip = self.shared_mip.load(Ordering::Relaxed);
        // In builtin mode, treat MTIP (bit 7) as STIP
        // (bit 5) so the mie gate opens for S-mode guests.
        if self.builtin_mode && dev_mip & (1 << 7) != 0 {
            dev_mip = (dev_mip & !(1u64 << 7)) | (1u64 << 5);
        }
        let mut mip = self.cpu.csr.mip | dev_mip;
        if self.cpu.csr.sstc_active(self.cpu.profile()) {
            if self.read_time_mmio() >= self.cpu.csr.stimecmp {
                mip |= 1u64 << 5;
            } else {
                mip &= !(1u64 << 5);
            }
        }
        mip
    }

    fn clear_cpu_reservation(&self) {
        if let Some(ref lock) = self.atomic_lock {
            let key = &self.cpu as *const RiscvCpu as u64;
            lock.clear_reservation(key);
        }
    }

    /// Flush writable TLB tags whenever any hart has installed a new LR
    /// reservation so subsequent stores route through the reservation-aware
    /// store helper.
    fn sync_reservation_tlb(&mut self) {
        self.register_atomic_peer_waker();
        if let Some(ref lock) = self.atomic_lock {
            let epoch = lock.reservation_epoch();
            if epoch != self.last_res_epoch {
                self.last_res_epoch = epoch;
                self.cpu.mmu.flush_write_tags();
            }
        }
    }

    /// Synchronize `WfiWaker`'s supervisor Sstc timer deadline with `stimecmp`
    /// without clobbering the machine ACLINT `mtimecmp` deadline.
    pub fn sync_sstc_wfi_deadline(&self) {
        if !self.cpu.csr.sstc_active(self.cpu.profile())
            || (self.cpu.csr.mie & (1u64 << 5)) == 0
        {
            self.wfi_waker.clear_sstc_deadline();
            return;
        }
        let now_ticks = self.read_time_mmio();
        if now_ticks >= self.cpu.csr.stimecmp {
            self.wfi_waker.clear_sstc_deadline();
            self.wfi_waker.wake();
            return;
        }
        let delta_ticks = self.cpu.csr.stimecmp - now_ticks;
        let nanos = (u128::from(delta_ticks) * 1_000_000_000u128)
            / u128::from(self.timebase_hz.max(1));
        let capped = nanos.min(u128::from(u64::MAX / 2)) as u64;
        let dur = std::time::Duration::from_nanos(capped.max(1));
        if let Some(deadline) = std::time::Instant::now().checked_add(dur) {
            self.wfi_waker.set_sstc_deadline(deadline);
        }
    }

    /// Read the board-configured time CSR source via MMIO.
    fn read_time_mmio(&self) -> u64 {
        let addr = self.cpu.time_mmio_addr;
        if addr == 0 {
            return 0;
        }
        let asp = self.cpu.as_ptr;
        if asp == 0 {
            return 0;
        }
        unsafe {
            let as_ = &*(asp as *const AddressSpace);
            as_.read(GPA::new(addr), 8)
        }
    }

    /// Resolve a physical address to (host_ptr, base, size)
    /// for instruction fetch.
    fn resolve_fetch_region(&self, pa: u64) -> (*const u8, u64, u64) {
        let ram_off = pa.wrapping_sub(self.cpu.ram_base);
        if ram_off < self.ram_size {
            return (self.ram_ptr, self.cpu.ram_base, self.ram_size);
        }
        if !self.mrom_ptr.is_null() {
            let mrom_off = pa.wrapping_sub(self.mrom_base);
            if mrom_off < self.mrom_size {
                return (self.mrom_ptr, self.mrom_base, self.mrom_size);
            }
        }
        if self.cpu.as_ptr != 0 {
            // SAFETY: `as_ptr` is valid for the lifetime of `FullSystemCpu`.
            let as_ = unsafe { &*(self.cpu.as_ptr as *const AddressSpace) };
            if let Some(win) = as_.host_window(GPA::new(pa), 2) {
                return win;
            }
        }
        (std::ptr::null(), 0, 0)
    }

    /// Register MROM region for instruction fetch.
    pub fn set_mrom(&mut self, ptr: *const u8, base: u64, size: u64) {
        self.mrom_ptr = ptr;
        self.mrom_base = base;
        self.mrom_size = size;
    }

    /// Translate a virtual PC to physical address for
    /// instruction fetch. Returns u64::MAX on fault
    /// (fault cause is latched).
    fn translate_pc(&mut self, vpc: u64) -> u64 {
        // M-mode always uses BARE (physical addressing),
        // regardless of satp setting.
        let mode = if self.cpu.priv_level == PrivLevel::Machine {
            0
        } else {
            self.cpu.mmu.satp_mode()
        };
        if mode == 0 {
            // BARE mode: VA == PA. PMP check for execute.
            use machina_guest_riscv::riscv::mmu::AccessType;
            match self.cpu.pmp.check_access(
                vpc,
                2, // minimum fetch size
                AccessType::Execute,
                self.cpu.priv_level,
            ) {
                Ok(()) => vpc,
                Err(_) => {
                    self.cpu.mem_fault_cause = 1;
                    self.cpu.mem_fault_tval = vpc;
                    u64::MAX
                }
            }
        } else {
            // Sv39: translate via MMU.
            use machina_guest_riscv::riscv::mmu::AccessType;
            let priv_level = self.cpu.priv_level;
            let mstatus = self.cpu.csr.mstatus;
            let cpu_ptr = &mut self.cpu as *mut RiscvCpu;
            let mem_read =
                |pa: u64| -> u64 { unsafe { read_phys(cpu_ptr, pa) } };
            let mut mem_cas = |pa: u64, old_pte: u64, new_pte: u64| -> bool {
                unsafe { write_phys_pte_cas(cpu_ptr, pa, old_pte, new_pte) }
            };
            let pmp = unsafe { &(*cpu_ptr).pmp };
            match self.cpu.mmu.translate_miss_cas(
                vpc,
                AccessType::Execute,
                priv_level,
                mstatus,
                2,
                Some(pmp),
                &mem_read,
                &mut mem_cas,
            ) {
                Ok(pa) => {
                    // Fill TLB addend for data accesses on
                    // the same page (code shares TLB entry).
                    let ram_end = self.cpu.ram_end;
                    let gb = self.cpu.guest_base as usize;
                    let addend = if pa >= self.cpu.ram_base && pa < ram_end {
                        let gva_page =
                            vpc & machina_guest_riscv::riscv::mmu::PAGE_MASK;
                        let pa_page =
                            pa & machina_guest_riscv::riscv::mmu::PAGE_MASK;
                        gb.wrapping_add(pa_page as usize)
                            .wrapping_sub(gva_page as usize)
                    } else {
                        TLB_MMIO_ADDEND
                    };
                    self.cpu.mmu.fill_addend(vpc, addend);
                    // SAFETY: `self.cpu` is exclusively borrowed and any
                    // configured atomic-lock/code-page pointers remain live
                    // for the lifetime of `FullSystemCpu`.
                    unsafe {
                        protect_tlb_write_tag(&mut self.cpu, vpc, pa);
                    }
                    pa
                }
                Err(e) => {
                    self.cpu.mem_fault_cause = match e {
                        Exception::InstructionPageFault => 12,
                        Exception::InstructionAccessFault => 1,
                        _ => 12,
                    };
                    self.cpu.mem_fault_tval = vpc;
                    u64::MAX
                }
            }
        }
    }

    /// Return the raw address of neg_align for ACLINT
    /// timer interrupt exit-request signalling.
    pub fn neg_align_ptr(&self) -> u64 {
        &self.cpu.neg_align as *const std::sync::atomic::AtomicI32 as u64
    }

    /// Return a shareable callback that safely requests an exec-loop exit.
    ///
    /// Guards the `neg_align` pointer behind a mutex cleared in `Drop` so
    /// invoking the callback after CPU teardown is a safe no-op.
    pub fn exit_request_handle(&self) -> Arc<dyn Fn() + Send + Sync> {
        let ptr = self.neg_align_ptr() as usize;
        *self.exit_guard.lock().expect("exit_guard lock") = ptr;
        let guard = Arc::clone(&self.exit_guard);
        Arc::new(move || {
            let locked = guard.lock().expect("exit_guard lock");
            let addr = *locked;
            if addr != 0 {
                // SAFETY: `addr` points to `FullSystemCpu::cpu.neg_align` and
                // is zeroed under this same mutex in `FullSystemCpu::drop`
                // before the CPU storage is freed.
                let neg_align = unsafe { &*(addr as *const AtomicI32) };
                neg_align.store(-1, Ordering::SeqCst);
            }
        })
    }

    pub fn shared_mip(&self) -> SharedMip {
        self.shared_mip.clone()
    }

    pub fn wfi_waker(&self) -> Arc<WfiWaker> {
        self.wfi_waker.clone()
    }

    /// Fetch a 32-bit instruction at the current PC,
    /// going through MMU translation. Returns 0 on
    /// failure.
    pub fn fetch_insn_at_pc(&mut self) -> u32 {
        let pc = self.cpu.pc;
        let saved_fc = self.cpu.mem_fault_cause;
        let saved_ft = self.cpu.mem_fault_tval;
        let saved_fp = self.cpu.fault_pc;
        let phys_pc = self.translate_pc(pc);
        if phys_pc == u64::MAX {
            self.cpu.mem_fault_cause = saved_fc;
            self.cpu.mem_fault_tval = saved_ft;
            self.cpu.fault_pc = saved_fp;
            return 0;
        }
        self.cpu.mem_fault_cause = saved_fc;
        self.cpu.mem_fault_tval = saved_ft;
        self.cpu.fault_pc = saved_fp;
        let (rp, rb, rs) = self.resolve_fetch_region(phys_pc);
        let off = phys_pc.wrapping_sub(rb);
        if rp.is_null() || off.saturating_add(4) > rs {
            return 0;
        }
        unsafe {
            let ptr = rp.add(off as usize);
            std::ptr::read_unaligned(ptr as *const u32)
        }
    }

    /// Return encoded RVV fast-path SEW (`1=8b, 2=16b, 3=32b, 4=64b`) when
    /// `VS != Off`, `VLEN == 128`, `LMUL == 1`, `vstart == 0`, `!vill`, and
    /// `vl == VLMAX`; otherwise `0`.
    fn rvv_fast_sew_code(&self) -> u32 {
        let cfg = &self.cpu.profile.cfg;
        if !cfg.has_vector() || cfg.effective_vlen() != 128 {
            return 0;
        }
        let vs = (self.cpu.csr.mstatus >> 9) & 3;
        if vs == 0 || self.cpu.csr.vstart != 0 {
            return 0;
        }
        let vtype = self.cpu.csr.vtype;
        if (vtype >> 63) != 0 || (vtype & !0xff) != 0 || (vtype & 0x7) != 0 {
            return 0;
        }
        let vsew = ((vtype >> 3) & 0x7) as u32;
        if vsew > 3 {
            return 0;
        }
        let sew_bits = 8usize << vsew;
        if sew_bits > cfg.effective_elen() {
            return 0;
        }
        let vlmax = (128 / sew_bits) as u64;
        if self.cpu.csr.vl != vlmax {
            return 0;
        }
        vsew + 1
    }
}

impl GuestCpu for FullSystemCpu {
    type IrContext = Context;

    fn get_pc(&self) -> u64 {
        self.cpu.pc
    }

    fn get_flags(&self) -> u32 {
        let priv_bits = self.cpu.priv_level as u32;
        let fs = ((self.cpu.csr.mstatus >> 13) & 3) as u32;
        let vs = ((self.cpu.csr.mstatus >> 9) & 3) as u32;
        let frm = (self.cpu.frm & 7) as u32;
        let rvv_fast = self.rvv_fast_sew_code();
        let state_bits =
            (fs << 22) | (vs << 24) | (frm << 26) | (rvv_fast << 29);
        let satp = self.cpu.mmu.get_satp();
        let satp_mode = (satp >> 60) as u32 & 0xF;
        if satp_mode == 0 {
            // BARE mode: no address space tagging.
            return priv_bits | state_bits;
        }
        // Sv39+: include page-table root PPN hash to
        // distinguish TBs from different address spaces.
        // This avoids global TB invalidation on satp
        // writes / sfence.vma (matches QEMU behavior).
        let ppn = satp as u32;
        let ppn_hash = (ppn ^ (ppn >> 16)) & 0xFFFF;
        priv_bits | (satp_mode << 2) | (ppn_hash << 6) | state_bits
    }

    fn gen_code(&mut self, ir: &mut Context, pc: u64, max_insns: u32) -> u32 {
        LAST_TB_PC.store(pc, Ordering::Relaxed);
        self.sync_reservation_tlb();

        // Clear fault_pc so fetch faults don't inherit
        // a stale value from a prior data instruction.
        self.cpu.fault_pc = 0;

        // Translate virtual PC to physical PC via MMU.
        let phys_pc = self.translate_pc(pc);
        if phys_pc == u64::MAX {
            // Fetch fault — latched in mem_fault_cause.
            return 0;
        }

        // Store phys_pc for the exec loop to record in TB.
        self.cpu.last_phys_pc = phys_pc;

        // Resolve phys_pc to host pointer and region size.
        let (region_ptr, region_base, region_size) =
            self.resolve_fetch_region(phys_pc);
        if region_ptr.is_null() {
            self.cpu.mem_fault_cause = 1;
            self.cpu.mem_fault_tval = pc;
            return 0;
        }
        let phys_offset = phys_pc.wrapping_sub(region_base);

        // TB must not cross physical page boundary
        // (AC-10). Limit avail to remaining bytes in
        // the current 4K page.
        let page_remain = 4096 - (phys_pc & 0xFFF);
        let avail_bytes = page_remain.min(region_size - phys_offset);
        // Allow 2-byte (compressed) instructions.
        let avail = avail_bytes / 2;
        let limit = max_insns.min(avail as u32);
        if limit == 0 {
            return 0;
        }

        // Use phys_pc-based pointer for instruction fetch.
        let base = (region_ptr as usize).wrapping_sub(region_base as usize)
            as *const u8;
        let base = (base as usize)
            .wrapping_add(phys_pc as usize)
            .wrapping_sub(pc as usize) as *const u8;

        // AC-11: Pre-fetch cross-page 32-bit instruction.
        // When the page has an odd number of halfwords
        // (page_remain % 4 == 2), the last 2 bytes might
        // be the first half of a 32-bit instruction.
        let cross_page = if page_remain % 4 == 2 {
            let boundary_pa = phys_pc + page_remain - 2;
            let boundary_off = boundary_pa.wrapping_sub(region_base);
            if boundary_off < region_size {
                let lo = unsafe {
                    let p = region_ptr.add(boundary_off as usize);
                    (p as *const u16).read_unaligned()
                };
                let is_32bit = (lo & 0x3) == 0x3 && ((lo >> 2) & 0x7) != 0x7;
                if is_32bit {
                    let next_vpc = pc + page_remain;
                    let sfc = self.cpu.mem_fault_cause;
                    let sft = self.cpu.mem_fault_tval;
                    let sfp = self.cpu.fault_pc;
                    let next_phys = self.translate_pc(next_vpc);
                    if next_phys == u64::MAX {
                        0u32
                    } else {
                        self.cpu.mem_fault_cause = sfc;
                        self.cpu.mem_fault_tval = sft;
                        self.cpu.fault_pc = sfp;
                        let (np, nb, ns) = self.resolve_fetch_region(next_phys);
                        let noff = next_phys.wrapping_sub(nb);
                        if np.is_null() || noff >= ns {
                            self.cpu.mem_fault_cause = 1;
                            self.cpu.mem_fault_tval = pc + page_remain;
                            0u32
                        } else {
                            let hi = unsafe {
                                let p = np.add(noff as usize);
                                (p as *const u16).read_unaligned()
                            };
                            (lo as u32) | ((hi as u32) << 16)
                        }
                    }
                } else {
                    0u32
                }
            } else {
                0u32
            }
        } else {
            0u32
        };

        // If page B fetch failed, a fault is latched
        // (mem_fault_cause != 0). Return immediately
        // to prevent the translator from falling back
        // to raw pointer fetch_insn32().
        if self.cpu.mem_fault_cause != 0 {
            return 0;
        }

        // Ensure writes to the translated physical code page(s) route through
        // the store helper for self-modifying code tracking in fast-tag mode.
        self.cpu
            .mmu
            .mark_phys_page_notdirty(self.cpu.last_phys_pc >> 12);

        let cfg = self.cpu.profile().cfg;

        // The virtual PC of the boundary instruction
        // (last 2 bytes of page A).
        let xpage_pc = if cross_page != 0 {
            pc + page_remain - 2
        } else {
            0
        };

        let tb_fs = Some(((self.cpu.csr.mstatus >> 13) & 3) as u8);
        let tb_vs = Some(((self.cpu.csr.mstatus >> 9) & 3) as u8);
        let tb_frm = Some((self.cpu.frm & 7) as u8);
        let tb_rvv_fast_sew = self.rvv_fast_sew_code() as u8;
        let use_native_fp = cfg!(target_arch = "aarch64");
        let use_native_rvv = cfg!(target_arch = "aarch64");

        if ir.nb_globals() == 0 {
            let mut d = RiscvDisasContext::new(pc, base, cfg);
            d.lr_helper = machina_lr_op as *const () as u64;
            d.sc_helper = machina_sc_op as *const () as u64;
            d.amo_helper = machina_amo_op as *const () as u64;
            d.amocas_helper = machina_amocas_op as *const () as u64;
            d.cbo_helper = machina_cbo_op as *const () as u64;
            d.vmem_helper = machina_rvv_mem as *const () as u64;
            d.jmp_cache_offset = if max_insns > 1 && self.gdb_state.is_none() {
                machina_guest_riscv::riscv::cpu::JMP_CACHE_OFFSET
            } else {
                0
            };
            d.tb_fs = tb_fs;
            d.tb_vs = tb_vs;
            d.tb_frm = tb_frm;
            d.tb_rvv_fast_sew = tb_rvv_fast_sew;
            d.use_native_fp = use_native_fp;
            d.use_native_rvv = use_native_rvv;
            d.base.max_insns = limit;
            d.cross_page_insn = cross_page;
            d.cross_page_pc = xpage_pc;
            d.env = ir.new_fixed(
                machina_accel::ir::types::Type::I64,
                ir.env_reg(),
                "env",
            );
            for i in 0..NUM_GPRS {
                d.gpr[i] = ir.new_global(
                    machina_accel::ir::types::Type::I64,
                    d.env,
                    machina_guest_riscv::riscv::cpu::gpr_offset(i),
                    "gpr",
                );
            }
            d.pc = ir.new_global(
                machina_accel::ir::types::Type::I64,
                d.env,
                machina_guest_riscv::riscv::cpu::PC_OFFSET,
                "pc",
            );
            d.load_res = ir.new_global(
                machina_accel::ir::types::Type::I64,
                d.env,
                machina_guest_riscv::riscv::cpu::LOAD_RES_OFFSET,
                "load_res",
            );
            d.load_val = ir.new_global(
                machina_accel::ir::types::Type::I64,
                d.env,
                machina_guest_riscv::riscv::cpu::LOAD_VAL_OFFSET,
                "load_val",
            );
            d.fault_pc = ir.new_global(
                machina_accel::ir::types::Type::I64,
                d.env,
                fault_pc_offset() as i64,
                "fault_pc",
            );
            for i in 0..NUM_GPRS {
                d.fpr[i] = ir.new_global(
                    machina_accel::ir::types::Type::I64,
                    d.env,
                    machina_guest_riscv::riscv::cpu::fpr_offset(i),
                    "fpr",
                );
            }
            RiscvTranslator::tb_start(&mut d, ir);
            loop {
                RiscvTranslator::insn_start(&mut d, ir);
                RiscvTranslator::translate_insn(&mut d, ir);
                if d.base.is_jmp != DisasJumpType::Next {
                    break;
                }
                if d.base.num_insns >= d.base.max_insns {
                    d.base.is_jmp = DisasJumpType::TooMany;
                    break;
                }
            }
            RiscvTranslator::tb_stop(&mut d, ir);
            (d.base.pc_next - d.base.pc_first) as u32
        } else {
            let mut d = RiscvDisasContext::new(pc, base, cfg);
            d.lr_helper = machina_lr_op as *const () as u64;
            d.sc_helper = machina_sc_op as *const () as u64;
            d.amo_helper = machina_amo_op as *const () as u64;
            d.amocas_helper = machina_amocas_op as *const () as u64;
            d.cbo_helper = machina_cbo_op as *const () as u64;
            d.vmem_helper = machina_rvv_mem as *const () as u64;
            d.jmp_cache_offset = if max_insns > 1 && self.gdb_state.is_none() {
                machina_guest_riscv::riscv::cpu::JMP_CACHE_OFFSET
            } else {
                0
            };
            d.tb_fs = tb_fs;
            d.tb_vs = tb_vs;
            d.tb_frm = tb_frm;
            d.tb_rvv_fast_sew = tb_rvv_fast_sew;
            d.use_native_fp = use_native_fp;
            d.use_native_rvv = use_native_rvv;
            d.base.max_insns = limit;
            d.cross_page_insn = cross_page;
            d.cross_page_pc = xpage_pc;
            d.bind_existing_globals(true);
            RiscvTranslator::tb_start(&mut d, ir);
            loop {
                RiscvTranslator::insn_start(&mut d, ir);
                RiscvTranslator::translate_insn(&mut d, ir);
                if d.base.is_jmp != DisasJumpType::Next {
                    break;
                }
                if d.base.num_insns >= d.base.max_insns {
                    d.base.is_jmp = DisasJumpType::TooMany;
                    break;
                }
            }
            RiscvTranslator::tb_stop(&mut d, ir);
            (d.base.pc_next - d.base.pc_first) as u32
        }
    }

    fn env_ptr(&mut self) -> *mut u8 {
        &mut self.cpu as *mut RiscvCpu as *mut u8
    }

    // -- Full-system hooks --

    fn pending_interrupt(&self) -> bool {
        let pending = self.effective_mip() & self.cpu.csr.mie;
        if pending == 0 {
            return false;
        }
        self.cpu
            .csr
            .select_deliverable_irq(
                pending,
                self.cpu.priv_level,
                self.cpu.profile.cfg.ext_smaia,
                self.cpu.profile.cfg.ext_ssaia,
            )
            .is_some()
    }

    fn pending_wfi_wakeup(&self) -> bool {
        (self.effective_mip() & self.cpu.csr.mie) != 0
    }

    fn is_halted(&self) -> bool {
        self.cpu.halted.load(Ordering::Relaxed)
    }

    fn set_halted(&mut self, halted: bool) {
        self.cpu.halted.store(halted, Ordering::Relaxed);
    }

    fn privilege_level(&self) -> u8 {
        self.cpu.priv_level as u8
    }

    fn handle_interrupt(&mut self) {
        // Precise mirror of hardware-controlled mip bits
        // from shared_mip. Software bits (STIP=5, SSIP=1)
        // are left untouched unless Sstc drives STIP.
        let hw_mask: u64 = (1 << 3) | (1 << 7) | (1 << 9) | (1 << 11);
        let mut shared = self.shared_mip.load(Ordering::SeqCst);

        // In builtin mode emulate what M-mode firmware does
        // when MTIP fires: consume the M-mode timer interrupt
        // and raise STIP so S-mode handles it as STI (cause 5).
        if self.builtin_mode && shared & (1 << 7) != 0 {
            self.shared_mip.fetch_and(!(1u64 << 7), Ordering::SeqCst);
            shared &= !(1u64 << 7);
            self.cpu.csr.mip |= 1 << 5; // set STIP
        }

        self.cpu.csr.mip = (self.cpu.csr.mip & !hw_mask) | (shared & hw_mask);
        if self.cpu.csr.sstc_active(self.cpu.profile()) {
            if self.read_time_mmio() >= self.cpu.csr.stimecmp {
                self.cpu.csr.mip |= 1u64 << 5;
            } else {
                self.cpu.csr.mip &= !(1u64 << 5);
            }
        }
        self.clear_cpu_reservation();
        self.cpu.handle_interrupt();
    }

    fn handle_exception(&mut self, excp: u64, tval: u64) {
        machina_util::trace::trace_exception(excp, self.cpu.pc);
        let e = match excp {
            0 => Exception::InstructionMisaligned,
            1 => Exception::InstructionAccessFault,
            2 => Exception::IllegalInstruction,
            3 => Exception::Breakpoint,
            4 => Exception::LoadMisaligned,
            5 => Exception::LoadAccessFault,
            6 => Exception::StoreMisaligned,
            7 => Exception::StoreAccessFault,
            8 => Exception::EcallFromU,
            9 => Exception::EcallFromS,
            11 => Exception::EcallFromM,
            12 => Exception::InstructionPageFault,
            13 => Exception::LoadPageFault,
            15 => Exception::StorePageFault,
            _ => Exception::IllegalInstruction,
        };
        self.clear_cpu_reservation();
        self.cpu.raise_exception(e, tval);
    }

    fn handle_arch_exit(&mut self, code: u64) -> ArchExitAction {
        machina_accel::exec::handle_riscv_arch_exit(self, code)
    }

    fn set_pc(&mut self, pc: u64) {
        self.cpu.pc = pc;
    }

    fn execute_mret(&mut self) {
        self.clear_cpu_reservation();
        self.cpu.execute_mret();
    }

    fn execute_sret(&mut self) -> bool {
        self.clear_cpu_reservation();
        self.cpu.execute_sret()
    }

    fn check_sfence_trap(&self) -> bool {
        use machina_guest_riscv::riscv::csr::PrivLevel;
        const MSTATUS_TVM: u64 = 1 << 20;
        self.cpu.priv_level == PrivLevel::User
            || (self.cpu.priv_level == PrivLevel::Supervisor
                && (self.cpu.csr.mstatus & MSTATUS_TVM) != 0)
    }

    fn tlb_flush(&mut self) {
        self.cpu.mmu.flush();
    }

    fn tlb_flush_page(&mut self, vpn: u64) {
        self.cpu.mmu.flush_page(vpn);
    }

    fn has_pending_irq(&self) -> bool {
        (self.effective_mip() & self.cpu.csr.mie) != 0
    }

    fn set_exit_request(&mut self) {
        self.sync_reservation_tlb();
        self.cpu.neg_align.store(-1, Ordering::SeqCst);
    }

    fn reset_exit_request(&mut self) {
        self.sync_reservation_tlb();
        self.cpu.neg_align.store(0, Ordering::SeqCst);
        // Dekker re-check after clearing neg_align so a concurrent LR
        // reservation, newly translated code page, stop, run_gate pause, or
        // power_off cannot be missed.
        self.sync_reservation_tlb();
        if self.should_exit_control() {
            self.cpu.neg_align.store(-1, Ordering::SeqCst);
        }
    }

    fn should_exit(&self) -> bool {
        if self.should_exit_control() {
            return true;
        }
        // Poll HTIF tohost for riscv-tests exit.
        if let Some(off) = self.htif_tohost_off {
            if off.is_multiple_of(8)
                && off.checked_add(8).is_some_and(|end| end <= self.ram_size)
            {
                // SAFETY: `off` is 8-byte aligned and `[off, off + 8)` lies
                // within the live guest RAM allocation pointed to by `ram_ptr`.
                let val = unsafe {
                    let p = self.ram_ptr.add(off as usize) as *const u64;
                    std::ptr::read_volatile(p)
                };
                if val != 0 {
                    self.htif_exit_code.store(val, Ordering::SeqCst);
                    self.stop_flag.store(false, Ordering::SeqCst);
                    self.wfi_waker.stop();
                    return true;
                }
            }
        }
        false
    }

    fn check_monitor_pause(&self) -> bool {
        if let Some(ref gs) = self.gdb_state {
            if gs.is_connected() {
                let state = gs.run_state();
                if state == crate::gdb::GdbRunState::Paused
                    || state == crate::gdb::GdbRunState::PauseRequested
                {
                    let csrs = self.collect_gdb_csrs();
                    gs.save_snapshot(
                        self.gdb_cpu_idx,
                        &self.cpu.gpr,
                        &self.cpu.fpr,
                        self.cpu.pc,
                        self.cpu.priv_level as u8,
                        &csrs,
                    );
                    let quit = gs.check_and_wait();
                    if let Some(snap) = gs.take_dirty_snapshot(self.gdb_cpu_idx)
                    {
                        unsafe {
                            let cpu_ptr =
                                &self.cpu as *const RiscvCpu as *mut RiscvCpu;
                            for i in 1..32 {
                                (*cpu_ptr).gpr[i] = snap.gpr[i];
                            }
                            (*cpu_ptr).pc = snap.pc;
                            for i in 0..32 {
                                (*cpu_ptr).fpr[i] = snap.fpr[i];
                            }
                        }
                        self.restore_csrs(&snap.csr);
                    }
                    return quit;
                }
            }
        }
        if let Some(ref ms) = self.monitor_state {
            // Save CPU snapshot before parking.
            if ms.is_pause_requested() {
                ms.store_snapshot(machina_core::monitor::CpuSnapshot {
                    gpr: self.cpu.gpr,
                    pc: self.cpu.pc,
                    priv_level: self.cpu.priv_level as u8,
                    halted: self.cpu.halted.load(Ordering::Relaxed),
                });
            }
            return ms.check_pause();
        }
        false
    }

    fn check_mem_fault(&mut self) -> bool {
        let cause = self.cpu.mem_fault_cause;
        if cause != 0 {
            let tval = self.cpu.mem_fault_tval;
            self.cpu.mem_fault_cause = 0;
            self.cpu.mem_fault_tval = 0;
            // Use fault_pc for precise mepc.
            if self.cpu.fault_pc != 0 {
                self.cpu.pc = self.cpu.fault_pc;
                self.cpu.fault_pc = 0;
            }
            self.handle_exception(cause, tval);
            true
        } else {
            false
        }
    }

    fn tb_exit_nonretired_insns(&self, exit_code: u64) -> u16 {
        if matches!(
            exit_code,
            EXCP_RISCV_ECALL | EXCP_RISCV_EBREAK | EXCP_UNDEF
        ) {
            1
        } else {
            0
        }
    }

    fn on_tb_executed(&mut self, guest_size: u32, guest_insns: u16) {
        let extra_insns = self.cpu.jit_extra_insns;
        let extra_bytes = self.cpu.jit_extra_bytes;
        self.cpu.jit_extra_insns = 0;
        self.cpu.jit_extra_bytes = 0;
        let cycles = u64::from(guest_size).max(1).wrapping_add(extra_bytes);
        let insns = u64::from(guest_insns).wrapping_add(extra_insns);
        self.cpu.csr.cycle = self.cpu.csr.cycle.wrapping_add(cycles);
        self.cpu.csr.instret = self.cpu.csr.instret.wrapping_add(insns);
        self.cpu.csr.advance_hpm_counters(
            cycles,
            insns,
            self.cpu.priv_level,
            self.cpu.profile.cfg.ext_sscofpmf,
        );
    }

    fn take_tb_flush_pending(&mut self) -> bool {
        let pending = self.cpu.tb_flush_pending;
        self.cpu.tb_flush_pending = false;
        pending
    }

    fn last_phys_pc(&self) -> u64 {
        self.cpu.last_phys_pc
    }

    fn translate_pc(&self, vpc: u64) -> u64 {
        // In M-mode with satp=0 (bare addressing),
        // virtual == physical.
        use machina_guest_riscv::riscv::csr::PrivLevel;
        if self.cpu.priv_level == PrivLevel::Machine {
            return vpc;
        }
        let satp = self.cpu.csr.satp;
        if (satp >> 60) == 0 {
            return vpc; // Bare mode
        }
        // TLB lookup: return guest physical address.
        if let Some(pa) = self.cpu.mmu.tlb_lookup_code_phys(vpc) {
            return pa;
        }
        // TLB miss — return MAX to skip phys_pc check;
        // gen_code will do the full page walk.
        u64::MAX
    }

    fn take_dirty_pages(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.cpu.dirty_pages)
    }

    fn wait_for_interrupt(&self) -> bool {
        self.sync_sstc_wfi_deadline();
        self.wfi_waker.wait_until(|| self.should_exit_control())
    }

    fn gdb_single_step(&self) -> bool {
        self.gdb_is_stepping()
    }

    fn gdb_complete_step(&self) {
        if let Some(ref gs) = self.gdb_state {
            let csrs = self.collect_gdb_csrs();
            gs.save_snapshot(
                self.gdb_cpu_idx,
                &self.cpu.gpr,
                &self.cpu.fpr,
                self.cpu.pc,
                self.cpu.priv_level as u8,
                &csrs,
            );
            gs.set_stop_reason(machina_gdbstub::handler::StopReason::Step);
            gs.complete_step();
        }
    }

    fn gdb_check_breakpoint(&self, pc: u64) -> bool {
        if let Some(ref gs) = self.gdb_state {
            if gs.is_connected()
                && gs.has_breakpoints()
                && gs.hit_breakpoint(pc)
            {
                gs.set_stop_reason(
                    machina_gdbstub::handler::StopReason::Breakpoint,
                );
                gs.request_pause();
                return true;
            }
        }
        false
    }

    fn gdb_breakpoint_in_tb(&self, tb_pc: u64, tb_size: u64) -> bool {
        if let Some(ref gs) = self.gdb_state {
            if gs.is_connected() && gs.has_breakpoints() {
                return gs.breakpoint_in_range(tb_pc, tb_pc + tb_size);
            }
        }
        false
    }

    fn gdb_enabled(&self) -> bool {
        self.gdb_state.is_some()
    }

    fn set_inline_jmp_cache(&mut self, pc: u64, host_ptr: usize) {
        use machina_guest_riscv::riscv::cpu::JMP_CACHE_MASK;
        let idx = ((pc >> 1) & JMP_CACHE_MASK) as usize;
        self.cpu.jmp_cache[idx].guest_pc = pc;
        self.cpu.jmp_cache[idx].host_ptr = host_ptr as u64;
    }

    fn invalidate_inline_jmp_cache(&mut self) {
        for entry in &mut self.cpu.jmp_cache {
            entry.host_ptr = 0;
            entry.guest_pc = u64::MAX;
        }
    }

    fn handle_priv_csr(&mut self) -> bool {
        if self.cpu.jit_extra_insns != 0 || self.cpu.jit_extra_bytes != 0 {
            let extra_insns = self.cpu.jit_extra_insns;
            let extra_bytes = self.cpu.jit_extra_bytes;
            self.cpu.jit_extra_insns = 0;
            self.cpu.jit_extra_bytes = 0;
            self.cpu.csr.cycle = self.cpu.csr.cycle.wrapping_add(extra_bytes);
            self.cpu.csr.instret =
                self.cpu.csr.instret.wrapping_add(extra_insns);
            self.cpu.csr.advance_hpm_counters(
                extra_bytes,
                extra_insns,
                self.cpu.priv_level,
                self.cpu.profile.cfg.ext_sscofpmf,
            );
        }
        let pc = self.cpu.pc;
        self.instret_write_suppression = false;
        self.cpu.fault_pc = 0;
        let phys_pc = self.translate_pc(pc);
        if phys_pc == u64::MAX {
            return self.cpu.mem_fault_cause != 0;
        }
        let (rp, rb, rs) = self.resolve_fetch_region(phys_pc);
        let off = phys_pc.wrapping_sub(rb);
        if rp.is_null() || off >= rs {
            self.cpu.mem_fault_cause = 1;
            self.cpu.mem_fault_tval = pc;
            return true;
        }
        let insn = unsafe {
            let ptr = rp.add(off as usize);
            std::ptr::read_unaligned(ptr as *const u32)
        };
        // Decode CSR instruction fields:
        //   [31:20] = csr, [19:15] = rs1, [14:12] = funct3,
        //   [11:7] = rd, [6:0] = opcode
        let opcode = insn & 0x7F;
        if opcode != 0x73 {
            return false; // not SYSTEM opcode
        }
        let funct3 = (insn >> 12) & 0x7;
        if funct3 == 0 {
            return false; // ECALL/EBREAK, not CSR
        }
        let rd = ((insn >> 7) & 0x1F) as usize;
        let rs1_idx = ((insn >> 15) & 0x1F) as usize;
        let csr_addr = (insn >> 20) as u16;

        let priv_level = self.cpu.priv_level;
        let rs1_val = if funct3 >= 5 {
            // Immediate forms: rs1 field is the zimm.
            rs1_idx as u64
        } else {
            if rs1_idx == 0 {
                0
            } else {
                self.cpu.gpr[rs1_idx]
            }
        };

        if matches!(
            csr_addr,
            machina_guest_riscv::riscv::csr::CSR_MIP
                | machina_guest_riscv::riscv::csr::CSR_SIP
                | machina_guest_riscv::riscv::csr::CSR_MTOPI
                | machina_guest_riscv::riscv::csr::CSR_STOPI
        ) {
            let hw_mask: u64 = (1 << 3) | (1 << 7) | (1 << 9) | (1 << 11);
            let shared = self.shared_mip.load(Ordering::SeqCst);
            self.cpu.csr.mip =
                (self.cpu.csr.mip & !hw_mask) | (shared & hw_mask);
            if self.cpu.csr.sstc_active(self.cpu.profile()) {
                if self.read_time_mmio() >= self.cpu.csr.stimecmp {
                    self.cpu.csr.mip |= 1u64 << 5;
                } else {
                    self.cpu.csr.mip &= !(1u64 << 5);
                }
            }
        }

        // Write only if rs1 != 0 for RS/RC variants,
        // always for RW.
        let do_write = match funct3 {
            1 | 5 => true,
            2 | 3 | 6 | 7 => rs1_idx != 0,
            _ => false,
        };

        // Zkr: read-only access to CSR_SEED is illegal.
        if csr_addr == machina_guest_riscv::riscv::csr::CSR_SEED && !do_write {
            return false;
        }

        let old = match csr_addr {
            machina_guest_riscv::riscv::csr::CSR_TIME
            | machina_guest_riscv::riscv::csr::CSR_CYCLE => {
                self.read_time_mmio()
            }
            machina_guest_riscv::riscv::csr::CSR_INSTRET => {
                self.cpu.csr.instret
            }
            _ => match self.cpu.csr.read_for_profile(
                csr_addr,
                priv_level,
                self.cpu.profile(),
            ) {
                Ok(v) => v,
                Err(_) => return false,
            },
        };
        // Compute new value based on funct3.
        let new_val = match funct3 {
            1 | 5 => rs1_val,        // CSRRW / CSRRWI
            2 | 6 => old | rs1_val,  // CSRRS / CSRRSI
            3 | 7 => old & !rs1_val, // CSRRC / CSRRCI
            _ => return false,
        };

        if do_write {
            let profile = *self.cpu.profile();
            if self
                .cpu
                .csr
                .write_for_profile(csr_addr, new_val, priv_level, &profile)
                .is_err()
            {
                return false;
            }
            if writes_instret_counter(csr_addr, funct3, rs1_idx) {
                self.instret_write_suppression = true;
            }
        }

        if do_write {
            machina_util::trace::trace_csr(
                &format!("0x{:03x}", csr_addr),
                new_val,
            );
        }

        // Sync runtime state after privileged CSR writes.
        if do_write {
            use machina_guest_riscv::riscv::csr::{
                CSR_MENVCFG, CSR_MSECCFG, CSR_PMPADDR0, CSR_PMPCFG0, CSR_SATP,
                CSR_STIMECMP, PMP_COUNT,
            };
            let is_pmp = (CSR_PMPCFG0..=CSR_PMPCFG0 + 3).contains(&csr_addr)
                || (CSR_PMPADDR0..CSR_PMPADDR0 + PMP_COUNT as u16)
                    .contains(&csr_addr);
            if is_pmp {
                self.cpu
                    .pmp
                    .sync_from_csr(&self.cpu.csr.pmpcfg, &self.cpu.csr.pmpaddr);
                self.cpu.mmu.flush();
                self.cpu.tb_flush_pending = true;
            }
            if matches!(csr_addr, CSR_MENVCFG | CSR_MSECCFG) {
                self.cpu.sync_csr_runtime();
                if csr_addr == CSR_MSECCFG {
                    self.cpu.tb_flush_pending = true;
                }
            }
            if matches!(csr_addr, CSR_STIMECMP | CSR_MENVCFG)
                && self.cpu.csr.sstc_active(self.cpu.profile())
            {
                if self.read_time_mmio() >= self.cpu.csr.stimecmp {
                    self.cpu.csr.mip |= 1u64 << 5;
                } else {
                    self.cpu.csr.mip &= !(1u64 << 5);
                }
                self.sync_sstc_wfi_deadline();
            }
            if csr_addr == CSR_SATP {
                // Use csr.satp (post-validation) not
                // new_val, which may have been rejected
                // for unsupported modes (e.g. Sv48/Sv57).
                self.cpu.mmu.set_satp(self.cpu.csr.satp);
                self.cpu.mmu.flush();
            } else if should_flush_data_tlb_on_status_write(csr_addr) {
                self.cpu.mmu.flush();
            }
        }

        if rd != 0 {
            self.cpu.gpr[rd] = old;
        }

        self.cpu.pc += 4;
        true
    }

    fn take_instret_write_suppression(&mut self) -> bool {
        let suppression = self.instret_write_suppression;
        self.instret_write_suppression = false;
        suppression
    }
}

// ---- JIT memory helpers ----
//
// The TLB fast path in JIT-generated code checks the TLB
// tag and addend inline. On TLB miss (or MMIO sentinel),
// the slow path helper is called. It translates the
// guest virtual address through the MMU, fills the TLB
// entry with the host addend (or MMIO sentinel), and
// performs the actual memory access.

use machina_core::address::GPA;
use machina_guest_riscv::riscv::mmu::{AccessType, PAGE_MASK, TLB_MMIO_ADDEND};
use machina_memory::address_space::AddressSpace;

/// Translate a guest virtual address to physical,
/// filling the TLB. Returns the PA on success.
/// On fault, latches cause/tval and returns None.
unsafe fn translate_for_helper(
    cpu: &mut RiscvCpu,
    gva: u64,
    access: AccessType,
    size: u32,
) -> Option<u64> {
    let eff_priv = effective_data_priv(cpu.priv_level, cpu.csr.mstatus);
    // M-mode always uses BARE regardless of satp.
    let mode = if eff_priv == PrivLevel::Machine {
        0
    } else {
        cpu.mmu.satp_mode()
    };
    if mode == 0 {
        // BARE mode: VA == PA.
        // PMP check.
        match cpu.pmp.check_access(gva, size as u64, access, eff_priv) {
            Ok(()) => {}
            Err(e) => {
                cpu.mem_fault_cause = match e {
                    Exception::LoadAccessFault => 5,
                    Exception::StoreAccessFault => 7,
                    Exception::InstructionAccessFault => 1,
                    _ => 5,
                };
                cpu.mem_fault_tval = gva;
                return None;
            }
        }
        // Fill TLB with page-accurate PMP permissions (disabling direct
        // caching on sub-page PMP splits and disabling fast-path writes on
        // pages with active LR reservations).
        let ram_end = cpu.ram_end;
        let addend = if gva >= cpu.ram_base && gva < ram_end {
            cpu.guest_base as usize
        } else {
            TLB_MMIO_ADDEND
        };
        if let Some((pr, pw, px)) =
            cpu.pmp.check_page_perms(gva & PAGE_MASK, eff_priv)
        {
            cpu.mmu.fill_identity_with_perms(gva, addend, pr, pw, px);
            protect_tlb_write_tag(cpu, gva, gva);
        } else {
            cpu.mmu
                .fill_identity_with_perms(gva, addend, false, false, false);
        }
        Some(gva)
    } else {
        // Sv39/Sv48/Sv57: full MMU translation.
        let priv_level = eff_priv;
        let mstatus = cpu.csr.mstatus;
        let ram_end = cpu.ram_end;
        let guest_base = cpu.guest_base;

        // Use raw pointer to avoid borrow conflicts
        // with the closures capturing cpu.
        let cpu_ptr = cpu as *mut RiscvCpu;
        let mem_read =
            |pa: u64| -> u64 { read_phys(cpu_ptr as *const RiscvCpu, pa) };
        let mut mem_cas = |pa: u64, old_pte: u64, new_pte: u64| -> bool {
            write_phys_pte_cas(cpu_ptr, pa, old_pte, new_pte)
        };

        let pmp = &(*cpu_ptr).pmp;
        match cpu.mmu.translate_miss_cas(
            gva,
            access,
            priv_level,
            mstatus,
            size as u64,
            Some(pmp),
            &mem_read,
            &mut mem_cas,
        ) {
            Ok(pa) => {
                let addend = if pa >= cpu.ram_base && pa < ram_end {
                    let gva_page = gva & PAGE_MASK;
                    let pa_page = pa & PAGE_MASK;
                    (guest_base as usize)
                        .wrapping_add(pa_page as usize)
                        .wrapping_sub(gva_page as usize)
                } else {
                    TLB_MMIO_ADDEND
                };
                cpu.mmu.fill_addend(gva, addend);
                protect_tlb_write_tag(cpu, gva, pa);
                Some(pa)
            }
            Err(e) => {
                cpu.mem_fault_cause = match e {
                    Exception::LoadPageFault => 13,
                    Exception::StorePageFault => 15,
                    Exception::InstructionPageFault => 12,
                    Exception::LoadAccessFault => 5,
                    Exception::StoreAccessFault => 7,
                    Exception::InstructionAccessFault => 1,
                    _ => 5,
                };
                cpu.mem_fault_tval = gva;
                None
            }
        }
    }
}

/// Read from guest physical memory (RAM or MMIO) using uniform byte-atomic
/// RAM loads so concurrent mixed-width multi-hart accesses are free of Rust
/// atomic width-mismatch UB.
unsafe fn read_phys_sized(cpu: *const RiscvCpu, pa: u64, size: u32) -> u64 {
    use std::sync::atomic::AtomicU8;
    let cpu_ref = &*cpu;
    let ram_end = cpu_ref.ram_end;
    if pa >= cpu_ref.ram_base
        && pa
            .checked_add(u64::from(size))
            .is_some_and(|end| end <= ram_end)
    {
        let base = cpu_ref.guest_base.wrapping_add(pa) as *const AtomicU8;
        let mut val = 0u64;
        for i in 0..size as usize {
            let b = (*base.add(i)).load(Ordering::Relaxed);
            val |= u64::from(b) << (i * 8);
        }
        val
    } else {
        let asp = cpu_ref.as_ptr;
        if asp != 0 {
            let as_ = &*(asp as *const AddressSpace);
            as_.read(GPA::new(pa), size)
        } else {
            0
        }
    }
}

/// Check whether `page` holds translated code in any engine, using the
/// lock-free bitmap below 4 GiB and the shared `CodePageRegistry` above 4 GiB.
unsafe fn is_code_page_tracked(cpu: *const RiscvCpu, page: u64) -> bool {
    let cpu_ref = &*cpu;
    let cp = cpu_ref.code_pages_ptr;
    let idx = page as usize;
    let len = cpu_ref.code_pages_len as usize;
    if cp != 0 && idx < len {
        use std::sync::atomic::AtomicU8;
        let bp = cp as *const AtomicU8;
        // SAFETY: `cp` points to the platform code-page bitmap of length
        // `len`, and `idx < len`.
        return (*bp.add(idx)).load(Ordering::Acquire) != 0;
    }
    let reg_ptr = cpu_ref.code_pages_registry_ptr;
    if reg_ptr != 0 {
        use machina_accel::exec::consistency::CodePageRegistry;
        // SAFETY: `reg_ptr` points to the `Arc<CodePageRegistry>` owned by
        // `FullSystemCpu` for the entire lifetime of guest execution.
        let reg = &*(reg_ptr as *const CodePageRegistry);
        return reg.is_code_page(page);
    }
    false
}

/// Apply unified LR-reservation and code-page write protection to the TLB
/// entry just populated for `(gva -> pa)`.
unsafe fn protect_tlb_write_tag(cpu: &mut RiscvCpu, gva: u64, pa: u64) {
    let phys_page = pa >> 12;
    if cpu_atomic_lock_ref(cpu.atomic_lock_ptr)
        .is_some_and(|lock| lock.is_page_reserved(phys_page))
    {
        cpu.mmu.clear_write_tag(gva);
    } else if is_code_page_tracked(cpu as *const RiscvCpu, phys_page) {
        cpu.mmu.mark_notdirty(gva);
    }
}

/// Track dirty page when writing to any tracked code page (across all
/// engines in the shared `CodePageRegistry`, including >= 4 GiB pages).
unsafe fn record_code_page_write(cpu: *mut RiscvCpu, pa: u64) {
    let page = pa >> 12;
    if is_code_page_tracked(cpu as *const RiscvCpu, page) {
        let cpu_mut = &mut *cpu;
        if !cpu_mut.dirty_pages.contains(&page) {
            cpu_mut.dirty_pages.push(page);
        }
        // Break any goto_tb / inline JALR / self-loop back-edge at the end of
        // this TB so `cpu_exec_loop` drains `dirty_pages` and invalidates
        // modified code before it can be re-executed.
        cpu_mut.neg_align.store(-1, Ordering::Release);
    }
}

/// Invalidate all 64-byte LR/SC reservation granules touched by `[pa, pa+size)`.
fn invalidate_reservation_range(
    lock: &machina_accel::exec::consistency::AtomicTbLock,
    pa: u64,
    size: u32,
) {
    use machina_accel::exec::consistency::RESERVATION_GRANULE_MASK;
    if size == 0 {
        return;
    }
    let first = pa & RESERVATION_GRANULE_MASK;
    let last =
        pa.saturating_add(u64::from(size) - 1) & RESERVATION_GRANULE_MASK;
    let mut line = first;
    loop {
        lock.invalidate_line(line);
        if line == last {
            break;
        }
        line = line.wrapping_add(64);
    }
}

/// Write to guest physical memory (RAM or MMIO) using uniform byte-atomic
/// RAM stores and invalidating every touched LR/SC reservation granule.
unsafe fn write_phys_sized(cpu: *mut RiscvCpu, pa: u64, val: u64, size: u32) {
    use std::sync::atomic::AtomicU8;
    let cpu_ref = &*cpu;
    let lock = cpu_atomic_lock_ref(cpu_ref.atomic_lock_ptr);
    let _guard = lock
        .filter(|l| l.has_active_reservations())
        .and_then(|l| l.lock_if_not_held());
    if let Some(l) = lock {
        invalidate_reservation_range(l, pa, size);
    }
    let ram_end = cpu_ref.ram_end;
    if pa >= cpu_ref.ram_base
        && pa
            .checked_add(u64::from(size))
            .is_some_and(|end| end <= ram_end)
    {
        let base = cpu_ref.guest_base.wrapping_add(pa) as *const AtomicU8;
        for i in 0..size as usize {
            (*base.add(i))
                .store(((val >> (i * 8)) & 0xff) as u8, Ordering::Release);
        }
        record_code_page_write(cpu, pa);
        if size > 1 {
            let end_pa = pa.saturating_add(u64::from(size) - 1);
            if (end_pa >> 12) != (pa >> 12) {
                record_code_page_write(cpu, end_pa);
            }
        }
    } else {
        let asp = cpu_ref.as_ptr;
        if asp != 0 {
            let as_ = &*(asp as *const AddressSpace);
            as_.write(GPA::new(pa), size, val);
            record_code_page_write(cpu, pa);
        }
    }
}

/// Atomically compare-and-swap a leaf PTE for hardware A/D bit updates.
/// Returns `true` if `old_pte` matched and `new_pte` was committed.
unsafe fn write_phys_pte_cas(
    cpu: *mut RiscvCpu,
    pa: u64,
    old_pte: u64,
    new_pte: u64,
) -> bool {
    let cpu_ref = &*cpu;
    let lock = cpu_atomic_lock_ref(cpu_ref.atomic_lock_ptr);
    let _guard = lock.and_then(|l| l.lock_if_not_held());
    let cur = read_phys_sized(cpu as *const RiscvCpu, pa, 8);
    if cur != old_pte {
        return false;
    }
    write_phys_sized(cpu, pa, new_pte, 8);
    true
}

/// Read 8 bytes from guest physical memory (for page
/// table walks).
unsafe fn read_phys(cpu: *const RiscvCpu, pa: u64) -> u64 {
    read_phys_sized(cpu, pa, 8)
}

/// Check whether a physical address range lies inside writable RAM/SRAM
/// (excluding ROM, MMIO, and unmapped addresses).
fn is_ram_backed(cpu: &RiscvCpu, pa: u64, size: u32) -> bool {
    if pa >= cpu.ram_base
        && pa
            .checked_add(u64::from(size))
            .is_some_and(|end| end <= cpu.ram_end)
    {
        return true;
    }
    let asp = cpu.as_ptr;
    if asp == 0 {
        return false;
    }
    let as_ = unsafe { &*(asp as *const AddressSpace) };
    as_.is_writable_ram(GPA::new(pa), u64::from(size))
}

/// Check whether a physical address range is backed by
/// RAM or a mapped MMIO device.
fn is_phys_backed(cpu: &RiscvCpu, pa: u64, size: u32) -> bool {
    if pa >= cpu.ram_base
        && pa
            .checked_add(size as u64)
            .is_some_and(|end| end <= cpu.ram_end)
    {
        return true;
    }
    let asp = cpu.as_ptr;
    if asp == 0 {
        return false;
    }
    let as_ = unsafe { &*(asp as *const AddressSpace) };
    if size <= 8 {
        return as_.is_mapped(GPA::new(pa), size);
    }
    // Check wider accesses (e.g. 16-byte AMOCAS.Q or 64-byte CBO) in
    // 8-byte chunks because `AddressSpace::is_mapped` accepts 1/2/4/8.
    let mut off = 0u64;
    let total = u64::from(size);
    while off < total {
        let Some(addr) = pa.checked_add(off) else {
            return false;
        };
        let step = (total - off).min(8) as u32;
        if !as_.is_mapped(GPA::new(addr), step) {
            return false;
        }
        off += u64::from(step);
    }
    true
}

/// JIT slow path: guest load (TLB miss or MMIO).
///
/// # Safety
/// `env` must point to a valid `RiscvCpu`.
#[machina_accel::jit_abi]
#[no_mangle]
pub unsafe fn machina_mem_read(env: *mut u8, gva: u64, size: u32) -> u64 {
    let cpu = &mut *(env as *mut RiscvCpu);
    match translate_for_helper(cpu, gva, AccessType::Read, size) {
        Some(pa) => {
            if !is_phys_backed(cpu, pa, size) {
                cpu.mem_fault_cause = 5;
                cpu.mem_fault_tval = gva;
                return 0;
            }
            let _guard = cpu_atomic_lock_ref(cpu.atomic_lock_ptr)
                .filter(|l| l.has_active_reservations())
                .and_then(|l| l.lock_if_not_held());
            read_phys_sized(cpu, pa, size)
        }
        None => 0,
    }
}

/// JIT slow path: guest store (TLB miss or MMIO).
///
/// # Safety
/// `env` must point to a valid `RiscvCpu`.
#[machina_accel::jit_abi]
#[no_mangle]
pub unsafe fn machina_mem_write(env: *mut u8, gva: u64, val: u64, size: u32) {
    let cpu = &mut *(env as *mut RiscvCpu);
    if let Some(pa) = translate_for_helper(cpu, gva, AccessType::Write, size) {
        if !is_phys_backed(cpu, pa, size) {
            cpu.mem_fault_cause = 7;
            cpu.mem_fault_tval = gva;
            return;
        }
        write_phys_sized(cpu, pa, val, size);
    }
}

/// Outcome of a JIT helper that may deliver an exception: the result
/// value, or the exception to raise together with its `tval`.
type HelperResult = Result<u64, (Exception, u64)>;

/// Status returned to generated code by the helpers below.
const HELPER_OK: u64 = 0;
const HELPER_EXCP_PENDING: u64 = 1;

/// Publish the outcome of a helper. On success the value is stored in
/// `helper_result` for the generated code to load. On failure the
/// exception is delivered, and the non-zero status makes the generated
/// code leave the TB.
fn helper_finish(cpu: &mut RiscvCpu, res: HelperResult) -> u64 {
    match res {
        Ok(val) => {
            cpu.helper_result = val;
            HELPER_OK
        }
        Err((excp, tval)) => {
            cpu.raise_exception(excp, tval);
            HELPER_EXCP_PENDING
        }
    }
}

/// JIT helper: RISC-V load-reserved.
///
/// Returns a status; the loaded value is in `helper_result`.
///
/// # Safety
/// `env` must point to a valid `RiscvCpu`.
#[machina_accel::jit_abi]
#[no_mangle]
pub unsafe fn machina_lr_op(env: *mut u8, gva: u64, size: u64) -> u64 {
    let cpu = &mut *(env as *mut RiscvCpu);
    let res = lr_op(cpu, gva, size);
    helper_finish(cpu, res)
}

unsafe fn lr_op(cpu: &mut RiscvCpu, gva: u64, size: u64) -> HelperResult {
    let Some(pa) =
        translate_for_helper(cpu, gva, AccessType::Read, size as u32)
    else {
        let cause = cpu.mem_fault_cause;
        let tval = cpu.mem_fault_tval;
        cpu.mem_fault_cause = 0;
        cpu.mem_fault_tval = 0;
        let excp = match cause {
            5 => Exception::LoadAccessFault,
            13 => Exception::LoadPageFault,
            _ => Exception::LoadPageFault,
        };
        cpu.load_res = u64::MAX;
        return Err((excp, tval));
    };

    if !is_phys_backed(cpu, pa, size as u32) {
        cpu.load_res = u64::MAX;
        return Err((Exception::LoadAccessFault, gva));
    }

    {
        let _guard = acquire_cpu_atomic_lock(cpu.atomic_lock_ptr);
        let val = if size == 4 {
            (read_phys_sized(cpu, pa, 4) as u32 as i32) as i64 as u64
        } else {
            read_phys_sized(cpu, pa, 8)
        };
        cpu.load_res = pa;
        cpu.load_val = val;
        if let Some(lock) = cpu_atomic_lock_ref(cpu.atomic_lock_ptr) {
            let owner_key = cpu as *const RiscvCpu as u64;
            lock.reserve(owner_key, pa);
        }
        Ok(val)
    }
}

/// JIT helper: RISC-V store-conditional.
///
/// SC is a store for translation and protection purposes:
/// a valid LR reservation does not permit writing through a
/// read-only TLB entry after Linux has write-protected a COW
/// page.
///
/// Returns a status; the SC result (0 success, 1 failure) is in
/// `helper_result`.
///
/// # Safety
/// `env` must point to a valid `RiscvCpu`.
#[machina_accel::jit_abi]
#[no_mangle]
pub unsafe fn machina_sc_op(
    env: *mut u8,
    gva: u64,
    val: u64,
    size: u64,
) -> u64 {
    let cpu = &mut *(env as *mut RiscvCpu);
    let res = sc_op(cpu, gva, val, size);
    helper_finish(cpu, res)
}

unsafe fn sc_op(
    cpu: &mut RiscvCpu,
    gva: u64,
    val: u64,
    size: u64,
) -> HelperResult {
    let Some(pa) =
        translate_for_helper(cpu, gva, AccessType::Write, size as u32)
    else {
        let cause = cpu.mem_fault_cause;
        let tval = cpu.mem_fault_tval;
        cpu.mem_fault_cause = 0;
        cpu.mem_fault_tval = 0;
        let excp = match cause {
            7 => Exception::StoreAccessFault,
            15 => Exception::StorePageFault,
            _ => Exception::StorePageFault,
        };
        cpu.load_res = u64::MAX;
        return Err((excp, tval));
    };

    if cpu.load_res != pa {
        cpu.load_res = u64::MAX;
        if let Some(lock) = cpu_atomic_lock_ref(cpu.atomic_lock_ptr) {
            lock.clear_reservation(cpu as *const RiscvCpu as u64);
        }
        return Ok(1);
    }

    if !is_phys_backed(cpu, pa, size as u32) {
        cpu.load_res = u64::MAX;
        if let Some(lock) = cpu_atomic_lock_ref(cpu.atomic_lock_ptr) {
            lock.clear_reservation(cpu as *const RiscvCpu as u64);
        }
        return Err((Exception::StoreAccessFault, gva));
    }

    {
        let _guard = acquire_cpu_atomic_lock(cpu.atomic_lock_ptr);
        if let Some(lock) = cpu_atomic_lock_ref(cpu.atomic_lock_ptr) {
            let owner_key = cpu as *const RiscvCpu as u64;
            if !lock.consume_reservation(owner_key, pa) {
                cpu.load_res = u64::MAX;
                return Ok(1);
            }
        }
        let current = if size == 4 {
            (read_phys_sized(cpu, pa, 4) as u32 as i32) as i64 as u64
        } else {
            read_phys_sized(cpu, pa, 8)
        };
        if current != cpu.load_val {
            cpu.load_res = u64::MAX;
            return Ok(1);
        }

        write_phys_sized(cpu, pa, val, size as u32);
    }
    cpu.load_res = u64::MAX;
    Ok(0)
}

/// JIT helper: RISC-V atomic memory operation.
///
/// Returns a status; the old memory value is in `helper_result`.
///
/// # Safety
/// `env` must point to a valid `RiscvCpu`.
#[machina_accel::jit_abi]
#[no_mangle]
pub unsafe fn machina_amo_op(
    env: *mut u8,
    gva: u64,
    val: u64,
    size: u64,
    op: u64,
) -> u64 {
    let cpu = &mut *(env as *mut RiscvCpu);
    let res = amo_op(cpu, gva, val, size, op);
    helper_finish(cpu, res)
}

unsafe fn amo_op(
    cpu: &mut RiscvCpu,
    gva: u64,
    val: u64,
    size: u64,
    op: u64,
) -> HelperResult {
    const AMO_SWAP: u64 = 0;
    const AMO_ADD: u64 = 1;
    const AMO_XOR: u64 = 2;
    const AMO_AND: u64 = 3;
    const AMO_OR: u64 = 4;
    const AMO_MIN: u64 = 5;
    const AMO_MAX: u64 = 6;
    const AMO_MINU: u64 = 7;
    const AMO_MAXU: u64 = 8;

    let size = size as u32;
    if !matches!(size, 1 | 2 | 4 | 8) {
        return Err((Exception::StoreAccessFault, gva));
    }
    if gva & (u64::from(size) - 1) != 0 {
        return Err((Exception::StoreMisaligned, gva));
    }

    let Some(pa) = translate_for_helper(cpu, gva, AccessType::Write, size)
    else {
        let cause = cpu.mem_fault_cause;
        let tval = cpu.mem_fault_tval;
        cpu.mem_fault_cause = 0;
        cpu.mem_fault_tval = 0;
        let excp = match cause {
            7 => Exception::StoreAccessFault,
            15 => Exception::StorePageFault,
            _ => Exception::StorePageFault,
        };
        return Err((excp, tval));
    };

    if !is_phys_backed(cpu, pa, size) {
        return Err((Exception::StoreAccessFault, gva));
    }
    if op > AMO_MAXU {
        return Err((Exception::IllegalInstruction, 0));
    }

    let _guard = acquire_cpu_atomic_lock(cpu.atomic_lock_ptr);
    let old_raw = read_phys_sized(cpu, pa, size);
    let new_raw = match (op, size) {
        (AMO_SWAP, _) => val,
        (AMO_ADD, 1) => (old_raw as u8).wrapping_add(val as u8) as u64,
        (AMO_ADD, 2) => (old_raw as u16).wrapping_add(val as u16) as u64,
        (AMO_ADD, 4) => (old_raw as u32).wrapping_add(val as u32) as u64,
        (AMO_ADD, _) => old_raw.wrapping_add(val),
        (AMO_XOR, _) => old_raw ^ val,
        (AMO_AND, _) => old_raw & val,
        (AMO_OR, _) => old_raw | val,
        (AMO_MIN, 1) => {
            if (old_raw as u8 as i8) <= (val as u8 as i8) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MIN, 2) => {
            if (old_raw as u16 as i16) <= (val as u16 as i16) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MIN, 4) => {
            if (old_raw as u32 as i32) <= (val as u32 as i32) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MIN, _) => {
            if (old_raw as i64) <= (val as i64) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MAX, 1) => {
            if (old_raw as u8 as i8) >= (val as u8 as i8) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MAX, 2) => {
            if (old_raw as u16 as i16) >= (val as u16 as i16) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MAX, 4) => {
            if (old_raw as u32 as i32) >= (val as u32 as i32) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MAX, _) => {
            if (old_raw as i64) >= (val as i64) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MINU, 1) => {
            if (old_raw as u8) <= (val as u8) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MINU, 2) => {
            if (old_raw as u16) <= (val as u16) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MINU, 4) => {
            if (old_raw as u32) <= (val as u32) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MINU, _) => {
            if old_raw <= val {
                old_raw
            } else {
                val
            }
        }
        (AMO_MAXU, 1) => {
            if (old_raw as u8) >= (val as u8) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MAXU, 2) => {
            if (old_raw as u16) >= (val as u16) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MAXU, 4) => {
            if (old_raw as u32) >= (val as u32) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MAXU, _) => {
            if old_raw >= val {
                old_raw
            } else {
                val
            }
        }
        _ => unreachable!("AMO op was validated before taking the lock"),
    };

    write_phys_sized(cpu, pa, new_raw, size);
    Ok(match size {
        1 => (old_raw as u8 as i8) as i64 as u64,
        2 => (old_raw as u16 as i16) as i64 as u64,
        4 => (old_raw as u32 as i32) as i64 as u64,
        _ => old_raw,
    })
}

/// JIT helper: RISC-V Zacas atomic compare-and-swap (b/h/w/d/q).
///
/// # Safety
/// `env` must point to a valid `RiscvCpu`.
#[machina_accel::jit_abi]
#[no_mangle]
pub unsafe fn machina_amocas_op(
    env: *mut u8,
    gva: u64,
    rd: u64,
    rs2: u64,
    size: u64,
) -> u64 {
    let cpu = &mut *(env as *mut RiscvCpu);
    let res = amocas_op(cpu, gva, rd as usize, rs2 as usize, size as u32);
    helper_finish(cpu, res)
}

unsafe fn amocas_op(
    cpu: &mut RiscvCpu,
    gva: u64,
    rd: usize,
    rs2: usize,
    size: u32,
) -> HelperResult {
    if !matches!(size, 1 | 2 | 4 | 8 | 16) {
        return Err((Exception::StoreAccessFault, gva));
    }
    if gva & (u64::from(size) - 1) != 0 {
        return Err((Exception::StoreMisaligned, gva));
    }
    let Some(pa) = translate_for_helper(cpu, gva, AccessType::Write, size)
    else {
        let cause = cpu.mem_fault_cause;
        let tval = cpu.mem_fault_tval;
        cpu.mem_fault_cause = 0;
        cpu.mem_fault_tval = 0;
        let excp = match cause {
            7 => Exception::StoreAccessFault,
            15 => Exception::StorePageFault,
            _ => Exception::StorePageFault,
        };
        return Err((excp, tval));
    };
    if !is_ram_backed(cpu, pa, size) {
        return Err((Exception::StoreAccessFault, gva));
    }
    let _guard = acquire_cpu_atomic_lock(cpu.atomic_lock_ptr);
    let exp_lo = if rd == 0 { 0 } else { cpu.gpr[rd] };
    let des_lo = if rs2 == 0 { 0 } else { cpu.gpr[rs2] };
    match size {
        1 => {
            let old = read_phys_sized(cpu, pa, 1) as u8;
            if old == exp_lo as u8 {
                write_phys_sized(cpu, pa, des_lo, 1);
            }
            Ok((old as i8) as i64 as u64)
        }
        2 => {
            let old = read_phys_sized(cpu, pa, 2) as u16;
            if old == exp_lo as u16 {
                write_phys_sized(cpu, pa, des_lo, 2);
            }
            Ok((old as i16) as i64 as u64)
        }
        4 => {
            let old = read_phys_sized(cpu, pa, 4) as u32;
            if old == exp_lo as u32 {
                write_phys_sized(cpu, pa, des_lo, 4);
            }
            Ok((old as i32) as i64 as u64)
        }
        8 => {
            let old = read_phys_sized(cpu, pa, 8);
            if old == exp_lo {
                write_phys_sized(cpu, pa, des_lo, 8);
            }
            Ok(old)
        }
        16 => {
            let exp_hi = if rd == 0 { 0 } else { cpu.gpr[rd + 1] };
            let des_hi = if rs2 == 0 { 0 } else { cpu.gpr[rs2 + 1] };
            let old_lo = read_phys_sized(cpu, pa, 8);
            let old_hi = read_phys_sized(cpu, pa + 8, 8);
            if old_lo == exp_lo && old_hi == exp_hi {
                write_phys_sized(cpu, pa, des_lo, 8);
                write_phys_sized(cpu, pa + 8, des_hi, 8);
            }
            cpu.helper_result_hi = old_hi;
            Ok(old_lo)
        }
        _ => unreachable!(),
    }
}

/// JIT helper: RISC-V Zicbom / Zicboz cache-block operation.
///
/// # Safety
/// `env` must point to a valid `RiscvCpu`.
#[machina_accel::jit_abi]
#[no_mangle]
pub unsafe fn machina_cbo_op(env: *mut u8, gva: u64, kind: u64) -> u64 {
    let cpu = &mut *(env as *mut RiscvCpu);
    let res = cbo_op(cpu, gva, kind);
    helper_finish(cpu, res)
}

unsafe fn cbo_op(cpu: &mut RiscvCpu, gva: u64, kind: u64) -> HelperResult {
    use machina_guest_riscv::riscv::csr::{
        MENVCFG_CBCFE, MENVCFG_CBIE_MASK, MENVCFG_CBZE,
    };
    const CBO_INVAL: u64 = 0;
    const CBO_CLEAN: u64 = 1;
    const CBO_FLUSH: u64 = 2;
    const CBO_ZERO: u64 = 3;

    // Privilege and envcfg gating per RISC-V CMO specification.
    let menv = cpu.csr.menvcfg;
    let senv = cpu.csr.senvcfg;
    let permitted = match kind {
        CBO_INVAL => match cpu.priv_level {
            PrivLevel::Machine => true,
            PrivLevel::Supervisor => (menv & MENVCFG_CBIE_MASK) != 0,
            PrivLevel::User => {
                (menv & MENVCFG_CBIE_MASK) != 0
                    && (senv & MENVCFG_CBIE_MASK) != 0
            }
        },
        CBO_CLEAN | CBO_FLUSH => match cpu.priv_level {
            PrivLevel::Machine => true,
            PrivLevel::Supervisor => (menv & MENVCFG_CBCFE) != 0,
            PrivLevel::User => {
                (menv & MENVCFG_CBCFE) != 0 && (senv & MENVCFG_CBCFE) != 0
            }
        },
        CBO_ZERO => match cpu.priv_level {
            PrivLevel::Machine => true,
            PrivLevel::Supervisor => (menv & MENVCFG_CBZE) != 0,
            PrivLevel::User => {
                (menv & MENVCFG_CBZE) != 0 && (senv & MENVCFG_CBZE) != 0
            }
        },
        _ => false,
    };
    if !permitted {
        return Err((Exception::IllegalInstruction, 0));
    }

    let block_va = gva & !63u64;
    if kind == CBO_ZERO {
        let Some(pa) =
            translate_for_helper(cpu, block_va, AccessType::Write, 64)
        else {
            let cause = cpu.mem_fault_cause;
            cpu.mem_fault_cause = 0;
            cpu.mem_fault_tval = 0;
            let excp = match cause {
                7 => Exception::StoreAccessFault,
                _ => Exception::StorePageFault,
            };
            return Err((excp, gva));
        };
        if !is_ram_backed(cpu, pa, 64) {
            return Err((Exception::StoreAccessFault, gva));
        }
        let _guard = acquire_cpu_atomic_lock(cpu.atomic_lock_ptr);
        for off in (0..64u64).step_by(8) {
            write_phys_sized(cpu, pa + off, 0, 8);
        }
        return Ok(0);
    }

    // cbo.inval / cbo.clean / cbo.flush: check Read OR Write permission
    // without mutating PTE_D, preserving exact PageFault vs AccessFault
    // priority and reporting `tval = gva`.
    let eff_priv = effective_data_priv(cpu.priv_level, cpu.csr.mstatus);
    let mstatus = cpu.csr.mstatus;
    let cpu_ptr = cpu as *mut RiscvCpu;
    let mem_read =
        |pa: u64| -> u64 { read_phys(cpu_ptr as *const RiscvCpu, pa) };
    let mut mem_write = |pa: u64, val: u64| {
        write_phys_sized(cpu_ptr, pa, val, 8);
    };
    let pmp = &(*cpu_ptr).pmp;
    match cpu.mmu.translate_cbo_mgmt(
        block_va,
        eff_priv,
        mstatus,
        64,
        Some(pmp),
        &mem_read,
        &mut mem_write,
    ) {
        Ok(pa) => {
            if is_phys_backed(cpu, pa, 64) {
                Ok(0)
            } else {
                Err((Exception::StoreAccessFault, gva))
            }
        }
        Err(excp) => Err((excp, gva)),
    }
}

unsafe fn translate_rvv_addr(
    cpu: &mut RiscvCpu,
    gva: u64,
    access: AccessType,
    size: u32,
) -> Result<u64, (Exception, u64)> {
    let Some(pa) = translate_for_helper(cpu, gva, access, size) else {
        let cause = cpu.mem_fault_cause;
        let tval = cpu.mem_fault_tval;
        cpu.mem_fault_cause = 0;
        cpu.mem_fault_tval = 0;
        let excp = match (access, cause) {
            (AccessType::Read, 4) => Exception::LoadMisaligned,
            (AccessType::Read, 5) => Exception::LoadAccessFault,
            (AccessType::Read, _) => Exception::LoadPageFault,
            (_, 6) => Exception::StoreMisaligned,
            (_, 7) => Exception::StoreAccessFault,
            _ => Exception::StorePageFault,
        };
        return Err((excp, tval));
    };
    if !is_phys_backed(cpu, pa, size) {
        let excp = if access == AccessType::Read {
            Exception::LoadAccessFault
        } else {
            Exception::StoreAccessFault
        };
        return Err((excp, gva));
    }
    Ok(pa)
}

/// JIT helper: full-system RVV 1.0 vector load/store with MMU, PMP,
/// exact `vstart` restartability, and `vle*ff` fault-only-first support.
///
/// Returns `0` on success, `1` if a memory exception was raised, or `2` on
/// illegal instruction.
///
/// # Safety
/// `env` must point to a valid `RiscvCpu`.
#[machina_accel::jit_abi]
#[no_mangle]
pub unsafe fn machina_rvv_mem(env: *mut u8, insn: u64) -> u64 {
    use machina_guest_riscv::riscv::vector::decode::{
        decode_rvv_insn, RvvInsn,
    };
    use machina_guest_riscv::riscv::vector::memory::{
        exec_vector_mem, VecMemErr,
    };

    // SAFETY: Caller passes a valid `RiscvCpu` pointer.
    let cpu = &mut *(env as *mut RiscvCpu);
    let Some(RvvInsn::Mem(mem_insn)) =
        decode_rvv_insn(insn as u32, &cpu.profile.cfg)
    else {
        return 2;
    };

    let res = exec_vector_mem(
        cpu,
        mem_insn,
        |cpu, gva, size| {
            let page_off = gva & 0xfff;
            let cross_page = page_off + u64::from(size) > 0x1000;
            if !cross_page {
                let pa = translate_rvv_addr(cpu, gva, AccessType::Read, size)?;
                let _guard = cpu_atomic_lock_ref(cpu.atomic_lock_ptr)
                    .filter(|l| l.has_active_reservations())
                    .and_then(|l| l.lock_if_not_held());
                return Ok(read_phys_sized(cpu, pa, size));
            }
            let first_len = (0x1000 - page_off) as u32;
            let second_len = size - first_len;
            let second_gva = gva.wrapping_add(u64::from(first_len));
            let pa0 =
                translate_rvv_addr(cpu, gva, AccessType::Read, first_len)?;
            let pa1 = translate_rvv_addr(
                cpu,
                second_gva,
                AccessType::Read,
                second_len,
            )?;
            let _guard = cpu_atomic_lock_ref(cpu.atomic_lock_ptr)
                .filter(|l| l.has_active_reservations())
                .and_then(|l| l.lock_if_not_held());
            let mut val = 0u64;
            for b in 0..first_len {
                let byte = read_phys_sized(cpu, pa0 + u64::from(b), 1) & 0xff;
                val |= byte << (b * 8);
            }
            for b in 0..second_len {
                let byte = read_phys_sized(cpu, pa1 + u64::from(b), 1) & 0xff;
                val |= byte << ((first_len + b) * 8);
            }
            Ok(val)
        },
        |cpu, gva, val, size| {
            let page_off = gva & 0xfff;
            let cross_page = page_off + u64::from(size) > 0x1000;
            if !cross_page {
                let pa = translate_rvv_addr(cpu, gva, AccessType::Write, size)?;
                write_phys_sized(cpu, pa, val, size);
                return Ok(());
            }
            let first_len = (0x1000 - page_off) as u32;
            let second_len = size - first_len;
            let second_gva = gva.wrapping_add(u64::from(first_len));
            // Validate both pages before committing any byte of the store.
            let pa0 =
                translate_rvv_addr(cpu, gva, AccessType::Write, first_len)?;
            let pa1 = translate_rvv_addr(
                cpu,
                second_gva,
                AccessType::Write,
                second_len,
            )?;
            for b in 0..first_len {
                let byte = (val >> (b * 8)) & 0xff;
                write_phys_sized(cpu, pa0 + u64::from(b), byte, 1);
            }
            for b in 0..second_len {
                let byte = (val >> ((first_len + b) * 8)) & 0xff;
                write_phys_sized(cpu, pa1 + u64::from(b), byte, 1);
            }
            Ok(())
        },
    );

    match res {
        Ok(()) => {
            cpu.fault_pc = 0;
            0
        }
        Err(VecMemErr::IllegalInsn) => {
            if cpu.fault_pc != 0 {
                cpu.pc = cpu.fault_pc;
                cpu.fault_pc = 0;
            }
            2
        }
        Err(VecMemErr::Fault(excp, tval)) => {
            if cpu.fault_pc != 0 {
                cpu.pc = cpu.fault_pc;
                cpu.fault_pc = 0;
            }
            cpu.raise_exception(excp, tval);
            1
        }
    }
}

// ---- CSR helper for JIT ----

/// JIT helper: execute a CSR read-modify-write.
///
/// Called from JIT code via gen_call instead of exiting
/// the TB. Returns a status; the old CSR value is in
/// `helper_result`. On illegal CSR access it delivers the
/// exception and returns a non-zero status so the generated
/// code leaves the TB.
///
/// # Safety
/// Caller must ensure `env` is a valid pointer to a
/// `RiscvCpu` instance.
#[machina_accel::jit_abi]
#[no_mangle]
pub unsafe fn machina_csr_op(
    env: *mut u8,
    csr: u64,
    rs1_val: u64,
    rs1_idx: u64,
    funct3: u64,
) -> u64 {
    let cpu = &mut *(env as *mut RiscvCpu);
    let res = csr_op(cpu, csr, rs1_val, rs1_idx, funct3);
    helper_finish(cpu, res)
}

unsafe fn csr_op(
    cpu: &mut RiscvCpu,
    csr: u64,
    rs1_val: u64,
    rs1_idx: u64,
    funct3: u64,
) -> HelperResult {
    use machina_guest_riscv::riscv::csr::{
        CSR_MENVCFG, CSR_MSECCFG, CSR_PMPADDR0, CSR_PMPCFG0, CSR_SATP,
        CSR_SEED, CSR_STIMECMP, PMP_COUNT,
    };
    let csr_addr = csr as u16;
    let priv_level = cpu.priv_level;
    let profile = cpu.profile;

    let do_write = match funct3 {
        1 | 5 => true,
        _ => rs1_idx != 0,
    };

    // Zkr: read-only access to CSR_SEED is illegal.
    if csr_addr == CSR_SEED && !do_write {
        return Err((Exception::IllegalInstruction, 0));
    }

    let read_time = |cpu: &RiscvCpu| -> u64 {
        let asp = cpu.as_ptr;
        let addr = cpu.time_mmio_addr;
        if asp != 0 && addr != 0 {
            let a = &*(asp as *const AddressSpace);
            a.read(GPA::new(addr), 8)
        } else {
            0
        }
    };

    let old = match csr_addr {
        machina_guest_riscv::riscv::csr::CSR_TIME
        | machina_guest_riscv::riscv::csr::CSR_CYCLE => read_time(cpu),
        machina_guest_riscv::riscv::csr::CSR_INSTRET => cpu.csr.instret,
        _ => match cpu.csr.read_for_profile(csr_addr, priv_level, &profile) {
            Ok(v) => v,
            Err(_) => return Err((Exception::IllegalInstruction, 0)),
        },
    };

    let new_val = match funct3 {
        1 | 5 => rs1_val,
        2 | 6 => old | rs1_val,
        3 | 7 => old & !rs1_val,
        _ => return Ok(old),
    };

    if do_write {
        if cpu
            .csr
            .write_for_profile(csr_addr, new_val, priv_level, &profile)
            .is_err()
        {
            return Err((Exception::IllegalInstruction, 0));
        }
        let is_pmp = (CSR_PMPCFG0..=CSR_PMPCFG0 + 3).contains(&csr_addr)
            || (CSR_PMPADDR0..CSR_PMPADDR0 + PMP_COUNT as u16)
                .contains(&csr_addr);
        if is_pmp {
            cpu.pmp.sync_from_csr(&cpu.csr.pmpcfg, &cpu.csr.pmpaddr);
            cpu.mmu.flush();
            cpu.tb_flush_pending = true;
        }
        if matches!(csr_addr, CSR_MENVCFG | CSR_MSECCFG) {
            cpu.sync_csr_runtime();
            if csr_addr == CSR_MSECCFG {
                cpu.tb_flush_pending = true;
            }
        }
        if csr_addr == CSR_STIMECMP && cpu.csr.sstc_active(&profile) {
            if read_time(cpu) >= cpu.csr.stimecmp {
                cpu.csr.mip |= 1u64 << 5;
            } else {
                cpu.csr.mip &= !(1u64 << 5);
            }
        }
        if csr_addr == CSR_SATP {
            cpu.mmu.set_satp(cpu.csr.satp);
            cpu.mmu.flush();
            cpu.tb_flush_pending = true;
        } else if should_flush_data_tlb_on_status_write(csr_addr) {
            cpu.mmu.flush();
        }
    }

    Ok(old)
}

// ---- GDB register access and GdbTarget implementation ----

/// Helper: read guest memory at physical address.
fn gdb_read_phys(
    ram_ptr: *const u8,
    ram_base: u64,
    ram_end: u64,
    as_ptr: u64,
    pa: u64,
    len: usize,
) -> Vec<u8> {
    if pa >= ram_base
        && pa.checked_add(len as u64).is_some_and(|end| end <= ram_end)
    {
        let off = pa.wrapping_sub(ram_base);
        let ptr = unsafe { ram_ptr.add(off as usize) };
        let mut buf = vec![0u8; len];
        unsafe {
            std::ptr::copy_nonoverlapping(ptr, buf.as_mut_ptr(), len);
        }
        buf
    } else if as_ptr != 0 {
        // MMIO read.
        let mut buf = vec![0u8; len];
        let as_ = unsafe { &*(as_ptr as *const AddressSpace) };
        for (i, byte) in buf.iter_mut().enumerate() {
            if let Some(addr) = pa.checked_add(i as u64) {
                *byte = as_.read(GPA::new(addr), 1) as u8;
            }
        }
        buf
    } else {
        vec![0u8; len]
    }
}

/// Helper: write guest memory at physical address.
fn gdb_write_phys(
    ram_ptr: *const u8,
    ram_base: u64,
    ram_end: u64,
    as_ptr: u64,
    pa: u64,
    data: &[u8],
) -> bool {
    if pa >= ram_base
        && pa
            .checked_add(data.len() as u64)
            .is_some_and(|end| end <= ram_end)
    {
        let off = pa.wrapping_sub(ram_base);
        let ptr = unsafe { (ram_ptr as *mut u8).add(off as usize) };
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        }
        true
    } else if as_ptr != 0 {
        let as_ = unsafe { &*(as_ptr as *const AddressSpace) };
        for (i, &byte) in data.iter().enumerate() {
            let Some(addr) = pa.checked_add(i as u64) else {
                return false;
            };
            as_.write(GPA::new(addr), 1, byte as u64);
        }
        true
    } else {
        false
    }
}

impl FullSystemCpu {
    /// Collect CSR values for GDB snapshot.
    fn collect_gdb_csrs(&self) -> Vec<u64> {
        use crate::gdb_csr::GDB_CSRS;
        let priv_level = self.cpu.priv_level;
        GDB_CSRS
            .iter()
            .map(|entry| {
                self.cpu
                    .csr
                    .read_for_profile(
                        entry.addr,
                        priv_level,
                        self.cpu.profile(),
                    )
                    .unwrap_or(0)
            })
            .collect()
    }

    /// Restore CSR values from GDB snapshot.
    fn restore_csrs(&self, csrs: &[u64]) {
        use crate::gdb_csr::GDB_CSRS;
        let priv_level = self.cpu.priv_level;
        let profile = self.cpu.profile;
        let cpu_ptr = &self.cpu as *const RiscvCpu as *mut RiscvCpu;
        for (i, entry) in GDB_CSRS.iter().enumerate() {
            if let Some(&val) = csrs.get(i) {
                unsafe {
                    let _ = (*cpu_ptr).csr.write_for_profile(
                        entry.addr, val, priv_level, &profile,
                    );
                }
            }
        }
    }

    /// Check GDB breakpoint at PC. Returns true if hit.
    /// Called from exec loop before executing a TB.
    /// Sets stop_reason=Breakpoint and requests pause as
    /// side effects so check_monitor_pause will park.
    pub fn gdb_check_breakpoint(&self, pc: u64) -> bool {
        if let Some(ref gs) = self.gdb_state {
            if gs.is_connected()
                && gs.has_breakpoints()
                && gs.hit_breakpoint(pc)
            {
                gs.set_stop_reason(
                    machina_gdbstub::handler::StopReason::Breakpoint,
                );
                gs.request_pause();
                return true;
            }
        }
        false
    }

    /// Check if GDB stepping mode is active.
    pub fn gdb_is_stepping(&self) -> bool {
        if let Some(ref gs) = self.gdb_state {
            gs.is_stepping()
        } else {
            false
        }
    }

    /// Complete a single step: transition Stepping -> Paused.
    pub fn gdb_complete_step(&self) {
        if let Some(ref gs) = self.gdb_state {
            gs.complete_step();
        }
    }
}

impl GdbTarget for FullSystemCpu {
    fn read_registers(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(GDB_NUM_REGS * 8);
        // x0-x31
        for &val in &self.cpu.gpr {
            buf.extend_from_slice(&val.to_le_bytes());
        }
        // pc
        buf.extend_from_slice(&self.cpu.pc.to_le_bytes());
        // f0-f31
        for &val in &self.cpu.fpr {
            buf.extend_from_slice(&val.to_le_bytes());
        }
        buf
    }

    fn write_registers(&mut self, data: &[u8]) -> bool {
        if data.len() < GDB_NUM_REGS * 8 {
            return false;
        }
        for i in 0..NUM_GPRS {
            let off = i * 8;
            self.cpu.gpr[i] =
                u64::from_le_bytes(data[off..off + 8].try_into().unwrap());
        }
        self.cpu.pc = u64::from_le_bytes(
            data[NUM_GPRS * 8..NUM_GPRS * 8 + 8].try_into().unwrap(),
        );
        for i in 0..NUM_FPRS {
            let off = (NUM_GPRS + 1 + i) * 8;
            self.cpu.fpr[i] =
                u64::from_le_bytes(data[off..off + 8].try_into().unwrap());
        }
        true
    }

    fn read_register(&self, reg: usize) -> Vec<u8> {
        match reg {
            0..=31 => self.cpu.gpr[reg].to_le_bytes().to_vec(),
            32 => self.cpu.pc.to_le_bytes().to_vec(),
            33..=64 => self.cpu.fpr[reg - 33].to_le_bytes().to_vec(),
            65 => (self.cpu.priv_level as u64).to_le_bytes().to_vec(),
            r if r >= 66 => {
                use crate::gdb_csr::csr_by_gdb_reg;
                match csr_by_gdb_reg(r) {
                    Some(entry) => {
                        let val = self
                            .cpu
                            .csr
                            .read_for_profile(
                                entry.addr,
                                self.cpu.priv_level,
                                self.cpu.profile(),
                            )
                            .unwrap_or(0);
                        val.to_le_bytes().to_vec()
                    }
                    None => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }

    fn write_register(&mut self, reg: usize, val: &[u8]) -> bool {
        if val.len() < 8 {
            return false;
        }
        let v = u64::from_le_bytes(val[..8].try_into().unwrap());
        match reg {
            0 => {}
            1..=31 => self.cpu.gpr[reg] = v,
            32 => self.cpu.pc = v,
            33..=64 => self.cpu.fpr[reg - 33] = v,
            65 => {}
            r if r >= 66 => {
                use crate::gdb_csr::csr_by_gdb_reg;
                match csr_by_gdb_reg(r) {
                    Some(entry) => {
                        let profile = self.cpu.profile;
                        let _ = self.cpu.csr.write_for_profile(
                            entry.addr,
                            v,
                            self.cpu.priv_level,
                            &profile,
                        );
                    }
                    None => return false,
                }
            }
            _ => return false,
        }
        true
    }

    fn read_memory(&self, addr: u64, len: usize) -> Vec<u8> {
        gdb_read_phys(
            self.ram_ptr,
            self.cpu.ram_base,
            self.cpu.ram_end,
            self.cpu.as_ptr,
            addr,
            len,
        )
    }

    fn write_memory(&mut self, addr: u64, data: &[u8]) -> bool {
        gdb_write_phys(
            self.ram_ptr,
            self.cpu.ram_base,
            self.cpu.ram_end,
            self.cpu.as_ptr,
            addr,
            data,
        )
    }

    fn set_breakpoint(&mut self, type_: u8, addr: u64, _kind: u32) -> bool {
        if let Some(ref gs) = self.gdb_state {
            match type_ {
                0 | 1 => gs.set_breakpoint(addr),
                _ => false,
            }
        } else {
            false
        }
    }

    fn remove_breakpoint(&mut self, type_: u8, addr: u64, _kind: u32) -> bool {
        if let Some(ref gs) = self.gdb_state {
            match type_ {
                0 | 1 => gs.remove_breakpoint(addr),
                _ => false,
            }
        } else {
            false
        }
    }

    fn resume(&mut self) {
        if let Some(ref gs) = self.gdb_state {
            gs.request_resume();
        }
    }

    fn step(&mut self) {
        if let Some(ref gs) = self.gdb_state {
            gs.request_step();
        }
    }

    fn get_pc(&self) -> u64 {
        self.cpu.pc
    }

    fn get_stop_reason(&self) -> StopReason {
        if let Some(ref gs) = self.gdb_state {
            gs.get_stop_reason()
        } else {
            StopReason::Breakpoint
        }
    }
}
