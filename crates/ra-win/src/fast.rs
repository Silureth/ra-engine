//! Native versions of the game's hottest pure pixel loops.
//!
//! These are specific to one build of the executable (the GOG English
//! release), so each is installed only when the code bytes at its address
//! match; any other build simply runs everything interpreted. Each fast
//! path does exactly what the original does, calling back into the
//! original code for everything but the pixel loop.

use std::collections::HashMap;

use ra_x86::machine::{I64_LOW, EAX, EBP, EBX, ECX, EDI, EDX, ESI, ESP};
use ra_x86::{Flow, Machine};

use crate::{arg, Platform, Thunk};

/// How a fast path hands back control.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Replaces a whole function: returns to the caller.
    Call,
    /// Replaces a stretch of code inside a function: continues at `exit`.
    Jump { exit: u32 },
}

pub struct FastPath {
    pub name: &'static str,
    pub addr: u32,
    pub kind: Kind,
    /// A void function: eax is scratch too.
    pub void: bool,
    /// Length and FNV-1a hash of the original's first code bytes, to
    /// recognise the build (no bytes of the game itself are kept here).
    pub guard: (u32, u64),
    pub run: fn(&mut Platform, &mut Machine) -> Flow,
}

pub const FAST_PATHS: &[FastPath] = &[
    FastPath {
        name: "screen copy (work buffer -> back buffer)",
        addr: 0x0040_2b50,
        kind: Kind::Call,
        void: false,
        guard: (32, 0xc0ad_6a1f_bbf1_c74f),
        run: screen_copy,
    },
    FastPath {
        name: "C library __ftol (float -> int64, truncating)",
        addr: 0x0059_1a18,
        kind: Kind::Call,
        void: false,
        guard: (39, 0xab94_bdad_58fb_995a),
        run: ftol,
    },
    FastPath {
        name: "sprite scaler box sums (42f65c..42f783)",
        addr: 0x0042_f65c,
        kind: Kind::Jump { exit: 0x0042_f783 },
        void: false,
        guard: (32, 0xa41b_ca1d_4fc9_1ebc),
        run: box_sums,
    },
    FastPath {
        name: "sprite draw (scale + shadow/alpha blend, 42f420)",
        addr: 0x0042_f420,
        kind: Kind::Call,
        void: true,
        guard: (32, 0x3a5b_78b4_ca48_030e),
        run: sprite_draw,
    },
];

#[derive(Default, Debug, Clone)]
pub struct Stats {
    pub calls: u64,
    pub verified: u64,
    pub mismatches: u64,
    pub skipped: u64,
}

/// Hooks every fast path whose guard bytes match. Returns the names of
/// those installed.
pub fn install(p: &mut Platform, m: &mut Machine) -> Vec<&'static str> {
    let mut on = Vec::new();
    for (i, f) in FAST_PATHS.iter().enumerate() {
        let ok = m.mem.slice(f.addr, f.guard.0).is_ok_and(|b| fnv(b) == f.guard.1);
        if ok {
            m.hook(f.addr);
            p.thunks.insert(f.addr, Thunk::Fast(i));
            on.push(f.name);
        }
    }
    on
}

/// Runs fast path `i`; in verification mode, first runs the original from
/// the same state, undoes it, runs the native version, and compares every
/// register, flag, FPU register and written byte.
pub fn dispatch(p: &mut Platform, m: &mut Machine, i: usize) -> Flow {
    let f = &FAST_PATHS[i];
    p.fast_stats.entry(f.name).or_default().calls += 1;
    // Inside another fast path's verification, nested fast paths just run
    // (they are verified on their own).
    if !p.cfg.verify_fast || p.verifying {
        return (f.run)(p, m);
    }
    p.verifying = true;
    let flow = verify(p, m, i);
    p.verifying = false;
    flow
}

