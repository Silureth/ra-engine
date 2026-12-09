//! Least-significant-bit-first bit reader (Bink's bit order). Reading
//! past the end yields zeros; callers check `left()` where it matters.

pub struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    pub fn new(data: &'a [u8]) -> Bits<'a> {
        Bits { data, pos: 0 }
    }

    /// The next `n` (≤ 32) bits without consuming them.
    #[inline]
    pub fn peek(&self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        let byte = self.pos >> 3;
        let mut buf = [0u8; 8];
        if byte < self.data.len() {
            let end = (byte + 8).min(self.data.len());
            buf[..end - byte].copy_from_slice(&self.data[byte..end]);
        }
        let v = u64::from_le_bytes(buf) >> (self.pos & 7);
        (v & ((1u64 << n) - 1)) as u32
    }

    #[inline]
    pub fn skip(&mut self, n: u32) {
        self.pos += n as usize;
    }

    #[inline]
    pub fn read(&mut self, n: u32) -> u32 {
        let v = self.peek(n);
        self.pos += n as usize;
        v
    }

    #[inline]
    pub fn bit(&mut self) -> bool {
        self.read(1) != 0
    }

    pub fn position(&self) -> usize {
        self.pos
    }

    /// Skips to the next multiple of 32 bits.
    pub fn align32(&mut self) {
        let r = self.pos & 31;
        if r != 0 {
            self.pos += 32 - r;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsb_first_across_bytes() {
        let mut b = Bits::new(&[0b1010_0101, 0xFF, 0x01]);
        assert!(b.bit());
        assert!(!b.bit());
        assert_eq!(b.read(6), 0b101001);
        assert_eq!(b.read(9), 0x1FF);
        assert_eq!(b.read(7), 0);
        assert_eq!(b.read(8), 0, "past the end reads zeros");
    }
}
