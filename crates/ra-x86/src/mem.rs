//! Guest memory: a few flat regions in the 32-bit address space.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fault {
    pub addr: u32,
    pub write: bool,
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = if self.write { "write to" } else { "read from" };
        write!(f, "{what} unmapped address {:#010x}", self.addr)
    }
}

pub struct Region {
    pub name: &'static str,
    pub base: u32,
    pub data: Vec<u8>,
}

impl Region {
    fn end(&self) -> u64 {
        self.base as u64 + self.data.len() as u64
    }
}

#[derive(Default)]
pub struct Memory {
    regions: Vec<Region>,
    /// When set, every mutable access records the old bytes first
    /// (address, bytes), so the writes can be undone (differential testing).
    pub journal: Option<Vec<(u32, Vec<u8>)>>,
    /// Index of the region that served the last access.
    last: std::cell::Cell<usize>,
}

impl Memory {
    pub fn map(&mut self, name: &'static str, base: u32, size: usize) {
        self.regions.push(Region { name, base, data: vec![0; size] });
    }

    pub fn region_mut(&mut self, name: &str) -> Option<&mut Region> {
        self.regions.iter_mut().find(|r| r.name == name)
    }

    /// Finds the region containing `[addr, addr + len)`.
    #[inline]
    fn find(&self, addr: u32, len: u32) -> Option<usize> {
        // Fast path: the first region (the executable image).
        if let Some(r) = self.regions.first() {
            let o = addr.wrapping_sub(r.base) as usize;
            if o + len as usize <= r.data.len() {
                return Some(0);
            }
        }
        let end = addr as u64 + len as u64;
        let last = self.last.get();
        if let Some(r) = self.regions.get(last)
            && addr >= r.base
            && end <= r.end()
        {
            return Some(last);
        }
        let i = self
            .regions
            .iter()
            .position(|r| addr >= r.base && end <= r.end())?;
        self.last.set(i);
        Some(i)
    }

    #[inline]
    pub fn slice(&self, addr: u32, len: u32) -> Result<&[u8], Fault> {
        let i = self.find(addr, len).ok_or(Fault { addr, write: false })?;
        let r = &self.regions[i];
        let o = (addr - r.base) as usize;
        Ok(&r.data[o..o + len as usize])
    }

    #[inline]
    pub fn slice_mut(&mut self, addr: u32, len: u32) -> Result<&mut [u8], Fault> {
        let i = self.find(addr, len).ok_or(Fault { addr, write: true })?;
        let r = &mut self.regions[i];
        let o = (addr - r.base) as usize;
        if let Some(j) = &mut self.journal {
            j.push((addr, r.data[o..o + len as usize].to_vec()));
        }
        Ok(&mut r.data[o..o + len as usize])
    }

    /// Undoes the journaled writes (newest first) and stops journaling.
    /// Returns the addresses that had been written.
    pub fn rollback(&mut self) -> Vec<(u32, usize)> {
        let j = self.journal.take().unwrap_or_default();
        let touched = j.iter().map(|(a, b)| (*a, b.len())).collect();
        for (a, old) in j.into_iter().rev() {
            if let Ok(d) = self.slice_mut(a, old.len() as u32) {
                d.copy_from_slice(&old);
            }
        }
        touched
    }

    /// Copies `len` bytes from `src` to `dst` (memmove semantics within a
    /// region), without a temporary buffer.
    pub fn copy(&mut self, src: u32, dst: u32, len: u32) -> Result<(), Fault> {
        if len == 0 {
            return Ok(());
        }
        let i = self.find(src, len).ok_or(Fault { addr: src, write: false })?;
        let j = self.find(dst, len).ok_or(Fault { addr: dst, write: true })?;
        let (n, so, d_o) = (len as usize, (src - self.regions[i].base) as usize, (dst - self.regions[j].base) as usize);
        if let Some(jr) = &mut self.journal {
            jr.push((dst, self.regions[j].data[d_o..d_o + n].to_vec()));
        }
        if i == j {
            self.regions[i].data.copy_within(so..so + n, d_o);
        } else {
            let (a, b) = if i < j {
                let (lo, hi) = self.regions.split_at_mut(j);
                (&lo[i].data[so..so + n], &mut hi[0].data[d_o..d_o + n])
            } else {
                let (lo, hi) = self.regions.split_at_mut(i);
                (&hi[0].data[so..so + n], &mut lo[j].data[d_o..d_o + n])
            };
            b.copy_from_slice(a);
        }
        Ok(())
    }

    #[inline]
    pub fn read(&self, addr: u32, size: u32) -> Result<u32, Fault> {
        let b = self.slice(addr, size)?;
        Ok(match size {
            1 => b[0] as u32,
            2 => u16::from_le_bytes([b[0], b[1]]) as u32,
            _ => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        })
    }

    #[inline]
    pub fn write(&mut self, addr: u32, size: u32, v: u32) -> Result<(), Fault> {
        let b = self.slice_mut(addr, size)?;
        b.copy_from_slice(&v.to_le_bytes()[..size as usize]);
        Ok(())
    }

    pub fn read8(&self, a: u32) -> Result<u8, Fault> {
        Ok(self.read(a, 1)? as u8)
    }
    pub fn read16(&self, a: u32) -> Result<u16, Fault> {
        Ok(self.read(a, 2)? as u16)
    }
    pub fn read32(&self, a: u32) -> Result<u32, Fault> {
        self.read(a, 4)
    }
    pub fn write8(&mut self, a: u32, v: u8) -> Result<(), Fault> {
        self.write(a, 1, v as u32)
    }
    pub fn write16(&mut self, a: u32, v: u16) -> Result<(), Fault> {
        self.write(a, 2, v as u32)
    }
    pub fn write32(&mut self, a: u32, v: u32) -> Result<(), Fault> {
        self.write(a, 4, v)
    }

    pub fn read_f32(&self, a: u32) -> Result<f32, Fault> {
        Ok(f32::from_bits(self.read32(a)?))
    }
    pub fn read_f64(&self, a: u32) -> Result<f64, Fault> {
        let b = self.slice(a, 8)?;
        Ok(f64::from_le_bytes(b.try_into().unwrap()))
    }
    pub fn write_f64(&mut self, a: u32, v: f64) -> Result<(), Fault> {
        self.slice_mut(a, 8)?.copy_from_slice(&v.to_le_bytes());
        Ok(())
    }

    /// Reads a NUL-terminated byte string (at most `max` bytes).
    pub fn cstr(&self, mut a: u32, max: usize) -> Result<Vec<u8>, Fault> {
        let mut out = Vec::new();
        while out.len() < max {
            let c = self.read8(a)?;
            if c == 0 {
                break;
            }
            out.push(c);
            a += 1;
        }
        Ok(out)
    }
}

impl std::error::Error for Fault {}