fn verify(p: &mut Platform, m: &mut Machine, i: usize) -> Flow {
    let f = &FAST_PATHS[i];
    let start = m.cpu.clone();
    let esp0 = start.r[ESP];
    let ret = m.mem.read32(esp0).unwrap_or(0);

    // 1. The original code.
    m.mem.journal = Some(Vec::new());
    m.bypass_hook_once();
    let mut n = 0u64;
    let ok = loop {
        let done = n > 0
            && match f.kind {
                Kind::Jump { exit } => m.cpu.eip == exit,
                Kind::Call => m.cpu.eip == ret && m.cpu.r[ESP] > esp0,
            };
        if done {
            break true;
        }
        // The original may loop back to the hooked address (a loop head):
        // keep running the original there too.
        if m.cpu.eip == f.addr {
            m.bypass_hook_once();
        }
        if m.step(p).is_err() || n > 500_000_000 {
            break false;
        }
        n += 1;
    };
    let orig_cpu = m.cpu.clone();
    let touched: Vec<(u32, usize)> = m.mem.journal.as_ref().map(|j| j.iter().map(|(a, b)| (*a, b.len())).collect()).unwrap_or_default();
    let mut orig_vals: HashMap<u32, u8> = HashMap::new();
    for &(a, len) in &touched {
        for k in 0..len as u32 {
            orig_vals.insert(a + k, m.mem.read8(a + k).unwrap_or(0));
        }
    }
    m.mem.rollback();
    m.cpu = start.clone();
    if !ok {
        p.fast_stats.entry(f.name).or_default().skipped += 1;
        return (f.run)(p, m);
    }

    // 2. The native version.
    m.mem.journal = Some(Vec::new());
    let flow = (f.run)(p, m);
    let journal = m.mem.journal.take().unwrap_or_default();
    let mut cpu = m.cpu.clone();
    match flow {
        Flow::Jump(to) => cpu.eip = to,
        Flow::Return { eax, pop } => {
            cpu.r[EAX] = eax;
            cpu.eip = m.mem.read32(cpu.r[ESP]).unwrap_or(0);
            cpu.r[ESP] = cpu.r[ESP].wrapping_add(4 + pop);
        }
        _ => {
            p.fast_stats.entry(f.name).or_default().skipped += 1;
            return flow;
        }
    }
    // A whole function (cdecl/stdcall) owes its caller eax, the callee-saved
    // registers and the stack pointer; ecx, edx, the flags and the stack
    // below the caller's esp are scratch. Code inside a function owes
    // everything.
    let whole_function = f.kind == Kind::Call;
    let mut diffs: Vec<String> = Vec::new();
    for (k, (a, b)) in orig_cpu.r.iter().zip(cpu.r.iter()).enumerate() {
        if whole_function && (k == ECX || k == EDX || (f.void && k == EAX)) {
            continue;
        }
        if a != b {
            diffs.push(format!("r{k} {a:#x} vs {b:#x}"));
        }
    }
    let flags = |c: &ra_x86::machine::Cpu| (c.cf, c.zf, c.sf, c.of, c.pf());
    if orig_cpu.eip != cpu.eip {
        diffs.push(format!("eip {:#x} vs {:#x}", orig_cpu.eip, cpu.eip));
    }
    if !whole_function && flags(&orig_cpu) != flags(&cpu) {
        diffs.push(format!("flags {:?} vs {:?}", flags(&orig_cpu), flags(&cpu)));
    }
    let dead_below = if whole_function { cpu.r[ESP] } else { 0 };
    let (fa, ta) = orig_cpu.fpu.regs();
    let (fb, tb) = cpu.fpu.regs();
    // A whole function leaves only dead values in the FPU registers.
    let fpu_differs = ta != tb || (!whole_function && fa.iter().zip(fb.iter()).any(|(x, y)| x.to_bits() != y.to_bits()));
    if fpu_differs {
        diffs.push(format!("fpu top {ta} vs {tb}"));
    }
    // Memory: every byte either side wrote must end the same.
    let mut start_vals: HashMap<u32, u8> = HashMap::new();
    for (a, old) in &journal {
        for (k, &v) in old.iter().enumerate() {
            start_vals.entry(a + k as u32).or_insert(v);
        }
    }
    let mut addrs: Vec<u32> = orig_vals.keys().chain(start_vals.keys()).copied().collect();
    addrs.sort_unstable();
    addrs.dedup();
    for a in addrs {
        if a < dead_below && a >= dead_below.saturating_sub(0x10_0000) {
            continue; // the stack below the caller's esp
        }
        let want = orig_vals.get(&a).or(start_vals.get(&a)).copied().unwrap_or(0);
        let got = m.mem.read8(a).unwrap_or(0);
        if want != got && diffs.len() < 12 {
            diffs.push(format!("[{a:#x}] {want:#04x} vs {got:#04x}"));
        }
    }
    let st = p.fast_stats.entry(f.name).or_default();
    st.verified += 1;
    if !diffs.is_empty() {
        st.mismatches += 1;
        if st.mismatches <= 3 {
            p.note(format!("fast path mismatch in {} (original vs native): {}", f.name, diffs.join(", ")));
        }
    }
    flow
}

