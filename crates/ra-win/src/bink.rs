//! binkw32.dll: the game's video player calls, answered with our Bink
//! decoder (`ra-bink`, whose tables come from the game's own binkw32.dll).
//!
//! HBINK fields the game reads: +0 width, +4 height, +8 frames,
//! +0xc current frame (1-based).

use std::collections::HashMap;

use ra_bink::{Decoder, Header, Tables};
use ra_x86::{Flow, Machine};

use crate::{arg, cstr, ret, zero, Platform};

pub struct Video {
    pub start_ms: u64,
    pub header: Header,
    data: Vec<u8>,
    decoder: Option<Decoder>,
    /// Index of the frame in the decoder's planes.
    decoded: Option<usize>,
}

#[derive(Default)]
pub struct Bink {
    pub tables: Option<Tables>,
    pub videos: HashMap<u32, Video>,
}

impl Bink {
    /// Loads the decoder tables from the game's binkw32.dll.
    pub fn load_tables(&mut self, dll: Option<Vec<u8>>) -> Result<(), String> {
        let dll = dll.ok_or("binkw32.dll not found in the game folder")?;
        self.tables = Some(Tables::from_dll(&dll).map_err(|e| e.to_string())?);
        Ok(())
    }
}

impl Video {
    /// Decodes up to frame `n` (0-based), from a keyframe if needed.
    fn decode_to(&mut self, n: usize) -> Result<(), String> {
        let Some(dec) = self.decoder.as_mut() else { return Ok(()) };
        if self.decoded == Some(n) {
            return Ok(());
        }
        let mut from = match self.decoded {
            Some(d) if d < n => d + 1,
            _ => (0..=n).rev().find(|&i| self.header.is_keyframe(i)).unwrap_or(0),
        };
        while from <= n {
            let packet = self.header.video_packet(&self.data, from).map_err(|e| e.to_string())?;
            dec.decode(packet).map_err(|e| format!("frame {from}: {e}"))?;
            self.decoded = Some(from);
            from += 1;
        }
        Ok(())
    }
}

/// Writes the decoded frame into a guest buffer in a Bink surface format
/// (`flags & 0xF`: 3 = 32-bit BGRA, 1 = 24-bit BGR, 9 = 555, 10 = 565).
#[allow(clippy::too_many_arguments)]
fn copy_to_buffer(v: &Video, m: &mut Machine, dest: u32, pitch: u32, dest_h: u32, x0: u32, y0: u32, flags: u32) {
    let Some(dec) = &v.decoder else { return };
    let (w, h) = (v.header.width as usize, v.header.height as usize);
    let bpp = match flags & 0xF {
        3..=6 => 4,
        1 | 2 => 3,
        _ => 2,
    };
    let rows = h.min(dest_h.saturating_sub(y0) as usize);
    let (yp, up, vp) = (&dec.planes[0], &dec.planes[1], &dec.planes[2]);
    let mut line = vec![0u8; w * bpp];
    for y in 0..rows {
        for x in 0..w {
            // BT.601, limited range, in 16.16 fixed point.
            let yy = (yp.data[y * yp.stride + x] as i32 - 16) * 76309;
            let u = up.data[(y / 2) * up.stride + x / 2] as i32 - 128;
            let vv = vp.data[(y / 2) * vp.stride + x / 2] as i32 - 128;
            let c = |f: i32| ((f + 32768) >> 16).clamp(0, 255) as u32;
            let r = c(yy + 104597 * vv);
            let g = c(yy - 25675 * u - 53279 * vv);
            let b = c(yy + 132201 * u);
            let o = x * bpp;
            match bpp {
                4 => line[o..o + 4].copy_from_slice(&(r << 16 | g << 8 | b).to_le_bytes()),
                3 => line[o..o + 3].copy_from_slice(&[b as u8, g as u8, r as u8]),
                _ => {
                    let px = if flags & 0xF == 9 {
                        (r >> 3) << 10 | (g >> 3) << 5 | b >> 3
                    } else {
                        (r >> 3) << 11 | (g >> 2) << 5 | b >> 3
                    };
                    line[o..o + 2].copy_from_slice(&(px as u16).to_le_bytes());
                }
            }
        }
        let a = dest + (y0 + y as u32) * pitch + x0 * bpp as u32;
        if let Ok(d) = m.mem.slice_mut(a, line.len() as u32) {
            d.copy_from_slice(&line);
        }
    }
}

