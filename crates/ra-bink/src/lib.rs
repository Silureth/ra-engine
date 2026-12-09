//! Bink 1 ("BIK") video: the container and a decoder for the video stream,
//! producing YUV 4:2:0 frames. Written from a study of the format (FFmpeg's
//! decoder served as the reference); the constant tables are read from the
//! game's own `binkw32.dll` ([`Tables`]).
//!
//! Overview: each plane (Y, then V, then U for revision `h` and later) is
//! cut into 8×8 blocks. Per row of blocks, nine "bundles" of values are
//! read (block types, 16×16 sub-block types, colours, patterns, motion x/y,
//! intra and inter DC, run lengths), each with its own small Huffman tree;
//! then every block takes what it needs from them: skip (copy from the
//! previous frame), motion copy, fill, two-colour pattern, raw, runs along
//! a scan pattern, intra or inter DCT, motion plus residue, or a 16×16
//! block decoded at 8×8 and doubled.

mod bits;
pub mod tables;

use std::fmt;

use bits::Bits;
pub use tables::{TableError, Tables};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    NotBink,
    Truncated,
    Invalid(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotBink => write!(f, "not a Bink file"),
            Error::Truncated => write!(f, "Bink data truncated"),
            Error::Invalid(s) => write!(f, "invalid Bink data: {s}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

// ---- container -------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Header {
    /// Revision letter (`b'i'` for this game).
    pub revision: u8,
    pub frames: u32,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub flags: u32,
    pub audio_tracks: u32,
    /// Frame offsets (bit 0 = keyframe), `frames + 1` of them.
    pub offsets: Vec<u32>,
}

const FLAG_ALPHA: u32 = 0x0010_0000;

fn u32_at(d: &[u8], o: usize) -> Result<u32> {
    d.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).ok_or(Error::Truncated)
}

impl Header {
    pub fn parse(d: &[u8]) -> Result<Header> {
        if d.get(0..3) != Some(b"BIK") {
            return Err(Error::NotBink);
        }
        let revision = d[3];
        let frames = u32_at(d, 8)?;
        let width = u32_at(d, 20)?;
        let height = u32_at(d, 24)?;
        let (fps_num, fps_den) = (u32_at(d, 28)?, u32_at(d, 32)?);
        let flags = u32_at(d, 36)?;
        let audio_tracks = u32_at(d, 40)?;
        if frames > 1_000_000 || audio_tracks > 256 || width == 0 || height == 0 || width > 4096 || height > 4096 {
            return Err(Error::Invalid("header"));
        }
        let index = 44 + 12 * audio_tracks as usize;
        let offsets = (0..=frames as usize).map(|i| u32_at(d, index + 4 * i)).collect::<Result<_>>()?;
        Ok(Header { revision, frames, width, height, fps_num, fps_den, flags, audio_tracks, offsets })
    }

    pub fn is_keyframe(&self, i: usize) -> bool {
        self.offsets[i] & 1 != 0
    }

    /// The video part of frame `i` (audio packets skipped).
    pub fn video_packet<'a>(&self, d: &'a [u8], i: usize) -> Result<&'a [u8]> {
        let start = (self.offsets[i] & !1) as usize;
        let end = (self.offsets[i + 1] & !1) as usize;
        let mut p = d.get(start..end).ok_or(Error::Truncated)?;
        for _ in 0..self.audio_tracks {
            let size = u32_at(p, 0)? as usize;
            p = p.get(4 + size..).ok_or(Error::Truncated)?;
        }
        Ok(p)
    }

    /// Milliseconds per frame.
    pub fn frame_ms(&self) -> f64 {
        1000.0 * self.fps_den as f64 / self.fps_num.max(1) as f64
    }
}

// ---- Huffman trees -----------------------------------------------------------

/// One of the 16 code sets as a lookup table on `max` peeked bits.
struct Vlc {
    max: u32,
    table: Vec<(u8, u8)>,
}

impl Vlc {
    fn new(lens: &[u8; 16], codes: &[u8; 16]) -> Vlc {
        let max = lens.iter().copied().max().unwrap_or(1) as u32;
        let mut table = vec![(0u8, max as u8); 1 << max];
        for s in 0..16 {
            let (l, c) = (lens[s] as u32, codes[s] as u32);
            for hi in 0..(1u32 << (max - l)) {
                table[((hi << l) | c) as usize] = (s as u8, l as u8);
            }
        }
        Vlc { max, table }
    }
}