fn fnv(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325, |h, &c| (h ^ c as u64).wrapping_mul(0x0100_0000_01b3))
}

fn rd16(m: &Machine, a: u32) -> i16 {
    m.mem.read16(a).unwrap_or(0) as i16
}
fn rd32(m: &Machine, a: u32) -> u32 {
    m.mem.read32(a).unwrap_or(0)
}

/// 402b50(x, width | y0 << 16, y1): copies rows y0..=y1, `width` pixels
/// from x, of the 16-bit work buffer to the locked back buffer, at the
/// room's place on screen. In 24/32-bit modes each pixel goes through the
/// game's 65,536-entry colour table (brightness lives there).
fn screen_copy(p: &mut Platform, m: &mut Machine) -> Flow {
    let ret = |eax| Flow::Return { eax, pop: 0 };
    let (x, packed, y1) = (arg(m, 0) as i16 as i32, arg(m, 1), arg(m, 2) as i16 as i32);
    let width = packed as i16 as i32;
    let y0 = (packed >> 16) as i16 as i32;
    if rd32(m, 0x0089_15c4) == 0 {
        return ret(0);
    }
    // Lock the back buffer (the original retries until it gets a pointer).
    let surface = rd32(m, 0x0074_e338);
    let base = loop {
        match p.callback(m, 0x0040_2610, &[surface]) {
            Ok(0) => continue,
            Ok(ptr) => break ptr,
            Err(e) => return Flow::Stop(format!("screen copy lock: {e}")),
        }
    };
    let bpp = rd32(m, 0x008f_d874);
    let dy = (rd16(m, 0x005c_22d6) as i32 - rd16(m, 0x0080_8ad4) as i32) as i16 as i32;
    let dx = (x - rd16(m, 0x0068_ffd4) as i32) as i16 as i32;
    let pitch = rd32(m, 0x009d_bb94) as i32;
    let room_w = m.mem.read16(0x007f_d4b6).unwrap_or(0) as i32;
    let work = rd32(m, 0x0092_be68);
    let table: Vec<u32> = if bpp >= 24 {
        match m.mem.slice(0x00a8_4840, 4 * 65536) {
            Ok(t) => t.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect(),
            Err(e) => return Flow::Stop(format!("screen copy table: {e}")),
        }
    } else {
        Vec::new()
    };
    if y0 <= y1 && width > 0 {
        let n = width as usize;
        for row in y0..=y1 {
            let src = work.wrapping_add(((room_w * row + x) * 2) as u32);
            let Ok(pixels) = m.mem.slice(src, 2 * n as u32).map(|s| s.to_vec()) else { continue };
            let line = base.wrapping_add(((row + dy) * pitch) as u32);
            match bpp {
                32 => {
                    let mut out = Vec::with_capacity(4 * n);
                    for c in pixels.as_chunks::<2>().0 {
                        let v = u16::from_le_bytes([c[0], c[1]]) as u32;
                        out.extend_from_slice(&table[v as usize].to_le_bytes());
                    }
                    if let Ok(d) = m.mem.slice_mut(line.wrapping_add((dx * 4) as u32), out.len() as u32) {
                        d.copy_from_slice(&out);
                    }
                }
                24 => {
                    let mut out = Vec::with_capacity(3 * n);
                    for c in pixels.as_chunks::<2>().0 {
                        let v = u16::from_le_bytes([c[0], c[1]]) as u32;
                        out.extend_from_slice(&table[v as usize].to_le_bytes()[..3]);
                    }
                    if let Ok(d) = m.mem.slice_mut(line.wrapping_add((dx * 3) as u32), out.len() as u32) {
                        d.copy_from_slice(&out);
                    }
                }
                _ => {
                    // 16-bit: a straight copy of width * 2 bytes.
                    let bytes = (width as i16).wrapping_mul(2) as i32 as u32;
                    let len = bytes.min(pixels.len() as u32) as usize;
                    if let Ok(d) = m.mem.slice_mut(line.wrapping_add((dx * 2) as u32), len as u32) {
                        d.copy_from_slice(&pixels[..len]);
                    }
                }
            }
        }
    }
    // The original reuses its first argument's stack slot as a counter;
    // leave it as the original does (only when the rows loop ran).
    if y0 <= y1 {
        let slot = m.cpu.r[ESP].wrapping_add(4);
        let v = match bpp {
            32 => 0,
            24 => (y1 + 1) as u32,
            _ => (width as i16).wrapping_mul(2) as i32 as u32,
        };
        let _ = m.mem.write32(slot, v);
    }
    // The original's tail: an optional overlay pass, then unlock (retrying
    // while the surface is busy; restoring it if lost).
    if m.mem.read8(0x00a8_4820).unwrap_or(0) != 0 {
        let _ = m.mem.write8(0x00a8_4820, 0);
        if let Err(e) = p.callback(m, 0x0040_2670, &[base]) {
            return Flow::Stop(format!("screen copy overlay: {e}"));
        }
        let _ = m.mem.write8(0x00a8_4820, 1);
    }
    loop {
        let r = match p.callback(m, 0x0040_2660, &[surface]) {
            Ok(r) => r,
            Err(e) => return Flow::Stop(format!("screen copy unlock: {e}")),
        };
        if rd32(m, 0x005c_21b8) != 0 {
            let _ = m.mem.write32(0x00a8_2b2c, 1);
        }
        match r {
            0 => return ret(0),
            0x8876_01c2 => {
                return match p.callback(m, 0x0040_2910, &[]) {
                    Ok(r) => ret(r),
                    Err(e) => Flow::Stop(format!("screen copy restore: {e}")),
                };
            }
            0x8876_021c => continue,
            r => return ret(r),
        }
    }
}

