//! DirectDraw 7: a 1024×768 display in 16-bit (RGB565) or 32-bit (XRGB)
//! colour. Surfaces are plain guest memory, so the game's own software
//! renderer draws straight into them. Flip swaps the primary and back
//! buffer memory and records a frame.
//!
//! 24-bit modes are refused, as on most cards of the time. The game tries
//! 24-bit first for its "Video definition: high" setting; modern Windows
//! accepts it but hands out 32-bit surfaces, which is what scrambles the
//! picture on today's systems.

use ra_x86::{Flow, Machine};

use crate::com::{new_object, Iface};
use crate::{arg, ret, zero, Platform};

pub const SCREEN_W: u32 = 1024;
pub const SCREEN_H: u32 = 768;

pub struct Surface {
    pub w: u32,
    pub h: u32,
    /// Bytes per pixel: 2 (RGB565) or 4 (XRGB8888).
    pub bpp: u32,
    pub pitch: u32,
    /// Guest address of the pixels (RGB565).
    pub mem: u32,
    pub caps: u32,
    pub primary: bool,
    pub back: Option<u32>,
    pub src_key: Option<(u32, u32)>,
}

#[derive(Default)]
pub struct DDraw {
    pub surfaces: Vec<Surface>,
    pub primary: Option<u32>,
    /// Frames presented (Flip, or Blt onto the primary surface).
    pub frames: u64,
    pub gamma: Option<Vec<u16>>,
    pub mode: (u32, u32, u32),
}

impl DDraw {
    /// Bytes per pixel of the current display mode.
    pub fn bpp(&self) -> u32 {
        if self.mode.2 == 32 { 4 } else { 2 }
    }

    /// The picture currently on screen as 0xRRGGBB, with its size.
    pub fn screen(&self, m: &Machine) -> Option<(u32, u32, Vec<u32>)> {
        let s = &self.surfaces[self.primary? as usize];
        let mut out = Vec::with_capacity((s.w * s.h) as usize);
        for y in 0..s.h {
            let row = m.mem.slice(s.mem + y * s.pitch, s.w * s.bpp).ok()?;
            if s.bpp == 4 {
                out.extend(row.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes([c[0], c[1], c[2], 0])));
            } else {
                out.extend(row.as_chunks::<2>().0.iter().map(|c| {
                    let v = u16::from_le_bytes([c[0], c[1]]) as u32;
                    let (r, g, b) = ((v >> 11) & 31, (v >> 5) & 63, v & 31);
                    (r * 255 / 31) << 16 | (g * 255 / 63) << 8 | (b * 255 / 31)
                }));
            }
        }
        if let Some(g) = &self.gamma {
            // The display's gamma ramp (fades and the brightness slider).
            for v in out.iter_mut() {
                let (r, gg, b) = ((*v >> 16) & 0xff, (*v >> 8) & 0xff, *v & 0xff);
                let r = (g[r as usize] >> 8) as u32;
                let gg = (g[256 + gg as usize] >> 8) as u32;
                let b = (g[512 + b as usize] >> 8) as u32;
                *v = r << 16 | gg << 8 | b;
            }
        }
        Some((s.w, s.h, out))
    }
}

const DD_OK: u32 = 0;
const DDERR_GENERIC: u32 = 0x8000_4005;
const DDERR_NOPALETTEATTACHED: u32 = 0x8876_023C;
const DDERR_INVALIDMODE: u32 = 0x8876_0078;

/// DDSURFACEDESC2 for a surface (or the display mode when `s` is None).
#[allow(clippy::too_many_arguments)]
fn fill_desc(m: &mut Machine, d: u32, w: u32, h: u32, bpp: u32, pitch: u32, mem: u32, caps: u32) {
    zero(m, d, 0x7c);
    let w32 = |m: &mut Machine, o: u32, v: u32| {
        let _ = m.mem.write32(d + o, v);
    };
    w32(m, 0x00, 0x7c);
    w32(m, 0x04, 0x1 | 0x2 | 0x4 | 0x8 | 0x800 | 0x1000);
    w32(m, 0x08, h);
    w32(m, 0x0c, w);
    w32(m, 0x10, pitch);
    w32(m, 0x24, mem);
    fill_pixel_format(m, d + 0x48, bpp);
    w32(m, 0x68, caps);
}