/// A tree as used by a bundle: which code set, and its symbol order.
#[derive(Clone, Copy)]
struct Tree {
    vlc: usize,
    syms: [u8; 16],
}

impl Default for Tree {
    fn default() -> Tree {
        Tree { vlc: 0, syms: std::array::from_fn(|i| i as u8) }
    }
}

/// Merges two sorted halves `src[..size]`, `src[size..2*size]`, choosing
/// by bits.
fn merge(b: &mut Bits, dst: &mut [u8], src: &[u8], size: usize) {
    let (mut i, mut j, mut o) = (0, size, 0);
    while i < size && j < 2 * size {
        if !b.bit() {
            dst[o] = src[i];
            i += 1;
        } else {
            dst[o] = src[j];
            j += 1;
        }
        o += 1;
    }
    while i < size {
        dst[o] = src[i];
        i += 1;
        o += 1;
    }
    while j < 2 * size {
        dst[o] = src[j];
        j += 1;
        o += 1;
    }
}

fn read_tree(b: &mut Bits) -> Tree {
    let vlc = b.read(4) as usize;
    let mut syms: [u8; 16] = std::array::from_fn(|i| i as u8);
    if vlc == 0 {
        return Tree { vlc, syms };
    }
    if b.bit() {
        // An explicit list of the first symbols, the rest in order.
        let mut len = b.read(3) as usize;
        let mut used = [false; 16];
        for s in syms.iter_mut().take(len + 1) {
            *s = b.read(4) as u8;
            used[*s as usize] = true;
        }
        for (i, &u) in used.iter().enumerate() {
            if len >= 15 {
                break;
            }
            if !u {
                len += 1;
                syms[len] = i as u8;
            }
        }
    } else {
        // A merge sort of 0..16 driven by bits.
        let depth = b.read(2) as usize;
        let mut input: [u8; 16] = std::array::from_fn(|i| i as u8);
        let mut out = [0u8; 16];
        for i in 0..=depth {
            let size = 1 << i;
            for t in (0..16).step_by(size * 2) {
                merge(b, &mut out[t..t + 2 * size], &input[t..t + 2 * size], size);
            }
            std::mem::swap(&mut input, &mut out);
        }
        syms = input;
    }
    Tree { vlc, syms }
}

// ---- bundles -----------------------------------------------------------------

const BLOCK_TYPES: usize = 0;
const SUB_BLOCK_TYPES: usize = 1;
const COLORS: usize = 2;
const PATTERN: usize = 3;
const X_OFF: usize = 4;
const Y_OFF: usize = 5;
const INTRA_DC: usize = 6;
const INTER_DC: usize = 7;
const RUN: usize = 8;

#[derive(Default)]
struct Bundle {
    /// Bits of the "how many values follow" count.
    len: u32,
    tree: Tree,
    data: Vec<i32>,
    /// Decoding position, or None when the bundle is finished for the plane.
    dec: Option<usize>,
    /// Reading position.
    ptr: usize,
}

impl Bundle {
    /// The count of values to decode now, or None when nothing is due
    /// (values left over, or the bundle is finished).
    fn due(&mut self, b: &mut Bits) -> Result<Option<(usize, usize)>> {
        let Some(dec) = self.dec else { return Ok(None) };
        if dec > self.ptr {
            return Ok(None);
        }
        let t = b.read(self.len) as usize;
        if t == 0 {
            self.dec = None;
            return Ok(None);
        }
        if dec + t > self.data.len() {
            return Err(Error::Invalid("bundle overflow"));
        }
        Ok(Some((dec, t)))
    }

    fn next(&mut self) -> Result<i32> {
        let v = *self.data.get(self.ptr).ok_or(Error::Invalid("bundle underflow"))?;
        if self.dec.is_some_and(|d| self.ptr >= d) {
            return Err(Error::Invalid("bundle underflow"));
        }
        self.ptr += 1;
        Ok(v)
    }
}

const BLOCK_RUNS: [usize; 4] = [4, 8, 12, 32];

/// log2, rounded down.
fn log2(x: u32) -> u32 {
    31 - x.max(1).leading_zeros()
}

// ---- decoder -------------------------------------------------------------------