/// MSVC's __ftol: st(0) to a 64-bit integer, truncating; edx:eax; pops.
/// Leaves the same scratch bytes below the stack and the same flags as the
/// original (`or ah, 0xc` on the control word's high byte).
fn ftol(_p: &mut Platform, m: &mut Machine) -> Flow {
    let esp = m.cpu.r[ESP];
    let v = m.cpu.fpu.get(0);
    let t = v.trunc();
    let i = if (I64_LOW..-I64_LOW).contains(&t) {
        t as i64
    } else {
        i64::MIN
    };
    m.cpu.fpu.pop();
    let cw = m.cpu.fpu.control;
    let frame = esp.wrapping_sub(4);
    let _ = m.mem.write32(frame, m.cpu.r[EBP]);
    let _ = m.mem.write16(frame.wrapping_sub(2), cw);
    let _ = m.mem.write16(frame.wrapping_sub(4), cw | 0x0c00);
    let _ = m.mem.write32(frame.wrapping_sub(12), i as u32);
    let _ = m.mem.write32(frame.wrapping_sub(8), (i >> 32) as u32);
    let ah = ((cw >> 8) as u8) | 0x0c;
    m.cpu.zf = false;
    m.cpu.sf = ah & 0x80 != 0;
    m.cpu.pfv = ah;
    m.cpu.cf = false;
    m.cpu.of = false;
    m.cpu.r[EDX] = (i >> 32) as u32;
    Flow::Return { eax: i as u32, pop: 0 }
}

