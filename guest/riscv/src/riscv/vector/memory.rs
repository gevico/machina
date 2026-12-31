//! RVV 1.0 vector load and store execution engine (shared by full-system
//! MMU/PMP paths and user-mode tests).

use super::super::cpu::RiscvCpu;
use super::super::exception::Exception;
use super::decode::{VecMemInsn, VecMemMode};
use super::{
    active_vtype, check_narrow_overlap, check_reg_align, check_vs_enabled,
    check_widen_overlap, mark_vs_dirty, regs_overlap, zext_elem, NUM_VREGS,
};

#[inline]
fn set_vstart(cpu: &mut RiscvCpu, val: u64) {
    if cpu.csr.vstart != val {
        cpu.csr.vstart = val;
        mark_vs_dirty(cpu);
    }
}

/// Result error from vector memory execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VecMemErr {
    IllegalInsn,
    Fault(Exception, u64),
}

/// Execute any RVV 1.0 vector load or store instruction using caller-provided
/// element load/store closures.
///
/// On a trapping memory fault at element `i`, `cpu.csr.vstart` is updated to
/// `i` and [`VecMemErr::Fault`] is returned. On fault-only-first (`vle*ff`)
/// faults at `i > 0`, `cpu.csr.vl` is truncated to `i` and execution succeeds
/// with `vstart = 0`.
pub fn exec_vector_mem<R, W>(
    cpu: &mut RiscvCpu,
    insn: VecMemInsn,
    mut read_mem: R,
    mut write_mem: W,
) -> Result<(), VecMemErr>
where
    R: FnMut(&mut RiscvCpu, u64, u32) -> Result<u64, (Exception, u64)>,
    W: FnMut(&mut RiscvCpu, u64, u64, u32) -> Result<(), (Exception, u64)>,
{
    check_vs_enabled(cpu).map_err(|()| VecMemErr::IllegalInsn)?;

    let elen = cpu.profile.cfg.effective_elen();
    let vlenb = cpu.profile.cfg.effective_vlen() / 8;
    let base_addr = cpu.gpr[insn.rs1];

    match insn.mode {
        VecMemMode::WholeReg { nreg } => {
            // Whole-register loads/stores ignore vtype/vill and vl.
            if insn.eew_bytes * 8 > elen {
                return Err(VecMemErr::IllegalInsn);
            }
            check_reg_align(insn.vd_or_vs3, nreg)
                .map_err(|()| VecMemErr::IllegalInsn)?;
            let elem_bytes = insn.eew_bytes;
            let total_elems = (nreg * vlenb) / elem_bytes;
            let vstart = cpu.csr.vstart as usize;
            for i in vstart..total_elems {
                let addr = base_addr.wrapping_add((i * elem_bytes) as u64);
                if insn.is_store {
                    let val = cpu.vec.get_elem_u64(
                        insn.vd_or_vs3,
                        i,
                        elem_bytes,
                        vlenb,
                    );
                    if let Err((excp, tval)) =
                        write_mem(cpu, addr, val, elem_bytes as u32)
                    {
                        set_vstart(cpu, i as u64);
                        return Err(VecMemErr::Fault(excp, tval));
                    }
                } else {
                    match read_mem(cpu, addr, elem_bytes as u32) {
                        Ok(val) => {
                            cpu.vec.set_elem_u64(
                                insn.vd_or_vs3,
                                i,
                                elem_bytes,
                                vlenb,
                                zext_elem(val, elem_bytes),
                            );
                        }
                        Err((excp, tval)) => {
                            set_vstart(cpu, i as u64);
                            mark_vs_dirty(cpu);
                            return Err(VecMemErr::Fault(excp, tval));
                        }
                    }
                }
            }
            set_vstart(cpu, 0);
            if !insn.is_store {
                mark_vs_dirty(cpu);
            }
            return Ok(());
        }
        VecMemMode::Mask => {
            let _vt = active_vtype(cpu).map_err(|()| VecMemErr::IllegalInsn)?;
            let vl = cpu.csr.vl as usize;
            let nbytes = vl.div_ceil(8);
            let vstart = cpu.csr.vstart as usize;
            for i in vstart..nbytes {
                let addr = base_addr.wrapping_add(i as u64);
                if insn.is_store {
                    let val = u64::from(cpu.vec.read_byte(insn.vd_or_vs3, i));
                    if let Err((excp, tval)) = write_mem(cpu, addr, val, 1) {
                        set_vstart(cpu, i as u64);
                        return Err(VecMemErr::Fault(excp, tval));
                    }
                } else {
                    match read_mem(cpu, addr, 1) {
                        Ok(val) => {
                            cpu.vec.write_byte(insn.vd_or_vs3, i, val as u8);
                        }
                        Err((excp, tval)) => {
                            set_vstart(cpu, i as u64);
                            mark_vs_dirty(cpu);
                            return Err(VecMemErr::Fault(excp, tval));
                        }
                    }
                }
            }
            set_vstart(cpu, 0);
            if !insn.is_store {
                mark_vs_dirty(cpu);
            }
            return Ok(());
        }
        _ => {}
    }

    // All remaining modes depend on valid active vtype.
    let vt = active_vtype(cpu).map_err(|()| VecMemErr::IllegalInsn)?;
    let is_indexed = matches!(
        insn.mode,
        VecMemMode::IndexedUnordered | VecMemMode::IndexedOrdered
    );

    let (
        data_eew_bytes,
        data_emul_regs,
        idx_eew_bytes,
        idx_emul_regs,
        idx_emul_den,
    ) = if is_indexed {
        let idx_bits = insn.eew_bytes * 8;
        if idx_bits > elen {
            return Err(VecMemErr::IllegalInsn);
        }
        let (idx_regs, idx_den) =
            vt.emul_for_eew(idx_bits).ok_or(VecMemErr::IllegalInsn)?;
        (
            vt.sew_bytes,
            vt.lmul_regs(),
            insn.eew_bytes,
            idx_regs,
            idx_den,
        )
    } else {
        let data_bits = insn.eew_bytes * 8;
        if data_bits > elen {
            return Err(VecMemErr::IllegalInsn);
        }
        let data_regs =
            vt.emul_regs(data_bits).ok_or(VecMemErr::IllegalInsn)?;
        (insn.eew_bytes, data_regs, 0, 0, 1)
    };

    // Segment constraints: nf * emul <= 8, alignment, register bounds.
    let total_data_regs = insn.nf * data_emul_regs;
    if total_data_regs > 8
        || !insn.vd_or_vs3.is_multiple_of(data_emul_regs)
        || insn.vd_or_vs3 + total_data_regs > NUM_VREGS
    {
        return Err(VecMemErr::IllegalInsn);
    }
    if is_indexed {
        check_reg_align(insn.rs2, idx_emul_regs)
            .map_err(|()| VecMemErr::IllegalInsn)?;
    }

    // Masked load destination cannot overlap v0 when emul * nf > 1 or vd == 0.
    if !insn.is_store && !insn.vm && insn.vd_or_vs3 == 0 {
        return Err(VecMemErr::IllegalInsn);
    }

    // Indexed load destination overlap rules per RVV 1.0 §5.2 & §7.8.3:
    // segmented indexed loads forbid any overlap; single-field indexed loads
    // follow standard widening/narrowing overlap rules.
    if !insn.is_store && is_indexed {
        if insn.nf > 1 {
            if regs_overlap(
                insn.vd_or_vs3,
                total_data_regs,
                insn.rs2,
                idx_emul_regs,
            ) {
                return Err(VecMemErr::IllegalInsn);
            }
        } else if data_eew_bytes > idx_eew_bytes {
            check_widen_overlap(
                insn.vd_or_vs3,
                data_emul_regs,
                insn.rs2,
                idx_emul_regs,
                idx_emul_den == 1,
            )
            .map_err(|()| VecMemErr::IllegalInsn)?;
        } else if data_eew_bytes < idx_eew_bytes {
            check_narrow_overlap(
                insn.vd_or_vs3,
                data_emul_regs,
                insn.rs2,
                idx_emul_regs,
            )
            .map_err(|()| VecMemErr::IllegalInsn)?;
        }
    }

    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;
    let stride = cpu.gpr[insn.rs2] as i64;
    let is_fof = insn.mode == VecMemMode::FaultOnlyFirst;

    // Snapshot mask & index registers so overlapping indexed loads read
    // unmodified indices.
    let mask_snapshot = if !insn.vm {
        Some(cpu.vec.vreg[0])
    } else {
        None
    };
    let idx_snapshot: Option<Vec<u64>> = if is_indexed && vstart < vl {
        let mut idxs = Vec::with_capacity(vl);
        for i in 0..vl {
            idxs.push(cpu.vec.get_elem_u64(
                insn.rs2,
                i,
                idx_eew_bytes,
                vt.vlenb,
            ));
        }
        Some(idxs)
    } else {
        None
    };

    if vstart < vl {
        for i in vstart..vl {
            let active = match mask_snapshot {
                None => true,
                Some(m) => {
                    let word = i >> 6;
                    let bit = i & 63;
                    ((m[word] >> bit) & 1) != 0
                }
            };
            if !active {
                continue;
            }
            let elem_base = match insn.mode {
                VecMemMode::UnitStride | VecMemMode::FaultOnlyFirst => {
                    base_addr
                        .wrapping_add((i * insn.nf * data_eew_bytes) as u64)
                }
                VecMemMode::Strided => base_addr
                    .wrapping_add((i as i64).wrapping_mul(stride) as u64),
                VecMemMode::IndexedUnordered | VecMemMode::IndexedOrdered => {
                    let off = idx_snapshot.as_ref().map_or(0, |v| v[i]);
                    base_addr.wrapping_add(off)
                }
                VecMemMode::Mask | VecMemMode::WholeReg { .. } => {
                    unreachable!()
                }
            };

            for f in 0..insn.nf {
                let field_reg = insn.vd_or_vs3 + f * data_emul_regs;
                let addr = elem_base.wrapping_add((f * data_eew_bytes) as u64);
                if insn.is_store {
                    let val = cpu.vec.get_elem_u64(
                        field_reg,
                        i,
                        data_eew_bytes,
                        vt.vlenb,
                    );
                    if let Err((excp, tval)) =
                        write_mem(cpu, addr, val, data_eew_bytes as u32)
                    {
                        set_vstart(cpu, i as u64);
                        return Err(VecMemErr::Fault(excp, tval));
                    }
                } else {
                    match read_mem(cpu, addr, data_eew_bytes as u32) {
                        Ok(val) => {
                            cpu.vec.set_elem_u64(
                                field_reg,
                                i,
                                data_eew_bytes,
                                vt.vlenb,
                                zext_elem(val, data_eew_bytes),
                            );
                        }
                        Err((excp, tval)) => {
                            if is_fof && i > 0 {
                                // RVV 1.0 §7.7: truncate vl instead of
                                // trapping for any faulting element > 0.
                                cpu.csr.vl = i as u64;
                                set_vstart(cpu, 0);
                                mark_vs_dirty(cpu);
                                return Ok(());
                            }
                            set_vstart(cpu, i as u64);
                            mark_vs_dirty(cpu);
                            return Err(VecMemErr::Fault(excp, tval));
                        }
                    }
                }
            }
        }
    }

    set_vstart(cpu, 0);
    if !insn.is_store {
        mark_vs_dirty(cpu);
    }
    Ok(())
}