/// One plane, padded to whole blocks.
#[derive(Clone)]
pub struct Plane {
    pub stride: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

pub struct Decoder {
    pub header: Header,
    vlcs: Vec<Vlc>,
    scan: [u8; 64],
    patterns: [[u8; 64]; 16],
    intra_q: [[i32; 64]; 16],
    inter_q: [[i32; 64]; 16],
    bundles: [Bundle; 9],
    col_high: [Tree; 16],
    col_last: usize,
    /// Current frame: Y, U, V.
    pub planes: [Plane; 3],
    /// The previous frame (double buffering: swapped, never copied).
    prev: [Plane; 3],
    has_prev: bool,
    pub frame_num: u32,
}

const SKIP: i32 = 0;
const SCALED: i32 = 1;
const MOTION: i32 = 2;
const RUN_BLOCK: i32 = 3;
const RESIDUE: i32 = 4;
const INTRA: i32 = 5;
const FILL: i32 = 6;
const INTER: i32 = 7;
const PATTERN_BLOCK: i32 = 8;
const RAW: i32 = 9;

impl Decoder {
    pub fn new(header: Header, tables: &Tables) -> Result<Decoder> {
        if header.flags & FLAG_ALPHA != 0 {
            return Err(Error::Invalid("alpha planes are not supported"));
        }
        if header.revision <= b'b' {
            return Err(Error::Invalid("revision b is not supported"));
        }
        let (w, h) = (header.width as usize, header.height as usize);
        let plane = |chroma: bool| {
            let (bw, bh) = if chroma { ((w + 15) >> 4, (h + 15) >> 4) } else { ((w + 7) >> 3, (h + 7) >> 3) };
            Plane { stride: bw * 8, height: bh * 8, data: vec![0; bw * 8 * bh * 8] }
        };
        let blocks = ((w + 7) >> 3) * ((h + 7) >> 3);
        let mut bundles: [Bundle; 9] = Default::default();
        for b in bundles.iter_mut() {
            b.data = vec![0; blocks * 64];
        }
        Ok(Decoder {
            vlcs: (0..16).map(|i| Vlc::new(&tables.lens[i], &tables.codes[i])).collect(),
            scan: tables.scan,
            patterns: tables.patterns,
            intra_q: tables.intra,
            inter_q: tables.inter,
            bundles,
            col_high: [Tree::default(); 16],
            col_last: 0,
            planes: [plane(false), plane(true), plane(true)],
            prev: [plane(false), plane(true), plane(true)],
            has_prev: false,
            frame_num: 0,
            header,
        })
    }

    #[inline]
    fn huff(&self, b: &mut Bits, tree: Tree) -> u32 {
        let v = &self.vlcs[tree.vlc];
        let (s, l) = v.table[b.peek(v.max) as usize];
        b.skip(l as u32);
        tree.syms[s as usize] as u32
    }

    /// Decodes one frame's video packet into [`Decoder::planes`].
    pub fn decode(&mut self, packet: &[u8]) -> Result<()> {
        let mut b = Bits::new(packet);
        let total = packet.len() * 8;
        // The last frame becomes the reference; its old buffer is
        // overwritten completely by this frame (every block is coded).
        if self.has_prev || self.frame_num > 0 {
            std::mem::swap(&mut self.planes, &mut self.prev);
            self.has_prev = true;
        }
        if self.header.revision >= b'i' {
            b.skip(32);
        }
        self.frame_num += 1;
        let swap = self.header.revision >= b'h';
        for plane in 0..3 {
            let idx = if plane == 0 || !swap { plane } else { plane ^ 3 };
            self.decode_plane(&mut b, idx, plane != 0)?;
            if b.position() >= total {
                break;
            }
        }
        Ok(())
    }

    fn init_lengths(&mut self, width: u32, bw: u32) {
        let width = (width + 7) & !7;
        let l = |x: u32| log2(x + 511) + 1;
        self.bundles[BLOCK_TYPES].len = l(width >> 3);
        self.bundles[SUB_BLOCK_TYPES].len = l(width >> 4);
        self.bundles[COLORS].len = l(bw * 64);
        for i in [INTRA_DC, INTER_DC, X_OFF, Y_OFF] {
            self.bundles[i].len = l(width >> 3);
        }
        self.bundles[PATTERN].len = l(bw << 3);
        self.bundles[RUN].len = l(bw * 48);
    }

    fn read_bundle(&mut self, b: &mut Bits, n: usize) {
        if n == COLORS {
            for tree in self.col_high.iter_mut() {
                *tree = read_tree(b);
            }
            self.col_last = 0;
        }
        if n != INTRA_DC && n != INTER_DC {
            self.bundles[n].tree = read_tree(b);
        }
        self.bundles[n].dec = Some(0);
        self.bundles[n].ptr = 0;
    }

