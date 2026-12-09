//! DirectSound: buffers in guest memory with play cursors that advance with
//! the virtual clock, and position notifications that signal events (the
//! game's streaming threads refill buffers when woken). Mixing to a real
//! audio device is done by the player from [`DSound::buffers`].

use ra_x86::{Flow, Machine};

use crate::com::{new_object, Iface};
use crate::{arg, ret, zero, Platform};

pub struct Buffer {
    pub mem: u32,
    pub size: u32,
    pub rate: u32,
    pub channels: u16,
    pub bits: u16,
    pub block: u32,
    pub primary: bool,
    pub playing: bool,
    pub looping: bool,
    /// Play cursor (bytes) and the fraction of a byte carried over.
    pub play: u32,
    frac: f64,
    last_ms: u64,
    pub volume: i32,
    pub pan: i32,
    pub notify: Vec<(u32, u32)>,
    /// Notifications fired so far (diagnostics).
    pub fired: u64,
}

#[derive(Default)]
pub struct DSound {
    pub buffers: Vec<Buffer>,
}

const DSBPN_OFFSETSTOP: u32 = 0xFFFF_FFFF;

impl DSound {
    /// Advances the play cursors to `now`. Returns the events to signal and
    /// the spans played (buffer, start byte, bytes) for the mixer.
    pub fn advance(&mut self, now: u64) -> (Vec<u32>, Vec<(usize, u32, u32)>) {
        let mut signals = Vec::new();
        let mut spans = Vec::new();
        for (bi, b) in self.buffers.iter_mut().enumerate() {
            let elapsed = now.saturating_sub(b.last_ms);
            b.last_ms = now;
            if !b.playing || b.primary || b.size == 0 {
                continue;
            }
            let bytes = elapsed as f64 * (b.rate * b.block) as f64 / 1000.0 + b.frac;
            let step = bytes.floor() as u64;
            b.frac = bytes - step as f64;
            let step = step - step % b.block as u64;
            if step == 0 {
                continue;
            }
            let old = b.play as u64;
            let mut new = old + step;
            let mut stopped = false;
            if new >= b.size as u64 && !b.looping {
                new = b.size as u64;
                stopped = true;
            }
            for &(off, ev) in &b.notify {
                if off == DSBPN_OFFSETSTOP {
                    if stopped {
                        signals.push(ev);
                    }
                    continue;
                }
                // Crossed if off is in (old, new] modulo the buffer size.
                let o = off as u64;
                let crossed = (o > old && o <= new)
                    || (new >= b.size as u64 && o + b.size as u64 > old && o + b.size as u64 <= new);
                if crossed {
                    signals.push(ev);
                    b.fired += 1;
                }
            }
            spans.push((bi, old as u32, (new - old) as u32));
            if stopped {
                b.playing = false;
                b.play = 0;
            } else {
                b.play = (new % b.size as u64) as u32;
            }
        }
        (signals, spans)
    }
}

fn read_format(m: &Machine, wfx: u32) -> (u32, u16, u16, u32) {
    if wfx == 0 {
        return (22050, 2, 16, 4);
    }
    let channels = m.mem.read16(wfx + 2).unwrap_or(2);
    let rate = m.mem.read32(wfx + 4).unwrap_or(22050);
    let block = m.mem.read16(wfx + 12).unwrap_or(4) as u32;
    let bits = m.mem.read16(wfx + 14).unwrap_or(16);
    (rate, channels, bits, block.max(1))
}