fn fill_pixel_format(m: &mut Machine, pf: u32, bpp: u32) {
    zero(m, pf, 32);
    let f = if bpp == 4 {
        [(0, 32u32), (4, 0x40), (12, 32), (16, 0xFF_0000), (20, 0xFF00), (24, 0xFF)]
    } else {
        [(0, 32u32), (4, 0x40), (12, 16), (16, 0xF800), (20, 0x07E0), (24, 0x001F)]
    };
    for (o, v) in f {
        let _ = m.mem.write32(pf + o, v);
    }
}

fn rect(m: &Machine, a: u32, w: u32, h: u32) -> (i32, i32, i32, i32) {
    if a == 0 {
        return (0, 0, w as i32, h as i32);
    }
    let r = |o| m.mem.read32(a + o).unwrap_or(0) as i32;
    (r(0), r(4), r(8), r(12))
}

fn create_surface(p: &mut Platform, m: &mut Machine, w: u32, h: u32, caps: u32, primary: bool) -> u32 {
    let bpp = p.ddraw.bpp();
    let pitch = w * bpp;
    let mem = m.alloc(pitch * h);
    p.ddraw.surfaces.push(Surface { w, h, bpp, pitch, mem, caps, primary, back: None, src_key: None });
    p.ddraw.surfaces.len() as u32 - 1
}

/// Copies (and stretches with nearest neighbour) a rectangle between
/// surfaces, skipping source pixels within the colour key range.
#[allow(clippy::too_many_arguments)]
fn blit(
    m: &mut Machine,
    dst: (u32, u32, u32, u32),
    d: (i32, i32, i32, i32),
    src: (u32, u32, u32, u32),
    s: (i32, i32, i32, i32),
    key: Option<(u32, u32)>,
    bpp: u32,
) {
    let (dmem, dpitch, dw, dh) = dst;
    let (smem, spitch, sw, sh) = src;
    let bp = bpp as usize;
    let (dwid, dhei) = (d.2 - d.0, d.3 - d.1);
    let (swid, shei) = (s.2 - s.0, s.3 - s.1);
    if dwid <= 0 || dhei <= 0 || swid <= 0 || shei <= 0 {
        return;
    }
    // Plain copy (no key, no stretch, fully inside both surfaces): rows.
    let inside = |r: (i32, i32, i32, i32), w: u32, h: u32| r.0 >= 0 && r.1 >= 0 && r.2 <= w as i32 && r.3 <= h as i32;
    if key.is_none() && dwid == swid && dhei == shei && inside(d, dw, dh) && inside(s, sw, sh) {
        for y in 0..dhei {
            let so = smem + (s.1 + y) as u32 * spitch + s.0 as u32 * bpp;
            let d_o = dmem + (d.1 + y) as u32 * dpitch + d.0 as u32 * bpp;
            let _ = m.mem.copy(so, d_o, dwid as u32 * bpp);
        }
        return;
    }
    for y in 0..dhei {
        let dy = d.1 + y;
        if dy < 0 || dy >= dh as i32 {
            continue;
        }
        let sy = s.1 + y * shei / dhei;
        if sy < 0 || sy >= sh as i32 {
            continue;
        }
        let srow = m.mem.slice(smem + sy as u32 * spitch, sw * bpp).map(|r| r.to_vec());
        let Ok(srow) = srow else { continue };
        let Ok(drow) = m.mem.slice_mut(dmem + dy as u32 * dpitch, dw * bpp) else { continue };
        for x in 0..dwid {
            let dx = d.0 + x;
            let sx = s.0 + x * swid / dwid;
            if dx < 0 || dx >= dw as i32 || sx < 0 || sx >= sw as i32 {
                continue;
            }
            let si = sx as usize * bp;
            let mut b = [0u8; 4];
            b[..bp].copy_from_slice(&srow[si..si + bp]);
            let v = u32::from_le_bytes(b);
            if let Some((lo, hi)) = key
                && v >= lo && v <= hi {
                    continue;
                }
            let di = dx as usize * bp;
            drow[di..di + bp].copy_from_slice(&b[..bp]);
        }
    }
}