    fn read_block_types(&mut self, b: &mut Bits, n: usize) -> Result<()> {
        let Some((dec, t)) = self.bundles[n].due(b)? else { return Ok(()) };
        let tree = self.bundles[n].tree;
        let mut o = dec;
        if b.bit() {
            let v = b.read(4) as i32;
            self.bundles[n].data[o..o + t].fill(v);
            o += t;
        } else {
            let mut last = 0;
            while o < dec + t {
                let v = self.huff(b, tree) as i32;
                if v < 12 {
                    last = v;
                    self.bundles[n].data[o] = v;
                    o += 1;
                } else {
                    let run = BLOCK_RUNS[(v - 12) as usize];
                    if dec + t - o < run {
                        return Err(Error::Invalid("block type run"));
                    }
                    self.bundles[n].data[o..o + run].fill(last);
                    o += run;
                }
            }
        }
        self.bundles[n].dec = Some(o);
        Ok(())
    }

    fn read_colors(&mut self, b: &mut Bits) -> Result<()> {
        let Some((dec, t)) = self.bundles[COLORS].due(b)? else { return Ok(()) };
        let tree = self.bundles[COLORS].tree;
        let old = self.header.revision < b'i';
        let colour = |s: &mut Decoder, b: &mut Bits| {
            s.col_last = s.huff(b, s.col_high[s.col_last]) as usize;
            let mut v = ((s.col_last << 4) as u32 | s.huff(b, tree)) as i32;
            if old {
                let sign = (v as u8 as i8 as i32) >> 7;
                v = (((v & 0x7f) ^ sign) - sign) + 0x80;
            }
            v & 0xff
        };
        if b.bit() {
            let v = colour(self, b);
            self.bundles[COLORS].data[dec..dec + t].fill(v);
        } else {
            for o in dec..dec + t {
                let v = colour(self, b);
                self.bundles[COLORS].data[o] = v;
            }
        }
        self.bundles[COLORS].dec = Some(dec + t);
        Ok(())
    }

    fn read_patterns(&mut self, b: &mut Bits) -> Result<()> {
        let Some((dec, t)) = self.bundles[PATTERN].due(b)? else { return Ok(()) };
        let tree = self.bundles[PATTERN].tree;
        for o in dec..dec + t {
            let lo = self.huff(b, tree);
            let hi = self.huff(b, tree);
            self.bundles[PATTERN].data[o] = (lo | hi << 4) as i32;
        }
        self.bundles[PATTERN].dec = Some(dec + t);
        Ok(())
    }

    fn read_motion(&mut self, b: &mut Bits, n: usize) -> Result<()> {
        let Some((dec, t)) = self.bundles[n].due(b)? else { return Ok(()) };
        let tree = self.bundles[n].tree;
        if b.bit() {
            let mut v = b.read(4) as i32;
            if v != 0 && b.bit() {
                v = -v;
            }
            self.bundles[n].data[dec..dec + t].fill(v);
        } else {
            for o in dec..dec + t {
                let mut v = self.huff(b, tree) as i32;
                if v != 0 && b.bit() {
                    v = -v;
                }
                self.bundles[n].data[o] = v;
            }
        }
        self.bundles[n].dec = Some(dec + t);
        Ok(())
    }

    fn read_runs(&mut self, b: &mut Bits) -> Result<()> {
        let Some((dec, t)) = self.bundles[RUN].due(b)? else { return Ok(()) };
        let tree = self.bundles[RUN].tree;
        if b.bit() {
            let v = b.read(4) as i32;
            self.bundles[RUN].data[dec..dec + t].fill(v);
        } else {
            for o in dec..dec + t {
                let v = self.huff(b, tree) as i32;
                self.bundles[RUN].data[o] = v;
            }
        }
        self.bundles[RUN].dec = Some(dec + t);
        Ok(())
    }