pub fn call(p: &mut Platform, m: &mut Machine, iface: Iface, method: u32, id: u32) -> Flow {
    let args: [u32; 12] = std::array::from_fn(|i| arg(m, i as u32));
    let a = |n: u32| args[n as usize];
    let now = p.now(m);
    match (iface, method) {
        // ---- IDirectSound ---------------------------------------------------
        (Iface::DirectSound, 3) => {
            // CreateSoundBuffer(desc, out, outer)
            let d = a(1);
            let flags = m.mem.read32(d + 4).unwrap_or(0);
            let size = m.mem.read32(d + 8).unwrap_or(0);
            let wfx = m.mem.read32(d + 16).unwrap_or(0);
            let primary = flags & 1 != 0;
            let size = if primary { 0x10000 } else { size };
            let (rate, channels, bits, block) = read_format(m, wfx);
            let mem = m.alloc(size.max(4));
            p.dsound.buffers.push(Buffer {
                mem, size, rate, channels, bits, block, primary,
                playing: false, looping: false, play: 0, frac: 0.0, last_ms: now,
                volume: 0, pan: 0, notify: Vec::new(), fired: 0,
            });
            let bid = p.dsound.buffers.len() as u32 - 1;
            p.note(format!(
                "sound buffer {bid}: {} bytes, {rate} Hz, {channels} ch, {bits} bit{}",
                size,
                if primary { " (primary)" } else { "" }
            ));
            let o = new_object(p, m, Iface::SoundBuffer, bid);
            let _ = m.mem.write32(a(2), o);
            ret(0, 4)
        }
        (Iface::DirectSound, 4) => {
            let size = m.mem.read32(a(1)).unwrap_or(96).max(4);
            zero(m, a(1), size);
            let _ = m.mem.write32(a(1), size);
            ret(0, 2)
        }
        (Iface::DirectSound, 6) => ret(0, 3), // SetCooperativeLevel
        (Iface::DirectSound, 7) => ret(0, 1), // Compact
        (Iface::DirectSound, 8) => {
            let _ = m.mem.write32(a(1), 4); // DSSPEAKER_STEREO
            ret(0, 2)
        }
        (Iface::DirectSound, 9) => ret(0, 2),

        // ---- IDirectSoundBuffer -------------------------------------------------
        (Iface::SoundBuffer, 3) => {
            let b = &p.dsound.buffers[id as usize];
            let size = b.size;
            let _ = m.mem.write32(a(1) + 4, 0);
            let _ = m.mem.write32(a(1) + 8, size);
            ret(0, 2)
        }
        (Iface::SoundBuffer, 4) => {
            // GetCurrentPosition(&play, &write)
            let b = &p.dsound.buffers[id as usize];
            let lead = (b.rate * b.block / 60).min(b.size.saturating_sub(1)) / b.block * b.block;
            let (play, write) = (b.play, (b.play + lead) % b.size.max(1));
            if a(1) != 0 {
                let _ = m.mem.write32(a(1), play);
            }
            if a(2) != 0 {
                let _ = m.mem.write32(a(2), write);
            }
            ret(0, 3)
        }
        (Iface::SoundBuffer, 6) | (Iface::SoundBuffer, 7) | (Iface::SoundBuffer, 8) => {
            let b = &p.dsound.buffers[id as usize];
            let v = match method {
                6 => b.volume as u32,
                7 => b.pan as u32,
                _ => b.rate,
            };
            let _ = m.mem.write32(a(1), v);
            ret(0, 2)
        }
        (Iface::SoundBuffer, 9) => {
            let b = &p.dsound.buffers[id as usize];
            let s = (b.playing as u32) | if b.looping { 4 } else { 0 };
            let _ = m.mem.write32(a(1), s);
            ret(0, 2)
        }
        (Iface::SoundBuffer, 11) => {
            // Lock(offset, bytes, &p1, &n1, &p2, &n2, flags)
            let b = &p.dsound.buffers[id as usize];
            let (mut off, mut n, flags) = (a(1), a(2), a(7));
            if flags & 1 != 0 {
                off = (b.play + b.rate * b.block / 60) % b.size.max(1);
            }
            if flags & 2 != 0 {
                off = 0;
                n = b.size;
            }
            let n = n.min(b.size);
            let first = n.min(b.size - off.min(b.size));
            let second = n - first;
            let (mem, p1, n1, p2, n2) = (b.mem, a(3), a(4), a(5), a(6));
            let _ = m.mem.write32(p1, mem + off);
            let _ = m.mem.write32(n1, first);
            if p2 != 0 {
                let _ = m.mem.write32(p2, if second > 0 { mem } else { 0 });
            }
            if n2 != 0 {
                let _ = m.mem.write32(n2, second);
            }
            ret(0, 8)
        }
        (Iface::SoundBuffer, 12) => {
            // Play(reserved, priority, flags)
            let b = &mut p.dsound.buffers[id as usize];
            b.playing = true;
            b.looping = a(3) & 1 != 0;
            b.last_ms = now;
            ret(0, 4)
        }
        (Iface::SoundBuffer, 13) => {
            let b = &mut p.dsound.buffers[id as usize];
            b.play = a(1) % b.size.max(1);
            ret(0, 2)
        }
        (Iface::SoundBuffer, 14) => {
            let (rate, channels, bits, block) = read_format(m, a(1));
            let b = &mut p.dsound.buffers[id as usize];
            (b.rate, b.channels, b.bits, b.block) = (rate, channels, bits, block);
            ret(0, 2)
        }
        (Iface::SoundBuffer, 15) => {
            p.dsound.buffers[id as usize].volume = a(1) as i32;
            ret(0, 2)
        }
        (Iface::SoundBuffer, 16) => {
            p.dsound.buffers[id as usize].pan = a(1) as i32;
            ret(0, 2)
        }
        (Iface::SoundBuffer, 17) => {
            if a(1) != 0 {
                p.dsound.buffers[id as usize].rate = a(1);
            }
            ret(0, 2)
        }
        (Iface::SoundBuffer, 18) => {
            p.dsound.buffers[id as usize].playing = false;
            ret(0, 1)
        }
        (Iface::SoundBuffer, 19) => ret(0, 5), // Unlock
        (Iface::SoundBuffer, 20) => ret(0, 1), // Restore

        // ---- IDirectSoundNotify --------------------------------------------------
        (Iface::SoundNotify, 3) => {
            let (n, pos) = (a(1), a(2));
            let list = (0..n)
                .map(|i| {
                    let off = m.mem.read32(pos + 8 * i).unwrap_or(0);
                    let ev = m.mem.read32(pos + 8 * i + 4).unwrap_or(0);
                    (off, ev)
                })
                .collect();
            p.dsound.buffers[id as usize].notify = list;
            ret(0, 3)
        }
        // ---- IDirectSound3DListener / IDirectSound3DBuffer --------------------
        // Settings are accepted (positions could drive panning later);
        // getters report zeros.
        (Iface::Sound3DListener, m3) => {
            let n = match m3 {
                3..=9 => {
                    zero(m, a(1), 64);
                    2
                }
                10 | 11 | 12 | 15 => 3,
                13 => 8,
                14 | 16 => 5,
                17 => 1,
                _ => return Flow::Stop(format!("unimplemented: {iface:?} method {method}")),
            };
            ret(0, n)
        }
        (Iface::Sound3DBuffer, m3) => {
            let n = match m3 {
                3 | 5 | 6 | 7 | 8 | 9 | 10 | 11 => {
                    zero(m, a(1), 64);
                    2
                }
                4 => 3,
                12 | 15 | 16 | 17 | 18 => 3,
                13 => 4,
                14 | 19 | 20 => 5,
                _ => return Flow::Stop(format!("unimplemented: {iface:?} method {method}")),
            };
            ret(0, n)
        }
        _ => Flow::Stop(format!("unimplemented: {iface:?} method {method}")),
    }
}