fn surf_geom(p: &Platform, id: u32) -> (u32, u32, u32, u32) {
    let s = &p.ddraw.surfaces[id as usize];
    (s.mem, s.pitch, s.w, s.h)
}

fn presented(p: &mut Platform, id: u32) {
    if p.ddraw.surfaces.get(id as usize).is_some_and(|s| s.primary) {
        p.ddraw.frames += 1;
    }
}

pub fn call(p: &mut Platform, m: &mut Machine, iface: Iface, method: u32, id: u32) -> Flow {
    let args: [u32; 12] = std::array::from_fn(|i| arg(m, i as u32));
    let a = |n: u32| args[n as usize];
    match (iface, method) {
        // ---- IDirectDraw7 ---------------------------------------------------
        (Iface::DirectDraw, 3) => ret(DD_OK, 1), // Compact
        (Iface::DirectDraw, 4) => {
            let o = new_object(p, m, Iface::Clipper, 0);
            let _ = m.mem.write32(a(2), o);
            ret(DD_OK, 4)
        }
        (Iface::DirectDraw, 5) => {
            let o = new_object(p, m, Iface::Palette, 0);
            let _ = m.mem.write32(a(3), o);
            ret(DD_OK, 5)
        }
        (Iface::DirectDraw, 6) => {
            // CreateSurface(desc, out, outer)
            let d = a(1);
            let rd = |o| m.mem.read32(d + o).unwrap_or(0);
            let (flags, h, w, backs, caps) = (rd(4), rd(8), rd(12), rd(0x14), rd(0x68));
            let sid = if caps & 0x200 != 0 {
                let (mw, mh, _) = p.ddraw.mode;
                let (mw, mh) = if mw == 0 { (SCREEN_W, SCREEN_H) } else { (mw, mh) };
                let sid = create_surface(p, m, mw, mh, caps, true);
                if flags & 0x20 != 0 && backs > 0 {
                    let b = create_surface(p, m, mw, mh, 0x4 | 0x8 | 0x10, false);
                    p.ddraw.surfaces[sid as usize].back = Some(b);
                }
                p.ddraw.primary = Some(sid);
                sid
            } else {
                if w == 0 || h == 0 {
                    p.note(format!("CreateSurface without a size (flags {flags:#x}, caps {caps:#x})"));
                    return ret(DDERR_GENERIC, 4);
                }
                create_surface(p, m, w, h, caps, false)
            };
            let o = new_object(p, m, Iface::Surface, sid);
            let _ = m.mem.write32(a(2), o);
            ret(DD_OK, 4)
        }
        (Iface::DirectDraw, 8) => {
            // EnumDisplayModes(flags, desc, context, callback)
            let (ctx, cb) = (a(3), a(4));
            let d = m.alloc(0x7c);
            for (w, h) in [(640, 480), (800, 600), (1024, 768)] {
                fill_desc(m, d, w, h, 2, w * 2, 0, 0);
                match p.callback(m, cb, &[d, ctx]) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) => return Flow::Stop(format!("EnumDisplayModes callback: {e}")),
                }
            }
            ret(DD_OK, 5)
        }
        (Iface::DirectDraw, 10) => ret(DD_OK, 1), // FlipToGDISurface
        (Iface::DirectDraw, 11) => {
            // GetCaps(driver, hel)
            for c in [a(1), a(2)] {
                if c != 0 {
                    let size = m.mem.read32(c).unwrap_or(0x17c).max(4);
                    zero(m, c, size);
                    let _ = m.mem.write32(c, size);
                    let _ = m.mem.write32(c + 4, 0x40 | 0x200 | 0x40_0000); // BLT, STRETCH, COLORKEY
                    let _ = m.mem.write32(c + 8, 0x2_0000); // CAPS2_PRIMARYGAMMA
                }
            }
            ret(DD_OK, 3)
        }
        (Iface::DirectDraw, 12) => {
            let bpp = p.ddraw.bpp();
            fill_desc(m, a(1), SCREEN_W, SCREEN_H, bpp, SCREEN_W * bpp, 0, 0);
            ret(DD_OK, 2)
        }
        (Iface::DirectDraw, 13) => {
            if a(1) != 0 {
                let _ = m.mem.write32(a(1), 0);
            }
            ret(DD_OK, 3)
        }
        (Iface::DirectDraw, 15) => {
            let _ = m.mem.write32(a(1), 60);
            ret(DD_OK, 2)
        }
        (Iface::DirectDraw, 17) => {
            let _ = m.mem.write32(a(1), 1);
            ret(DD_OK, 2)
        }
        (Iface::DirectDraw, 19) => ret(DD_OK, 1), // RestoreDisplayMode
        (Iface::DirectDraw, 20) => ret(DD_OK, 3), // SetCooperativeLevel
        (Iface::DirectDraw, 21) => {
            if !(a(3) == 16 || (a(3) == 32 && p.cfg.true_colour)) {
                p.note(format!("SetDisplayMode({}x{}x{}) refused", a(1), a(2), a(3)));
                return ret(DDERR_INVALIDMODE, 6);
            }
            p.ddraw.mode = (a(1), a(2), a(3));
            p.note(format!("SetDisplayMode({}x{}x{})", a(1), a(2), a(3)));
            ret(DD_OK, 6)
        }
        (Iface::DirectDraw, 22) => ret(DD_OK, 3), // WaitForVerticalBlank
        (Iface::DirectDraw, 23) => {
            for o in [a(2), a(3)] {
                if o != 0 {
                    let _ = m.mem.write32(o, 64 << 20);
                }
            }
            ret(DD_OK, 4)
        }
        (Iface::DirectDraw, 25) | (Iface::DirectDraw, 26) => ret(DD_OK, 1),
        (Iface::DirectDraw, 27) => {
            zero(m, a(1), 0x440);
            ret(DD_OK, 3)
        }

        // ---- IDirectDrawSurface7 ---------------------------------------------------
        (Iface::Surface, 3) => ret(DD_OK, 2), // AddAttachedSurface
        (Iface::Surface, 5) => {
            // Blt(dstrect, src, srcrect, flags, fx)
            let (drect, src, srect, flags, fx) = (a(1), a(2), a(3), a(4), a(5));
            let dst = surf_geom(p, id);
            let bpp = p.ddraw.surfaces[id as usize].bpp;
            let bp = bpp as usize;
            let d = rect(m, drect, dst.2, dst.3);
            if flags & 0x400 != 0 {
                let color = m.mem.read32(fx + 0x50).unwrap_or(0).to_le_bytes();
                for y in d.1.max(0)..d.3.min(dst.3 as i32) {
                    if let Ok(row) = m.mem.slice_mut(dst.0 + y as u32 * dst.1, dst.2 * bpp) {
                        for x in d.0.max(0)..d.2.min(dst.2 as i32) {
                            row[x as usize * bp..(x as usize + 1) * bp].copy_from_slice(&color[..bp]);
                        }
                    }
                }
            } else if let Some(sid) = p.com.id(src) {
                let s = surf_geom(p, sid);
                let sr = rect(m, srect, s.2, s.3);
                let key = if flags & 0x1_0000 != 0 {
                    let lo = m.mem.read32(fx + 0x5c).unwrap_or(0);
                    let hi = m.mem.read32(fx + 0x60).unwrap_or(0);
                    Some((lo, hi))
                } else if flags & 0x8000 != 0 {
                    p.ddraw.surfaces[sid as usize].src_key
                } else {
                    None
                };
                blit(m, dst, d, s, sr, key, bpp);
            }
            presented(p, id);
            ret(DD_OK, 6)
        }
        (Iface::Surface, 7) => {
            // BltFast(x, y, src, srcrect, trans)
            let (x, y, src, srect, trans) = (a(1) as i32, a(2) as i32, a(3), a(4), a(5));
            let dst = surf_geom(p, id);
            if let Some(sid) = p.com.id(src) {
                let s = surf_geom(p, sid);
                let sr = rect(m, srect, s.2, s.3);
                let d = (x, y, x + sr.2 - sr.0, y + sr.3 - sr.1);
                let key = if trans & 1 != 0 { p.ddraw.surfaces[sid as usize].src_key } else { None };
                let bpp = p.ddraw.surfaces[id as usize].bpp;
                blit(m, dst, d, s, sr, key, bpp);
            }
            presented(p, id);
            ret(DD_OK, 6)
        }
        (Iface::Surface, 11) => {
            // Flip(target, flags): swap the primary and its back buffer.
            if let Some(b) = p.ddraw.surfaces[id as usize].back {
                let front = p.ddraw.surfaces[id as usize].mem;
                let back = p.ddraw.surfaces[b as usize].mem;
                p.ddraw.surfaces[id as usize].mem = back;
                p.ddraw.surfaces[b as usize].mem = front;
            }
            p.ddraw.frames += 1;
            ret(DD_OK, 3)
        }
        (Iface::Surface, 12) => {
            // GetAttachedSurface(caps, out)
            match p.ddraw.surfaces[id as usize].back {
                Some(b) => {
                    let o = new_object(p, m, Iface::Surface, b);
                    let _ = m.mem.write32(a(2), o);
                    ret(DD_OK, 3)
                }
                None => ret(0x8876_00FF, 3), // DDERR_NOTFOUND
            }
        }
        (Iface::Surface, 13) | (Iface::Surface, 18) => ret(DD_OK, 2), // GetBltStatus, GetFlipStatus
        (Iface::Surface, 14) => {
            let caps = p.ddraw.surfaces[id as usize].caps;
            zero(m, a(1), 16);
            let _ = m.mem.write32(a(1), caps);
            ret(DD_OK, 2)
        }
        (Iface::Surface, 16) => {
            let (lo, hi) = p.ddraw.surfaces[id as usize].src_key.unwrap_or((0, 0));
            let _ = m.mem.write32(a(2), lo);
            let _ = m.mem.write32(a(2) + 4, hi);
            ret(DD_OK, 3)
        }
        (Iface::Surface, 17) => {
            // GetDC: device context = surface id, for GetPixel/SetPixel.
            let _ = m.mem.write32(a(1), 0x00DC_0000 + id);
            ret(DD_OK, 2)
        }
        (Iface::Surface, 20) => ret(DDERR_NOPALETTEATTACHED, 2),
        (Iface::Surface, 21) => {
            let bpp = p.ddraw.surfaces[id as usize].bpp;
            fill_pixel_format(m, a(1), bpp);
            ret(DD_OK, 2)
        }
        (Iface::Surface, 22) | (Iface::Surface, 25) => {
            // GetSurfaceDesc(desc) / Lock(rect, desc, flags, event)
            let s = &p.ddraw.surfaces[id as usize];
            let (w, h, bpp, pitch, caps) = (s.w, s.h, s.bpp, s.pitch, s.caps);
            let (desc, mut mem) = if method == 22 { (a(1), s.mem) } else { (a(2), s.mem) };
            if method == 25 && a(1) != 0 {
                let r = rect(m, a(1), w, h);
                mem += r.1 as u32 * pitch + r.0 as u32 * bpp;
            }
            fill_desc(m, desc, w, h, bpp, pitch, mem, caps);
            ret(DD_OK, if method == 22 { 2 } else { 5 })
        }
        (Iface::Surface, 24) | (Iface::Surface, 27) => ret(DD_OK, 1), // IsLost, Restore
        (Iface::Surface, 26) => ret(DD_OK, 2),                         // ReleaseDC
        (Iface::Surface, 28) | (Iface::Surface, 31) => ret(DD_OK, 2), // SetClipper, SetPalette
        (Iface::Surface, 29) => {
            // SetColorKey(flags, key)
            if a(1) & 0x8 != 0 && a(2) != 0 {
                let lo = m.mem.read32(a(2)).unwrap_or(0);
                let hi = m.mem.read32(a(2) + 4).unwrap_or(0);
                p.ddraw.surfaces[id as usize].src_key = Some((lo, hi));
            }
            ret(DD_OK, 3)
        }
        (Iface::Surface, 32) => {
            presented(p, id);
            ret(DD_OK, 2) // Unlock
        }

        // ---- clipper, palette, gamma --------------------------------------------------
        (Iface::Clipper, 8) | (Iface::Clipper, 7) => ret(DD_OK, 3),
        (Iface::Palette, 6) => ret(DD_OK, 5),
        (Iface::Gamma, 3) => {
            // GetGammaRamp(flags, ramp): identity, or the last one set.
            let ramp = p.ddraw.gamma.clone().unwrap_or_else(|| {
                (0..3).flat_map(|_| (0..256u32).map(|i| (i * 257) as u16)).collect()
            });
            for (i, v) in ramp.iter().enumerate() {
                let _ = m.mem.write16(a(2) + 2 * i as u32, *v);
            }
            ret(DD_OK, 3)
        }
        (Iface::Gamma, 4) => {
            let ramp: Vec<u16> = (0..768).map(|i| m.mem.read16(a(2) + 2 * i).unwrap_or(0)).collect();
            p.ddraw.gamma = Some(ramp);
            ret(DD_OK, 3)
        }
        _ => Flow::Stop(format!("unimplemented: {iface:?} method {method}")),
    }
}