    fn read_dcs(&mut self, b: &mut Bits, n: usize, signed: bool) -> Result<()> {
        let Some((dec, len)) = self.bundles[n].due(b)? else { return Ok(()) };
        let bits = 11 - signed as u32;
        let mut v = b.read(bits) as i32;
        if v != 0 && signed && b.bit() {
            v = -v;
        }
        let data = &mut self.bundles[n].data;
        let mut o = dec;
        data[o] = v;
        o += 1;
        let rest = len - 1;
        let mut i = 0;
        while i < rest {
            let n2 = (rest - i).min(8);
            let size = b.read(4);
            for _ in 0..n2 {
                if size != 0 {
                    let mut d = b.read(size) as i32;
                    if d != 0 && b.bit() {
                        d = -d;
                    }
                    v += d;
                    if !(-32768..=32767).contains(&v) {
                        return Err(Error::Invalid("DC out of range"));
                    }
                }
                data[o] = v;
                o += 1;
            }
            i += 8;
        }
        self.bundles[n].dec = Some(o);
        Ok(())
    }

    /// Reads DCT coefficients into `block` (natural order); returns the
    /// quantiser index and the coefficient indices set.
    fn read_dct(&self, b: &mut Bits, block: &mut [i32; 64], idx: &mut Vec<usize>) -> Result<usize> {
        let mut coef = [0usize; 128];
        let mut mode = [0u8; 128];
        let (mut start, mut end) = (64usize, 64usize);
        for (c, md) in [(4, 0), (24, 0), (44, 0), (1, 3), (2, 3), (3, 3)] {
            coef[end] = c;
            mode[end] = md;
            end += 1;
        }
        let read_value = |b: &mut Bits, bits: i32| -> i32 {
            if bits == 0 {
                1 - ((b.bit() as i32) << 1)
            } else {
                let t = (b.read(bits as u32) | 1 << bits) as i32;
                if b.bit() { -t } else { t }
            }
        };
        let mut bits = b.read(4) as i32 - 1;
        while bits >= 0 {
            let mut pos = start;
            while pos < end {
                if (mode[pos] == 0 && coef[pos] == 0) || !b.bit() {
                    pos += 1;
                    continue;
                }
                let mut c = coef[pos];
                match mode[pos] {
                    0 | 2 => {
                        if mode[pos] == 0 {
                            coef[pos] = c + 4;
                            mode[pos] = 1;
                        } else {
                            coef[pos] = 0;
                            mode[pos] = 0;
                            pos += 1;
                        }
                        for _ in 0..4 {
                            if b.bit() {
                                start -= 1;
                                coef[start] = c;
                                mode[start] = 3;
                            } else {
                                block[self.scan[c] as usize] = read_value(b, bits);
                                idx.push(c);
                            }
                            c += 1;
                        }
                    }
                    1 => {
                        mode[pos] = 2;
                        for _ in 0..3 {
                            c += 4;
                            coef[end] = c;
                            mode[end] = 2;
                            end += 1;
                        }
                    }
                    _ => {
                        block[self.scan[c] as usize] = read_value(b, bits);
                        idx.push(c);
                        coef[pos] = 0;
                        mode[pos] = 0;
                        pos += 1;
                    }
                }
                if end > 128 || start == 0 {
                    return Err(Error::Invalid("coefficient list"));
                }
            }
            bits -= 1;
        }
        Ok(b.read(4) as usize)
    }

    fn unquantise(&self, block: &mut [i32; 64], q: &[i32; 64], idx: &[usize]) {
        block[0] = block[0].wrapping_mul(q[0]) >> 11;
        for &i in idx {
            let p = self.scan[i] as usize;
            block[p] = block[p].wrapping_mul(q[i]) >> 11;
        }
    }