/// The sprite scaler's box sums (42f65c..42f783): for rows of the source
/// box, sums the 16-bit pixels' red, green and blue (skipping the key
/// colour in ebx; equal neighbours reuse the previous extraction) and two
/// byte planes. State lives in registers ecx/edx/edi and stack locals.
fn box_sums(_p: &mut Platform, m: &mut Machine) -> Flow {
    match box_sums_inner(m) {
        Some(()) => Flow::Jump(0x0042_f783),
        None => Flow::Run, // something unreadable: let the original run
    }
}

fn box_sums_inner(m: &mut Machine) -> Option<()> {
    let esp = m.cpu.r[ESP];
    let r32 = |m: &Machine, o: u32| m.mem.read32(esp + o).ok();
    let r16 = |m: &Machine, o: u32| m.mem.read16(esp + o).ok();
    let ebx = m.cpu.r[EBX];
    let ebp = m.cpu.r[EBP];
    let (mut ecx, mut edx, mut edi) = (m.cpu.r[ECX], m.cpu.r[EDX], m.cpu.r[EDI]);
    let mut cache = r32(m, 0x68)?;
    let (mut sr, mut sg, mut sb) = (r32(m, 0x1c)?, r32(m, 0x44)?, r32(m, 0x34)?);
    let (mut p1, mut p2) = (r32(m, 0x3c)?, r32(m, 0x24)?);
    let (mut ptr, mut idx, mut cnt) = (r32(m, 0x2c)?, r32(m, 0x20)?, r32(m, 0x48)?);
    let mut row_off = r32(m, 0x18)?;
    let mut rows = r32(m, 0x78)?;
    let x0 = r16(m, 0x14)? as u32;
    let x1 = r16(m, 0x60)? as u32;
    let shift = m.mem.read8(0x009d_bc04).ok()? as u32 & 31;
    let gmask = (m.mem.read32(0x00a2_5b8c).ok()? >> 5) & 0xffff;
    let mut carry;
    loop {
        if x0 < x1 {
            let start = row_off.wrapping_add(x0);
            ptr = start.wrapping_mul(2).wrapping_add(0x007a_6080);
            idx = start;
            cnt = x1.wrapping_sub(x0);
            let n = cnt as usize;
            let pixels = m.mem.slice(ptr, 2 * cnt).ok()?;
            let plane1 = m.mem.slice(idx.wrapping_add(0x0064_d280), cnt).ok()?;
            let plane2 = m.mem.slice(idx.wrapping_add(0x0081_0120), cnt).ok()?;
            for k in 0..n {
                let px = u16::from_le_bytes([pixels[2 * k], pixels[2 * k + 1]]) as u32;
                if px != cache {
                    if px == ebx {
                        edi = 0;
                        ecx = 0;
                        edx = 0;
                    } else {
                        edx = ((ebp & px) >> shift) & 0xffff;
                        ecx = gmask & ((px >> 5) & 0xffff);
                        edi = px & 0x1f;
                    }
                    cache = px;
                }
                if px != ebx {
                    sr = sr.wrapping_add(edx);
                    sg = sg.wrapping_add(ecx);
                    sb = sb.wrapping_add(edi);
                }
                p1 = p1.wrapping_add(plane1[k] as u32);
                p2 = p2.wrapping_add(plane2[k] as u32);
            }
            ptr = ptr.wrapping_add(2 * cnt);
            idx = idx.wrapping_add(cnt);
            cnt = 0;
        }
        let (s, c) = row_off.overflowing_add(0x159);
        row_off = s;
        carry = c;
        rows = rows.wrapping_sub(1);
        if rows == 0 {
            break;
        }
    }
    let w = |m: &mut Machine, o: u32, v: u32| m.mem.write32(esp + o, v).ok();
    w(m, 0x68, cache)?;
    w(m, 0x1c, sr)?;
    w(m, 0x44, sg)?;
    w(m, 0x34, sb)?;
    w(m, 0x3c, p1)?;
    w(m, 0x24, p2)?;
    w(m, 0x2c, ptr)?;
    w(m, 0x20, idx)?;
    w(m, 0x48, cnt)?;
    w(m, 0x18, row_off)?;
    w(m, 0x78, 0)?;
    let c = &mut m.cpu;
    c.r[ECX] = ecx;
    c.r[EDX] = edx;
    c.r[EDI] = edi;
    c.r[EAX] = 0;
    c.r[ESI] = row_off;
    // Flags of the final `dec eax` (1 -> 0); CF from `add esi, 0x159`.
    c.zf = true;
    c.sf = false;
    c.of = false;
    c.pfv = 0;
    c.cf = carry;
    Some(())
}

