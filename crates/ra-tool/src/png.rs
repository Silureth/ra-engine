//! A minimal PNG writer (stored deflate blocks).

use std::path::Path;

/// Writes packed RGB bytes as a PNG.
pub fn write_rgb(path: &Path, w: u32, h: u32, rgb: &[u8]) -> std::io::Result<()> {
    // Minimal PNG writer (stored zlib blocks, no compression).
    fn crc(data: &[u8]) -> u32 {
        let mut c = !0u32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
            }
        }
        !c
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let mut body = kind.to_vec();
        body.extend(data);
        out.extend(&body);
        out.extend(crc(&body).to_be_bytes());
    }
    let mut raw = Vec::with_capacity((w * h * 3 + h) as usize);
    for y in 0..h as usize {
        raw.push(0);
        raw.extend(&rgb[y * w as usize * 3..(y + 1) * w as usize * 3]);
    }
    let mut z = vec![0x78, 0x01];
    let mut a: u32 = 1;
    let mut bsum: u32 = 0;
    for &c in &raw {
        a = (a + c as u32) % 65521;
        bsum = (bsum + a) % 65521;
    }
    let chunks: Vec<&[u8]> = raw.chunks(65535).collect();
    for (i, c) in chunks.iter().enumerate() {
        z.push((i + 1 == chunks.len()) as u8);
        z.extend((c.len() as u16).to_le_bytes());
        z.extend((!(c.len() as u16)).to_le_bytes());
        z.extend(*c);
    }
    z.extend(((bsum << 16) | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend(w.to_be_bytes());
    ihdr.extend(h.to_be_bytes());
    ihdr.extend([8, 2, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    std::fs::write(path, out)
}


/// Writes 0xRRGGBB pixels as an RGB PNG.
pub fn rgb888(path: &Path, w: u32, h: u32, px: &[u32]) -> std::io::Result<()> {
    let bytes: Vec<u8> = px
        .iter()
        .flat_map(|&v| {
            let (r, g, b) = ((v >> 16) & 0xff, (v >> 8) & 0xff, v & 0xff);
            [r as u8, g as u8, b as u8]
        })
        .collect();
    write_rgb(path, w, h, &bytes)
}