    /// Residue after motion compensation (bit-plane coded).
    fn read_residue(&self, b: &mut Bits, block: &mut [i32; 64], mut masks: i32) {
        let mut coef = [0usize; 128];
        let mut mode = [0u8; 128];
        let (mut start, mut end) = (64usize, 64usize);
        for (c, md) in [(4, 0), (24, 0), (44, 0), (0, 2)] {
            coef[end] = c;
            mode[end] = md;
            end += 1;
        }
        let mut nz: Vec<usize> = Vec::with_capacity(64);
        let mut mask = 1i32 << b.read(3);
        while mask != 0 {
            for &p in &nz {
                if !b.bit() {
                    continue;
                }
                if block[p] < 0 {
                    block[p] -= mask;
                } else {
                    block[p] += mask;
                }
                masks -= 1;
                if masks < 0 {
                    return;
                }
            }
            let mut pos = start;
            while pos < end {
                if (coef[pos] == 0 && mode[pos] == 0) || !b.bit() {
                    pos += 1;
                    continue;
                }
                let mut c = coef[pos];
                match mode[pos] {
                    0 | 2 => {
                        if mode[pos] == 0 {
                            coef[pos] = c + 4;
                            mode[pos] = 1;
                        } else {
                            coef[pos] = 0;
                            mode[pos] = 0;
                            pos += 1;
                        }
                        for _ in 0..4 {
                            if b.bit() {
                                start -= 1;
                                coef[start] = c;
                                mode[start] = 3;
                            } else {
                                let p = self.scan[c] as usize;
                                nz.push(p);
                                block[p] = if b.bit() { -mask } else { mask };
                                masks -= 1;
                                if masks < 0 {
                                    return;
                                }
                            }
                            c += 1;
                        }
                    }
                    1 => {
                        mode[pos] = 2;
                        for _ in 0..3 {
                            c += 4;
                            coef[end] = c;
                            mode[end] = 2;
                            end += 1;
                        }
                    }
                    _ => {
                        let p = self.scan[c] as usize;
                        nz.push(p);
                        block[p] = if b.bit() { -mask } else { mask };
                        coef[pos] = 0;
                        mode[pos] = 0;
                        pos += 1;
                        masks -= 1;
                        if masks < 0 {
                            return;
                        }
                    }
                }
                if end >= 128 || start == 0 {
                    return;
                }
            }
            mask >>= 1;
        }
    }

    fn decode_plane(&mut self, b: &mut Bits, idx: usize, chroma: bool) -> Result<()> {
        let (w, h) = (self.header.width as usize, self.header.height as usize);
        let (bw, bh) = if chroma { ((w + 15) >> 4, (h + 15) >> 4) } else { ((w + 7) >> 3, (h + 7) >> 3) };
        let width = (w >> chroma as usize).max(8) as u32;
        self.init_lengths(width, bw as u32);
        for n in 0..9 {
            self.read_bundle(b, n);
        }
        let stride = self.planes[idx].stride;
        // Motion references read from the previous frame, or from this one
        // for the first frame.
        let mut cur = std::mem::take(&mut self.planes[idx].data);
        let prev_buf = std::mem::take(&mut self.prev[idx].data);
        let prev_owned = self.has_prev.then_some(prev_buf);
        // Motion sources may start anywhere up to the last block's corner.
        let ref_end = (bh - 1) * 8 * stride + (bw - 1) * 8;

        let result = (|| -> Result<()> {
            for by in 0..bh {
                self.read_block_types(b, BLOCK_TYPES)?;
                self.read_block_types(b, SUB_BLOCK_TYPES)?;
                self.read_colors(b)?;
                self.read_patterns(b)?;
                self.read_motion(b, X_OFF)?;
                self.read_motion(b, Y_OFF)?;
                self.read_dcs(b, INTRA_DC, false)?;
                self.read_dcs(b, INTER_DC, true)?;
                self.read_runs(b)?;
                let mut bx = 0;
                while bx < bw {
                    let o = by * 8 * stride + bx * 8;
                    let blk = self.bundles[BLOCK_TYPES].next()?;
                    if ((by & 1) != 0 || (bx & 1) != 0) && blk == SCALED {
                        bx += 2;
                        continue;
                    }
                    match blk {
                        SKIP => copy_block(&mut cur, prev_owned.as_deref(), o, o, stride),
                        SCALED => {
                            self.scaled_block(b, &mut cur, o, stride)?;
                            bx += 1;
                        }
                        MOTION => {
                            let src = self.motion_src(o, stride, ref_end)?;
                            copy_block(&mut cur, prev_owned.as_deref(), o, src, stride);
                        }
                        RUN_BLOCK => {
                            let mut px = [0u8; 64];
                            self.run_block(b, &mut px)?;
                            for (i, &v) in px.iter().enumerate() {
                                cur[o + (i >> 3) * stride + (i & 7)] = v;
                            }
                        }
                        RESIDUE => {
                            let src = self.motion_src(o, stride, ref_end)?;
                            copy_block(&mut cur, prev_owned.as_deref(), o, src, stride);
                            let mut block = [0i32; 64];
                            let masks = b.read(7) as i32;
                            self.read_residue(b, &mut block, masks);
                            for (i, &v) in block.iter().enumerate() {
                                let p = o + (i >> 3) * stride + (i & 7);
                                cur[p] = (cur[p] as i32).wrapping_add(v as i16 as i32) as u8;
                            }
                        }
                        INTRA => {
                            let mut block = [0i32; 64];
                            block[0] = self.bundles[INTRA_DC].next()?;
                            let mut idxs = Vec::with_capacity(64);
                            let q = self.read_dct(b, &mut block, &mut idxs)?;
                            let quant = self.intra_q[q & 15];
                            self.unquantise(&mut block, &quant, &idxs);
                            idct_put(&mut cur[o..], stride, &mut block);
                        }
                        FILL => {
                            let v = self.bundles[COLORS].next()? as u8;
                            for r in 0..8 {
                                cur[o + r * stride..o + r * stride + 8].fill(v);
                            }
                        }
                        INTER => {
                            let src = self.motion_src(o, stride, ref_end)?;
                            copy_block(&mut cur, prev_owned.as_deref(), o, src, stride);
                            let mut block = [0i32; 64];
                            block[0] = self.bundles[INTER_DC].next()?;
                            let mut idxs = Vec::with_capacity(64);
                            let q = self.read_dct(b, &mut block, &mut idxs)?;
                            let quant = self.inter_q[q & 15];
                            self.unquantise(&mut block, &quant, &idxs);
                            idct_add(&mut cur[o..], stride, &mut block);
                        }
                        PATTERN_BLOCK => {
                            let c0 = self.bundles[COLORS].next()? as u8;
                            let c1 = self.bundles[COLORS].next()? as u8;
                            for r in 0..8 {
                                let mut v = self.bundles[PATTERN].next()?;
                                for x in 0..8 {
                                    cur[o + r * stride + x] = if v & 1 != 0 { c1 } else { c0 };
                                    v >>= 1;
                                }
                            }
                        }
                        RAW => {
                            for r in 0..8 {
                                for x in 0..8 {
                                    cur[o + r * stride + x] = self.bundles[COLORS].next()? as u8;
                                }
                            }
                        }
                        _ => return Err(Error::Invalid("block type")),
                    }
                    bx += 1;
                }
            }
            Ok(())
        })();
        self.planes[idx].data = cur;
        self.prev[idx].data = prev_owned.unwrap_or_default();
        if self.prev[idx].data.is_empty() {
            self.prev[idx].data = vec![0; self.planes[idx].data.len()];
        }
        b.align32();
        result
    }

