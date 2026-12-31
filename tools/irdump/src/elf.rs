//! Minimal ELF64 parser — extracts entry point and PT_LOAD segments.

const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const PT_LOAD: u32 = 1;
const PF_X: u32 = 1;
const EHDR_SIZE: usize = 64;
const PHDR_SIZE: usize = 56;

/// A loaded ELF segment.
pub struct Segment {
    pub vaddr: u64,
    pub data: Vec<u8>,
    pub executable: bool,
}

/// Parsed ELF information.
pub struct ElfInfo {
    pub entry: u64,
    pub e_machine: u16,
    pub segments: Vec<Segment>,
}

fn read_u16_le(data: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(data[off..off + 2].try_into().unwrap())
}

fn read_u32_le(data: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(data[off..off + 4].try_into().unwrap())
}

fn read_u64_le(data: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(data[off..off + 8].try_into().unwrap())
}

/// Parse a little-endian ELF64 binary from raw bytes.
pub fn parse(data: &[u8]) -> Result<ElfInfo, String> {
    if data.len() < EHDR_SIZE {
        return Err("file too small for ELF header".into());
    }
    if data[..4] != ELF_MAGIC {
        return Err("not an ELF file".into());
    }
    if data[4] != ELFCLASS64 {
        return Err("not a 64-bit ELF".into());
    }
    if data[5] != ELFDATA2LSB {
        return Err("not a little-endian ELF".into());
    }

    let e_machine = read_u16_le(data, 18);
    let e_entry = read_u64_le(data, 24);
    let ph_off = read_u64_le(data, 32) as usize;
    let ph_ent = read_u16_le(data, 54) as usize;
    let ph_num = read_u16_le(data, 56) as usize;

    let mut segments = Vec::new();
    for i in 0..ph_num {
        let Some(off) =
            i.checked_mul(ph_ent).and_then(|d| ph_off.checked_add(d))
        else {
            return Err("phdr offset overflow".into());
        };
        if off
            .checked_add(PHDR_SIZE)
            .is_none_or(|end| end > data.len())
        {
            return Err("phdr out of bounds".into());
        }
        let p_type = read_u32_le(data, off);
        if p_type != PT_LOAD {
            continue;
        }
        let p_flags = read_u32_le(data, off + 4);
        let foff = read_u64_le(data, off + 8) as usize;
        let p_vaddr = read_u64_le(data, off + 16);
        let fsz = read_u64_le(data, off + 32) as usize;
        let msz = read_u64_le(data, off + 40) as usize;
        if fsz > msz || foff.checked_add(fsz).is_none_or(|end| end > data.len())
        {
            return Err("segment data out of bounds".into());
        }
        let mut seg_data = vec![0u8; msz];
        seg_data[..fsz].copy_from_slice(&data[foff..foff + fsz]);
        segments.push(Segment {
            vaddr: p_vaddr,
            data: seg_data,
            executable: (p_flags & PF_X) != 0,
        });
    }

    Ok(ElfInfo {
        entry: e_entry,
        e_machine,
        segments,
    })
}