pub fn call(p: &mut Platform, m: &mut Machine, name: &str) -> Flow {
    let args: [u32; 12] = std::array::from_fn(|i| arg(m, i as u32));
    let a = |n: u32| args[n as usize];
    let now = p.now(m);
    match name {
        "_BinkOpen@8" => {
            let f = cstr(m, a(0));
            // The game has just written the real header into the file
            // (our overlay), so reading through the VFS sees a valid file.
            let data = match p.vfs.open(&f, false, true) {
                Some(mut file) => {
                    let mut d = vec![0u8; p.vfs.size(&file) as usize];
                    let n = p.vfs.read(&mut file, &mut d);
                    d.truncate(n);
                    d
                }
                None => {
                    p.note(format!("BinkOpen: no such file {f}"));
                    return ret(0, 2);
                }
            };
            let header = match Header::parse(&data) {
                Ok(h) => h,
                Err(e) => {
                    p.note(format!("BinkOpen {f}: {e}"));
                    return ret(0, 2);
                }
            };
            let decoder = match &p.bink.tables {
                Some(t) => match Decoder::new(header.clone(), t) {
                    Ok(d) => Some(d),
                    Err(e) => {
                        p.note(format!("BinkOpen {f}: {e} (black frames)"));
                        None
                    }
                },
                None => None,
            };
            let hb = m.alloc(0x400);
            for (o, v) in [(0, header.width), (4, header.height), (8, header.frames), (0xc, 1), (0x14, header.fps_num), (0x18, header.fps_den)] {
                let _ = m.mem.write32(hb + o, v);
            }
            p.note(format!(
                "BinkOpen {f}: {}x{}, {} frames at {:.1} fps{}",
                header.width, header.height, header.frames,
                header.fps_num as f64 / header.fps_den.max(1) as f64,
                if decoder.is_some() { "" } else { " (no decoder: black)" }
            ));
            p.bink.videos.insert(hb, Video { start_ms: now, header, data, decoder, decoded: None });
            ret(hb, 2)
        }
        "_BinkClose@4" => {
            p.bink.videos.remove(&a(0));
            ret(0, 1)
        }
        "_BinkDoFrame@4" => {
            let n = m.mem.read32(a(0) + 0xc).unwrap_or(1).max(1) as usize - 1;
            if let Some(v) = p.bink.videos.get_mut(&a(0))
                && let Err(e) = v.decode_to(n) {
                    p.note(format!("Bink decode error: {e}"));
                }
            ret(0, 1)
        }
        "_BinkNextFrame@4" => {
            let n = m.mem.read32(a(0) + 0xc).unwrap_or(1);
            let _ = m.mem.write32(a(0) + 0xc, n + 1);
            ret(0, 1)
        }
        "_BinkGoto@12" => {
            let frame = a(1).max(1);
            let _ = m.mem.write32(a(0) + 0xc, frame);
            if let Some(v) = p.bink.videos.get_mut(&a(0)) {
                // Keep the clock consistent with the new position.
                let ms = ((frame - 1) as f64 * v.header.frame_ms()) as u64;
                v.start_ms = now.saturating_sub(ms);
            }
            ret(0, 3)
        }
        "_BinkWait@4" => {
            let n = m.mem.read32(a(0) + 0xc).unwrap_or(1).max(1) as u64;
            let wait = match p.bink.videos.get(&a(0)) {
                Some(v) => (now as f64) < v.start_ms as f64 + (n - 1) as f64 * v.header.frame_ms(),
                None => false,
            };
            if wait {
                // The game spins until the next frame is due: that is idle
                // time, so let the clock pass instead of burning steps.
                p.idle(1);
            }
            ret(wait as u32, 1)
        }
        "_BinkCopyToBuffer@28" => {
            // (h, dest, pitch, dest height, x, y, flags)
            match p.bink.videos.get(&a(0)) {
                Some(v) if v.decoder.is_some() => copy_to_buffer(v, m, a(1), a(2), a(3), a(4), a(5), a(6)),
                _ => {
                    let rows = m.mem.read32(a(0) + 4).unwrap_or(0).min(a(3));
                    zero(m, a(1), a(2) * rows);
                }
            }
            ret(0, 7)
        }
        "_BinkCopyToBufferRect@44" => {
            // (h, dest, pitch, dest height, x, y, srcx, srcy, w, h, flags):
            // the whole frame for now.
            if let Some(v) = p.bink.videos.get(&a(0)) {
                copy_to_buffer(v, m, a(1), a(2), a(3), a(4), a(5), a(10));
            }
            ret(0, 11)
        }
        _ => Flow::Stop(format!("unimplemented: {name}")),
    }
}
