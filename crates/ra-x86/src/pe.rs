//! A minimal reader for 32-bit PE executables: headers, sections and the
//! import table. Just enough to map the game's executable into memory.

use std::fmt;

#[derive(Debug)]
pub struct Section {
    pub name: String,
    pub virtual_address: u32,
    pub virtual_size: u32,
    pub raw: Vec<u8>,
}

/// One imported function: the address of its slot in the import address
/// table, and its name.
#[derive(Debug, Clone)]
pub struct Import {
    pub slot: u32,
    pub dll: String,
    pub name: String,
}

#[derive(Debug)]
pub struct Pe {
    pub image_base: u32,
    pub image_size: u32,
    pub entry_point: u32,
    pub sections: Vec<Section>,
    pub imports: Vec<Import>,
}

#[derive(Debug)]
pub struct PeError(pub String);

impl fmt::Display for PeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bad PE file: {}", self.0)
    }
}

impl std::error::Error for PeError {}

fn u16_at(d: &[u8], o: usize) -> Result<u16, PeError> {
    d.get(o..o + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .ok_or_else(|| PeError(format!("truncated at {o:#x}")))
}

fn u32_at(d: &[u8], o: usize) -> Result<u32, PeError> {
    d.get(o..o + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| PeError(format!("truncated at {o:#x}")))
}

impl Pe {
    pub fn parse(d: &[u8]) -> Result<Pe, PeError> {
        if d.get(0..2) != Some(b"MZ") {
            return Err(PeError("no MZ signature".into()));
        }
        let pe = u32_at(d, 0x3c)? as usize;
        if d.get(pe..pe + 4) != Some(b"PE\0\0") {
            return Err(PeError("no PE signature".into()));
        }
        let coff = pe + 4;
        let n_sections = u16_at(d, coff + 2)? as usize;
        let opt_size = u16_at(d, coff + 16)? as usize;
        let opt = coff + 20;
        if u16_at(d, opt)? != 0x10b {
            return Err(PeError("not a 32-bit image".into()));
        }
        let entry_rva = u32_at(d, opt + 16)?;
        let image_base = u32_at(d, opt + 28)?;
        let image_size = u32_at(d, opt + 56)?;
        let import_rva = u32_at(d, opt + 96 + 8)?;

        let mut sections = Vec::new();
        for i in 0..n_sections {
            let s = opt + opt_size + i * 40;
            let name = String::from_utf8_lossy(&d[s..s + 8])
                .trim_end_matches('\0')
                .to_string();
            let virtual_size = u32_at(d, s + 8)?;
            let virtual_address = u32_at(d, s + 12)?;
            let raw_size = u32_at(d, s + 16)? as usize;
            let raw_ptr = u32_at(d, s + 20)? as usize;
            let raw = d
                .get(raw_ptr..raw_ptr + raw_size)
                .ok_or_else(|| PeError(format!("section {name} outside the file")))?
                .to_vec();
            sections.push(Section { name, virtual_address, virtual_size, raw });
        }

        let mut pe = Pe {
            image_base,
            image_size,
            entry_point: image_base + entry_rva,
            sections,
            imports: Vec::new(),
        };
        pe.imports = pe.read_imports(import_rva)?;
        Ok(pe)
    }

    /// Reads bytes at a relative virtual address from the raw sections.
    fn rva_bytes(&self, rva: u32) -> Option<&[u8]> {
        self.sections.iter().find_map(|s| {
            let off = rva.checked_sub(s.virtual_address)? as usize;
            (off < s.raw.len()).then(|| &s.raw[off..])
        })
    }

    fn rva_u32(&self, rva: u32) -> Result<u32, PeError> {
        self.rva_bytes(rva)
            .and_then(|b| b.get(0..4))
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .ok_or_else(|| PeError(format!("rva {rva:#x} not mapped")))
    }

    fn rva_str(&self, rva: u32) -> Result<String, PeError> {
        let b = self
            .rva_bytes(rva)
            .ok_or_else(|| PeError(format!("rva {rva:#x} not mapped")))?;
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        Ok(String::from_utf8_lossy(&b[..end]).into_owned())
    }

    fn read_imports(&self, mut desc: u32) -> Result<Vec<Import>, PeError> {
        let mut out = Vec::new();
        if desc == 0 {
            return Ok(out);
        }
        loop {
            let lookup = self.rva_u32(desc)?;
            let name_rva = self.rva_u32(desc + 12)?;
            let iat = self.rva_u32(desc + 16)?;
            if name_rva == 0 {
                break;
            }
            let dll = self.rva_str(name_rva)?;
            let table = if lookup != 0 { lookup } else { iat };
            for i in 0.. {
                let entry = self.rva_u32(table + 4 * i)?;
                if entry == 0 {
                    break;
                }
                let name = if entry & 0x8000_0000 != 0 {
                    format!("#{}", entry & 0xffff)
                } else {
                    self.rva_str(entry + 2)?
                };
                out.push(Import {
                    slot: self.image_base + iat + 4 * i,
                    dll: dll.clone(),
                    name,
                });
            }
            desc += 20;
        }
        Ok(out)
    }
}