    /// Source offset of a motion-compensated block.
    fn motion_src(&mut self, o: usize, stride: usize, ref_end: usize) -> Result<usize> {
        let x = self.bundles[X_OFF].next()? as i8 as isize;
        let y = self.bundles[Y_OFF].next()? as i8 as isize;
        let src = o as isize + x + y * stride as isize;
        if src < 0 || src as usize > ref_end {
            return Err(Error::Invalid("motion vector out of the frame"));
        }
        Ok(src as usize)
    }

    fn run_block(&mut self, b: &mut Bits, px: &mut [u8; 64]) -> Result<()> {
        let scan = self.patterns[b.read(4) as usize];
        let mut i = 0usize;
        let mut s = 0usize;
        loop {
            let run = self.bundles[RUN].next()? as usize + 1;
            i += run;
            if i > 64 {
                return Err(Error::Invalid("run past the block"));
            }
            if b.bit() {
                let v = self.bundles[COLORS].next()? as u8;
                for _ in 0..run {
                    px[scan[s] as usize] = v;
                    s += 1;
                }
            } else {
                for _ in 0..run {
                    px[scan[s] as usize] = self.bundles[COLORS].next()? as u8;
                    s += 1;
                }
            }
            if i >= 63 {
                break;
            }
        }
        if i == 63 {
            px[scan[s] as usize] = self.bundles[COLORS].next()? as u8;
        }
        Ok(())
    }

