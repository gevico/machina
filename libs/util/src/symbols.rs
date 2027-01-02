//! ELF function symbol table for fast address lookup.

use std::path::Path;

use object::{BinaryFormat, Object, ObjectSymbol, SymbolFlags, SymbolKind};

#[derive(Clone, Debug, PartialEq, Eq)]
struct SymbolEntry {
    addr: u64,
    size: u64,
    name: String,
}

/// Sorted table of guest function symbols supporting O(log N) lookup.
#[derive(Clone, Debug, Default)]
pub struct SymbolTable {
    entries: Vec<SymbolEntry>,
}

impl SymbolTable {
    /// Parse function symbols from raw ELF bytes.
    ///
    /// # Errors
    ///
    /// Returns an error if `data` is not a valid ELF binary.
    pub fn from_elf_bytes(data: &[u8]) -> Result<Self, String> {
        let file = object::File::parse(data)
            .map_err(|err| format!("failed to parse ELF: {err}"))?;
        if file.format() != BinaryFormat::Elf {
            return Err("unsupported binary format: expected ELF".to_string());
        }
        let mut entries = Vec::new();
        collect_elf_symbols(file.symbols(), &mut entries);
        collect_elf_symbols(file.dynamic_symbols(), &mut entries);
        Ok(Self::from_entries(entries))
    }

    /// Read an ELF file from disk and parse its function symbols.
    ///
    /// # Errors
    ///
    /// Returns an error if reading or parsing the ELF file fails.
    pub fn from_elf_path(path: &Path) -> Result<Self, String> {
        let data = std::fs::read(path).map_err(|err| {
            format!("failed to read ELF '{}': {err}", path.display())
        })?;
        Self::from_elf_bytes(&data)
    }

    /// Construct a symbol table from `(addr, size, name)` tuples.
    #[must_use]
    pub fn from_entries(entries: Vec<(u64, u64, String)>) -> Self {
        let mut table = Self {
            entries: entries
                .into_iter()
                .map(|(addr, size, name)| SymbolEntry { addr, size, name })
                .collect(),
        };
        table.normalize();
        table
    }

    /// Merge all symbols from `other` into this table.
    pub fn merge(&mut self, other: Self) {
        self.entries.extend(other.entries);
        self.normalize();
    }

    /// Look up a symbol starting at the exact address `addr`.
    #[must_use]
    pub fn lookup_exact(&self, addr: u64) -> Option<&str> {
        let idx = self.entries.partition_point(|e| e.addr < addr);
        let entry = self.entries.get(idx)?;
        if entry.addr == addr {
            Some(entry.name.as_str())
        } else {
            None
        }
    }

    /// Look up the symbol containing `addr`, returning `(name, offset)`.
    #[must_use]
    pub fn lookup_containing(&self, addr: u64) -> Option<(&str, u64)> {
        let idx = self.entries.partition_point(|e| e.addr <= addr);
        if idx == 0 {
            return None;
        }
        let cand_addr = self.entries[idx - 1].addr;
        let first_idx = self.entries.partition_point(|e| e.addr < cand_addr);
        for entry in &self.entries[first_idx..idx] {
            let offset = addr - entry.addr;
            if offset == 0 || offset < entry.size {
                return Some((entry.name.as_str(), offset));
            }
        }
        None
    }

    /// Return the number of symbols in the table.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    /// Return whether the symbol table contains no entries.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn normalize(&mut self) {
        // Deduplicate identical (addr, name) entries, keeping the largest size.
        self.entries.sort_by(|a, b| {
            a.addr
                .cmp(&b.addr)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| b.size.cmp(&a.size))
        });
        self.entries
            .dedup_by(|a, b| a.addr == b.addr && a.name == b.name);

        // Final order: addr ascending, size descending, name ascending.
        self.entries.sort_by(|a, b| {
            a.addr
                .cmp(&b.addr)
                .then_with(|| b.size.cmp(&a.size))
                .then_with(|| a.name.cmp(&b.name))
        });
    }
}

fn collect_elf_symbols<'data, 'file, I, S>(
    iter: I,
    out: &mut Vec<(u64, u64, String)>,
) where
    I: Iterator<Item = S>,
    S: ObjectSymbol<'data>,
{
    for sym in iter {
        if sym.is_undefined() {
            continue;
        }
        let addr = sym.address();
        if addr == 0 {
            continue;
        }
        let is_func = sym.kind() == SymbolKind::Text
            || matches!(
                sym.flags(),
                SymbolFlags::Elf { st_info, .. }
                    if (st_info & 0xf) == object::elf::STT_FUNC
            );
        if !is_func {
            continue;
        }
        let Ok(name) = sym.name() else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        out.push((addr, sym.size(), name.to_string()));
    }
}