/// GDI GetPixel / SetPixel on a surface device context.
pub fn pixel(p: &mut Platform, m: &mut Machine, hdc: u32, x: u32, y: u32, set: Option<u32>) -> u32 {
    let id = hdc.wrapping_sub(0x00DC_0000);
    let Some(s) = p.ddraw.surfaces.get(id as usize) else { return 0xFFFF_FFFF };
    if x >= s.w || y >= s.h {
        return 0xFFFF_FFFF;
    }
    let a = s.mem + y * s.pitch + x * s.bpp;
    let wide = s.bpp == 4;
    if let Some(c) = set {
        let (r, g, b) = (c & 0xff, (c >> 8) & 0xff, (c >> 16) & 0xff);
        if wide {
            let _ = m.mem.write32(a, r << 16 | g << 8 | b);
        } else {
            let v = ((r >> 3) << 11 | (g >> 2) << 5 | (b >> 3)) as u16;
            let _ = m.mem.write16(a, v);
        }
    }
    if wide {
        let v = m.mem.read32(a).unwrap_or(0);
        return (v >> 16) & 0xff | (v & 0xff00) | (v & 0xff) << 16;
    }
    let v = m.mem.read16(a).unwrap_or(0) as u32;
    let (r, g, b) = ((v >> 11) & 31, (v >> 5) & 63, v & 31);
    (r * 255 / 31) | (g * 255 / 63) << 8 | (b * 255 / 31) << 16
}