    /// A 16×16 block coded at 8×8 and doubled.
    fn scaled_block(&mut self, b: &mut Bits, cur: &mut [u8], o: usize, stride: usize) -> Result<()> {
        let mut px = [0u8; 64];
        match self.bundles[SUB_BLOCK_TYPES].next()? {
            RUN_BLOCK => self.run_block(b, &mut px)?,
            INTRA => {
                let mut block = [0i32; 64];
                block[0] = self.bundles[INTRA_DC].next()?;
                let mut idxs = Vec::with_capacity(64);
                let q = self.read_dct(b, &mut block, &mut idxs)?;
                let quant = self.intra_q[q & 15];
                self.unquantise(&mut block, &quant, &idxs);
                idct_put(&mut px, 8, &mut block);
            }
            FILL => {
                let v = self.bundles[COLORS].next()? as u8;
                for r in 0..16 {
                    cur[o + r * stride..o + r * stride + 16].fill(v);
                }
                return Ok(());
            }
            PATTERN_BLOCK => {
                let c0 = self.bundles[COLORS].next()? as u8;
                let c1 = self.bundles[COLORS].next()? as u8;
                for r in 0..8 {
                    let mut v = self.bundles[PATTERN].next()?;
                    for x in 0..8 {
                        px[r * 8 + x] = if v & 1 != 0 { c1 } else { c0 };
                        v >>= 1;
                    }
                }
            }
            RAW => {
                for p in px.iter_mut() {
                    *p = self.bundles[COLORS].next()? as u8;
                }
            }
            _ => return Err(Error::Invalid("16x16 block type")),
        }
        for r in 0..8 {
            for x in 0..8 {
                let v = px[r * 8 + x];
                let d = o + 2 * r * stride + 2 * x;
                cur[d] = v;
                cur[d + 1] = v;
                cur[d + stride] = v;
                cur[d + stride + 1] = v;
            }
        }
        Ok(())
    }
}

/// Copies an 8×8 block from `prev` (or from `cur` itself for the first
/// frame) at `src` to `cur` at `dst`, row by row.
fn copy_block(cur: &mut [u8], prev: Option<&[u8]>, dst: usize, src: usize, stride: usize) {
    for r in 0..8 {
        let (d, s) = (dst + r * stride, src + r * stride);
        match prev {
            Some(p) => cur[d..d + 8].copy_from_slice(&p[s..s + 8]),
            None => cur.copy_within(s..s + 8, d),
        }
    }
}

// ---- inverse DCT -----------------------------------------------------------------

const A1: i32 = 2896; // (1/sqrt(2)) << 12
const A2: i32 = 2217;
const A3: i32 = 3784;
const A4: i32 = -5352;

#[inline]
fn mul(x: i32, y: i32) -> i32 {
    x.wrapping_mul(y) >> 11
}

/// One 1-D pass over 8 values `get(0..8)`, results through `put`.
#[inline]
fn idct_1d(s: [i32; 8]) -> [i32; 8] {
    let a0 = s[0] + s[4];
    let a1 = s[0] - s[4];
    let a2 = s[2] + s[6];
    let a3 = mul(A1, s[2] - s[6]);
    let a4 = s[5] + s[3];
    let a5 = s[5] - s[3];
    let a6 = s[1] + s[7];
    let a7 = s[1] - s[7];
    let b0 = a4 + a6;
    let b1 = mul(A3, a5 + a7);
    let b2 = mul(A4, a5) - b0 + b1;
    let b3 = mul(A1, a6 - a4) - b2;
    let b4 = mul(A2, a7) + b3 - b1;
    [
        a0 + a2 + b0,
        a1 + a3 - a2 + b2,
        a1 - a3 + a2 + b3,
        a0 - a2 - b4,
        a0 - a2 + b4,
        a1 - a3 + a2 - b3,
        a1 + a3 - a2 - b2,
        a0 + a2 - b0,
    ]
}

/// Columns, then rows; the row pass rounds and scales by 1/256.
fn idct(block: &[i32; 64]) -> [i32; 64] {
    let mut tmp = [0i32; 64];
    for c in 0..8 {
        if (1..8).all(|r| block[r * 8 + c] == 0) {
            for r in 0..8 {
                tmp[r * 8 + c] = block[c];
            }
        } else {
            let out = idct_1d(std::array::from_fn(|r| block[r * 8 + c]));
            for r in 0..8 {
                tmp[r * 8 + c] = out[r];
            }
        }
    }
    let mut res = [0i32; 64];
    for r in 0..8 {
        let out = idct_1d(std::array::from_fn(|c| tmp[r * 8 + c]));
        for c in 0..8 {
            res[r * 8 + c] = (out[c] + 0x7f) >> 8;
        }
    }
    res
}

fn idct_put(dst: &mut [u8], stride: usize, block: &mut [i32; 64]) {
    let res = idct(block);
    for r in 0..8 {
        for c in 0..8 {
            dst[r * stride + c] = res[r * 8 + c] as u8;
        }
    }
}

fn idct_add(dst: &mut [u8], stride: usize, block: &mut [i32; 64]) {
    let res = idct(block);
    for r in 0..8 {
        for c in 0..8 {
            let p = &mut dst[r * stride + c];
            *p = (*p as i32).wrapping_add(res[r * 8 + c]) as u8;
        }
    }
}
