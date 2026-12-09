//! The decoder's constant tables, read from the game's own `binkw32.dll`
//! (RAD's decoder carries them): the 16 Huffman code sets (lengths and
//! codes), the coefficient scan order, the 16 run patterns and the intra /
//! inter quantisers. Each table is checked against a hash, so a different
//! DLL build either has the tables found by searching, or fails cleanly.

use std::fmt;

#[derive(Debug)]
pub struct TableError(pub &'static str);

impl fmt::Display for TableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "binkw32.dll: Bink table not found: {}", self.0)
    }
}

impl std::error::Error for TableError {}

pub struct Tables {
    /// Code lengths per tree (ascending; the last is the longest).
    pub lens: [[u8; 16]; 16],
    /// Codes per tree, least significant bit first.
    pub codes: [[u8; 16]; 16],
    /// Coefficient index -> position in the 8×8 block.
    pub scan: [u8; 64],
    /// Run-block scan patterns (positions 0..63).
    pub patterns: [[u8; 64]; 16],
    /// Quantisers in scan order: `intra[q][i]` applies to coefficient `i`.
    pub intra: [[i32; 64]; 16],
    pub inter: [[i32; 64]; 16],
}

fn fnv(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325, |h, &c| (h ^ c as u64).wrapping_mul(0x0100_0000_01b3))
}

/// (name, offset in the GOG game's binkw32.dll, size, hash)
const KNOWN: [(&str, usize, usize, u64); 6] = [
    ("code lengths", 0x39e48, 256, 0xda41_7a66_ad8c_1114),
    ("codes", 0x39f50, 256, 0x3de5_7a99_0079_3c4a),
    ("scan order", 0x3a060, 64, 0xb64a_a0b2_5997_94e5),
    ("patterns", 0x3a0a8, 1024, 0xb9b7_4dd9_b0b8_86e5),
    ("intra quantisers", 0x3a4c0, 4096, 0x64d8_1e2e_4338_2bae),
    ("inter quantisers", 0x3c500, 4096, 0x9b81_3dd7_a89e_7b3f),
];

/// Finds a table: at its known offset, else anywhere in the file.
fn find<'a>(dll: &'a [u8], (name, off, size, hash): (&'static str, usize, usize, u64)) -> Result<&'a [u8], TableError> {
    if let Some(t) = dll.get(off..off + size)
        && fnv(t) == hash {
            return Ok(t);
        }
    let step = if size >= 4096 { 4 } else { 1 };
    (0..dll.len().saturating_sub(size))
        .step_by(step)
        .map(|o| &dll[o..o + size])
        .find(|t| fnv(t) == hash)
        .ok_or(TableError(name))
}

impl Tables {
    pub fn from_dll(dll: &[u8]) -> Result<Tables, TableError> {
        let t: Vec<&[u8]> = KNOWN.iter().map(|&k| find(dll, k)).collect::<Result<_, _>>()?;
        let mut tables = Tables {
            lens: [[0; 16]; 16],
            codes: [[0; 16]; 16],
            scan: [0; 64],
            patterns: [[0; 64]; 16],
            intra: [[0; 64]; 16],
            inter: [[0; 64]; 16],
        };
        for i in 0..16 {
            tables.lens[i].copy_from_slice(&t[0][16 * i..16 * i + 16]);
            tables.codes[i].copy_from_slice(&t[1][16 * i..16 * i + 16]);
            tables.patterns[i].copy_from_slice(&t[3][64 * i..64 * i + 64]);
        }
        tables.scan.copy_from_slice(t[2]);
        // The DLL keeps quantisers in natural (row-major) order.
        let q = |b: &[u8], n: usize| i32::from_le_bytes([b[4 * n], b[4 * n + 1], b[4 * n + 2], b[4 * n + 3]]);
        for j in 0..16 {
            for i in 0..64 {
                let pos = 64 * j + tables.scan[i] as usize;
                tables.intra[j][i] = q(t[4], pos);
                tables.inter[j][i] = q(t[5], pos);
            }
        }
        Ok(tables)
    }
}
