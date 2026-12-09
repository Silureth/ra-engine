//! Mixing the game's DirectSound buffers for a real sound card.
//!
//! The play cursors advance with the clock ([`crate::dsound::DSound::advance`]);
//! whatever a cursor passed over goes, converted to stereo float with the
//! buffer's volume and pan, into that buffer's queue; each queue is
//! resampled (linear) to the output rate and summed into a ring buffer
//! that the audio thread drains.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use ra_x86::Machine;

use crate::dsound::DSound;

/// Mixed stereo samples waiting for the sound card.
pub struct Ring {
    pub rate: u32,
    pub data: VecDeque<f32>,
    /// Playing (the ring had filled to [`RING_MS`] since it last ran dry).
    primed: bool,
    /// Times the card found the ring empty (for diagnostics).
    pub underruns: u64,
}

/// Slack kept in the ring: the game thread produces sound in bursts (it
/// sleeps up to a few ms when idle, longer when a frame is heavy).
const RING_MS: usize = 60;

impl Ring {
    pub fn new(rate: u32) -> Ring {
        Ring { rate, data: VecDeque::new(), primed: false, underruns: 0 }
    }

    /// Fills `out` (interleaved stereo). Plays once [`RING_MS`] are ready;
    /// if it runs dry it waits to refill instead of stuttering.
    pub fn pull(&mut self, out: &mut [f32]) {
        if !self.primed && self.data.len() >= self.rate as usize * 2 * RING_MS / 1000 {
            self.primed = true;
        }
        for x in out.iter_mut() {
            *x = if self.primed {
                match self.data.pop_front() {
                    Some(v) => v.clamp(-1.0, 1.0),
                    None => {
                        self.primed = false;
                        self.underruns += 1;
                        0.0
                    }
                }
            } else {
                0.0
            };
        }
    }
}

#[derive(Default)]
struct Voice {
    queue: VecDeque<(f32, f32)>,
    /// Position between queue[0] and queue[1].
    pos: f64,
    /// Playing out (after the queue first held enough to ride out the
    /// jitter between what the cursors pass and what the card takes).
    started: bool,
}

/// How much of a voice is queued before it starts: the cursors advance in
/// whole milliseconds and the output in whole frames, so the two drift by
/// a few samples each tick; without slack a voice runs dry for a sample or
/// two a thousand times a second, which sounds like static.
const PREFILL_MS: f64 = 40.0;

pub struct Mixer {
    pub ring: Arc<Mutex<Ring>>,
    voices: HashMap<usize, Voice>,
    last_ms: Option<u64>,
    frac: f64,
}

/// DirectSound attenuation (hundredths of a decibel, 0 = full) as a gain.
fn gain(centibels: i32) -> f32 {
    if centibels <= -10_000 {
        0.0
    } else {
        10f32.powf(centibels.min(0) as f32 / 2000.0)
    }
}

impl Mixer {
    pub fn new(ring: Arc<Mutex<Ring>>) -> Mixer {
        Mixer { ring, voices: HashMap::new(), last_ms: None, frac: 0.0 }
    }

    pub fn mix(&mut self, m: &Machine, ds: &DSound, spans: &[(usize, u32, u32)], now: u64) {
        // Queue what each buffer played.
        for &(bi, start, bytes) in spans {
            let b = &ds.buffers[bi];
            if b.size == 0 || bytes == 0 {
                continue;
            }
            let v = gain(b.volume);
            let (gl, gr) = (
                v * if b.pan > 0 { gain(-b.pan) } else { 1.0 },
                v * if b.pan < 0 { gain(b.pan) } else { 1.0 },
            );
            let voice = self.voices.entry(bi).or_default();
            let block = b.block.max(1);
            let mut off = start % b.size;
            let mut left = bytes - bytes % block;
            while left > 0 {
                let n = left.min(b.size - off);
                if let Ok(raw) = m.mem.slice(b.mem + off, n) {
                    for frame in raw.chunks_exact(block as usize) {
                        let s = |i: usize| -> f32 {
                            if b.bits == 8 {
                                (frame[i] as f32 - 128.0) / 128.0
                            } else {
                                i16::from_le_bytes([frame[2 * i], frame[2 * i + 1]]) as f32 / 32768.0
                            }
                        };
                        let (l, r) = if b.channels >= 2 { (s(0), s(1)) } else { (s(0), s(0)) };
                        voice.queue.push_back((l * gl, r * gr));
                    }
                }
                left -= n;
                off = (off + n) % b.size;
            }
        }

        // Output frames for the elapsed time.
        let rate = self.ring.lock().map(|r| r.rate).unwrap_or(44_100);
        let elapsed = match self.last_ms {
            Some(t) => now.saturating_sub(t),
            None => 0,
        };
        self.last_ms = Some(now);
        let frames = elapsed as f64 * rate as f64 / 1000.0 + self.frac;
        let n = frames.floor() as usize;
        self.frac = frames - n as f64;
        if n == 0 {
            return;
        }
        let mut out = vec![0f32; 2 * n];
        for (&bi, voice) in self.voices.iter_mut() {
            let src_rate = ds.buffers[bi].rate.max(1) as f64;
            let step = src_rate / rate as f64;
            let playing = ds.buffers[bi].playing;
            if !voice.started {
                // Start once enough is queued, or when the sound has ended
                // (play out its tail).
                if voice.queue.len() as f64 >= src_rate * PREFILL_MS / 1000.0 || !playing {
                    voice.started = true;
                } else {
                    continue;
                }
            }
            for i in 0..n {
                if voice.queue.len() < 2 {
                    if playing {
                        // Starved (the game stalled): wait for slack again
                        // rather than crackle.
                        voice.started = false;
                    }
                    break;
                }
                let (a, b) = (voice.queue[0], voice.queue[1]);
                let t = voice.pos as f32;
                out[2 * i] += a.0 + (b.0 - a.0) * t;
                out[2 * i + 1] += a.1 + (b.1 - a.1) * t;
                voice.pos += step;
                while voice.pos >= 1.0 && voice.queue.len() >= 2 {
                    voice.queue.pop_front();
                    voice.pos -= 1.0;
                }
            }
            // Don't let a voice fall far behind (e.g. after a stall).
            let max = (src_rate * 0.25) as usize;
            while voice.queue.len() > max {
                voice.queue.pop_front();
            }
        }
        self.voices.retain(|&bi, v| v.queue.len() >= 2 || ds.buffers[bi].playing);
        if let Ok(mut ring) = self.ring.lock() {
            ring.data.extend(out);
            // Keep the latency bounded (~250 ms).
            let cap = (rate as usize * 2 * 250) / 1000;
            while ring.data.len() > cap {
                ring.data.pop_front();
            }
        }
    }
}