/// The game's sprite drawing (42f420, void, no arguments; all state in
/// globals): scales the character's image into an intermediate buffer
/// (1:1 copy, or box-filter downscale), then composites its shadow plane
/// and its alpha plane into the 16-bit work buffer, optionally behind a
/// depth mask. Floating point mirrors the original x87 code (and our x87):
/// per channel, trunc(c * (a * K)) + trunc(c' * f32((255 - a) * K)).
fn sprite_draw(_p: &mut Platform, m: &mut Machine) -> Flow {
    match sprite_draw_inner(m) {
        Some(()) => Flow::Return { eax: m.cpu.r[EAX], pop: 0 },
        None => Flow::Run,
    }
}

// Buffers (fixed addresses in the image) and their row stride.
const SRC_PIX: u32 = 0x007a_6080; // u16
const SRC_P1: u32 = 0x0064_d280; // u8
const SRC_P2: u32 = 0x0081_0120; // u8
const DST_PIX: u32 = 0x006f_5240; // u16
const DST_A: u32 = 0x0069_00e0; // u8: sprite alpha
const DST_S: u32 = 0x0089_1680; // u8: shadow
const STRIDE: u32 = 0x159;

fn sprite_draw_inner(m: &mut Machine) -> Option<()> {
    let mem = &mut m.mem;
    let b8 = |m: &ra_x86::mem::Memory, a: u32| m.read8(a).ok();
    let w16 = |m: &ra_x86::mem::Memory, a: u32| m.read16(a).ok();
    let d32 = |m: &ra_x86::mem::Memory, a: u32| m.read32(a).ok();
    let rmask = d32(mem, 0x00a2_a028)?;
    let shift = b8(mem, 0x009d_bc04)? as u32 & 31;
    let gmask = (d32(mem, 0x00a2_5b8c)? >> 5) & 0xffff;
    let k = mem.read_f32(0x005a_5528).ok()? as f64;

    // ---- 1. scaling into the intermediate buffer ----
    let scale = [0x005f_ea8f, 0x008f_d8d9, 0x009d_2c40, 0x0089_15a4, 0x0085_7648]
        .iter()
        .any(|&a| b8(mem, a).unwrap_or(0) != 0);
    if scale {
        let mode = w16(mem, 0x008f_d7dd)? as u32;
        if mode == 0x1c7 {
            let start = w16(mem, 0x008b_d0ba)? as u32;
            let end = w16(mem, 0x009d_bbf6)? as u32;
            if start < end {
                let n = w16(mem, 0x0080_8ad6)? as u32;
                let col = w16(mem, 0x0068_0d60)? as u32;
                let mut off = start * STRIDE + col;
                for _ in start..end {
                    mem.copy(SRC_PIX + 2 * off, DST_PIX + 2 * off, 2 * n).ok()?;
                    mem.copy(SRC_P1 + off, DST_A + off, n).ok()?;
                    mem.copy(SRC_P2 + off, DST_S + off, n).ok()?;
                    off += STRIDE;
                }
            }
        } else {
            let table = 0x0085_77c0 + mode * 0x206;
            let mut src_row = w16(mem, 0x008b_d0ba)?;
            let mut out_row = w16(mem, 0x0081_010a)?;
            let rows_end = w16(mem, 0x00a2_a036)?;
            let cols_end = w16(mem, 0x007a_5fe8)?;
            loop {
                let bh = b8(mem, table + out_row as u32)?;
                let src_row_end = src_row.wrapping_add(bh as u16);
                let mut out_col = w16(mem, 0x0092_c880)?;
                let mut src_col = w16(mem, 0x0068_0d60)?;
                loop {
                    let bw = b8(mem, table + out_col as u32)? as u16;
                    let n = bw.wrapping_mul(bh as u16);
                    let out = out_col as u32 + out_row as u32 * STRIDE;
                    if n < 2 {
                        let src = src_col as u32 + src_row as u32 * STRIDE;
                        let px = w16(mem, SRC_PIX + 2 * src)?;
                        mem.write16(DST_PIX + 2 * out, px).ok()?;
                        let (a, sh) = (b8(mem, SRC_P1 + src)?, b8(mem, SRC_P2 + src)?);
                        mem.write8(DST_A + out, a).ok()?;
                        mem.write8(DST_S + out, sh).ok()?;
                    } else {
                        let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
                        let (mut cr, mut cg, mut cb) = (0u32, 0u32, 0u32);
                        let (mut p1, mut p2) = (0u32, 0u32);
                        let mut cache = 0u32;
                        if src_row < src_row_end {
                            let col_end = bw.wrapping_add(src_col);
                            for row in src_row as u32..src_row_end as u32 {
                                if src_col < col_end {
                                    let base = row * STRIDE + src_col as u32;
                                    let cnt = (col_end - src_col) as u32;
                                    for i in 0..cnt {
                                        let px = w16(mem, SRC_PIX + 2 * (base + i))? as u32;
                                        if px != cache {
                                            if px == 0 {
                                                (cr, cg, cb) = (0, 0, 0);
                                            } else {
                                                cr = ((rmask & px) >> shift) & 0xffff;
                                                cg = gmask & ((px >> 5) & 0xffff);
                                                cb = px & 0x1f;
                                            }
                                            cache = px;
                                        }
                                        if px != 0 {
                                            r = r.wrapping_add(cr);
                                            g = g.wrapping_add(cg);
                                            b = b.wrapping_add(cb);
                                        }
                                        p1 = p1.wrapping_add(b8(mem, SRC_P1 + base + i)? as u32);
                                        p2 = p2.wrapping_add(b8(mem, SRC_P2 + base + i)? as u32);
                                    }
                                }
                            }
                        }
                        let d = n as u32;
                        let px = ((r / d) << shift) | ((g / d) << 5) | (b / d);
                        mem.write16(DST_PIX + 2 * out, px as u16).ok()?;
                        mem.write8(DST_A + out, (p1 / d) as u8).ok()?;
                        mem.write8(DST_S + out, (p2 / d) as u8).ok()?;
                    }
                    src_col = src_col.wrapping_add(bw);
                    out_col = out_col.wrapping_add(1);
                    if out_col >= cols_end {
                        break;
                    }
                }
                out_row = out_row.wrapping_add(1);
                if rows_end <= out_row {
                    break;
                }
                src_row = src_row_end;
            }
        }
    }

    // ---- 2. compositing into the work buffer ----
    let depth = b8(mem, 0x0085_7340)? != 0;
    let rows = w16(mem, 0x009d_3334)?;
    let cols = w16(mem, 0x009d_bb90)?;
    let y0 = w16(mem, 0x008f_d7c9)? as i16 as i32;
    let x0 = w16(mem, 0x008f_d7c7)? as i16 as i32;
    let wh = w16(mem, 0x007f_d4ae)? as i32;
    let ww = w16(mem, 0x007f_d4b6)? as i32;
    let work = d32(mem, 0x0092_be68)?;
    let zmap = d32(mem, 0x00a8_4808)?;
    let me = w16(mem, 0x008f_d7c5)? as i16 as i32;
    let shadow = d32(mem, 0x009d_33a0)? & 0xffff;
    let mut src_row = w16(mem, 0x0081_010a)?.wrapping_sub(1) as i16;
    let ftol = |v: f64| -> u32 {
        let t = v.trunc();
        if (I64_LOW..-I64_LOW).contains(&t) {
            t as i64 as u32
        } else {
            0
        }
    };
    let channels = |px: u32| (((rmask & px) >> shift), (px >> 5) & gmask, px & 0x1f);
    let mut row = 0u16;
    while row < rows {
        src_row = src_row.wrapping_add(1);
        let y = row as i32 + y0;
        if y >= 0 && y < wh {
            let mut src_col = w16(mem, 0x0092_c880)?.wrapping_sub(1) as i16;
            let mut col = 0u16;
            while col < cols {
                src_col = src_col.wrapping_add(1);
                let x = x0 + col as i32;
                if x >= 0 && x < ww {
                    let idx = (src_row as i32 * STRIDE as i32 + src_col as i32) as u32;
                    let wi = (y * ww + x) as u32;
                    let wa = work.wrapping_add(2 * wi);
                    let in_front = |mem: &ra_x86::mem::Memory| -> Option<bool> {
                        if !depth {
                            return Some(true);
                        }
                        let z = b8(mem, zmap.wrapping_add(wi))?;
                        let level = b8(mem, 0x00ac_4dc0 + z as u32)?;
                        let d = w16(mem, 0x009d_bce0 + 2 * level as u32)? as i32;
                        Some(d < me)
                    };
                    // Shadow.
                    let s = b8(mem, DST_S + idx)?;
                    if s != 0 && in_front(mem)? {
                        let f1 = s as f64 * k;
                        let f2 = ((255 - s as i32) as f64 * k) as f32 as f64;
                        let (r1, g1, b1) = channels(shadow);
                        let (r1, g1, b1) = (ftol(r1 as f64 * f1) & 0xffff, ftol(g1 as f64 * f1) & 0xffff, ftol(b1 as f64 * f1) & 0xffff);
                        let dst = w16(mem, wa)? as u32;
                        let (r2, g2, b2) = channels(dst);
                        let hi = ((rmask & dst) >> shift) & 0xffff_0000;
                        let rv = ((hi | (ftol(r2 as f64 * f2) & 0xffff)).wrapping_add(r1)) << shift;
                        let gv = ftol(g2 as f64 * f2).wrapping_add(g1) << 5;
                        let bv = ftol(b2 as f64 * f2).wrapping_add(b1);
                        mem.write16(wa, (rv | gv | bv) as u16).ok()?;
                    }
                    // The sprite itself.
                    let a = b8(mem, DST_A + idx)?;
                    if a != 0 && in_front(mem)? {
                        let src = w16(mem, DST_PIX + 2 * idx)? as u32;
                        let out = if a == 0xff {
                            src
                        } else {
                            let f1 = a as f64 * k;
                            let f2 = ((255 - a as i32) as f64 * k) as f32 as f64;
                            let (r1, g1, b1) = channels(src);
                            let (r1, g1, b1) = (ftol(r1 as f64 * f1) & 0xffff, ftol(g1 as f64 * f1) & 0xffff, ftol(b1 as f64 * f1) & 0xffff);
                            let dst = w16(mem, wa)? as u32;
                            let (r2, g2, b2) = channels(dst);
                            let rv = ((ftol(r2 as f64 * f2) & 0xffff).wrapping_add(r1)) << shift;
                            let gv = ((ftol(g2 as f64 * f2) & 0xffff).wrapping_add(g1)) << 5;
                            let bv = (ftol(b2 as f64 * f2) & 0xffff).wrapping_add(b1);
                            rv | gv | bv
                        };
                        mem.write16(wa, out as u16).ok()?;
                    }
                }
                col = col.wrapping_add(1);
            }
        }
        row = row.wrapping_add(1);
    }
    Some(())
}
