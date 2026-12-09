//! The Windows platform the game's executable expects, implemented in Rust:
//! the Win32 functions it imports, DirectDraw / DirectSound / DirectInput as
//! COM objects whose methods are hooks, Bink, threads, timers and a virtual
//! file system.
//!
//! The game runs as its original code in [`ra_x86::Machine`]; every call it
//! makes into Windows lands in [`Platform::hook`].

pub mod bink;
pub mod com;
pub mod ddraw;
pub mod dinput;
pub mod dsound;
pub mod fast;
pub mod mixer;
pub mod vfs;
mod win32;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;

use ra_x86::machine::{Cpu, ESP, SENTINEL};
use ra_x86::{Flow, Host, Machine, Stop};

pub use com::Iface;

/// What a hooked address stands for.
#[derive(Clone, Debug)]
pub enum Thunk {
    /// A Win32 / DirectX / Bink function, as `name` (no DLL).
    Api(String),
    /// A COM method.
    Com { iface: Iface, method: u32 },
    /// A native fast path for one of the game's functions (see `fast`).
    Fast(usize),
}

/// Settings the game reads from `RUNAWAY.INI` (written by the original
/// Video Card Setup) and similar.
pub struct Config {
    pub game_dir: PathBuf,
    /// Instructions per millisecond of virtual time.
    pub steps_per_ms: u64,
    pub ini: HashMap<(String, String), String>,
    /// Use native versions of the hottest game functions (`fast`).
    pub fast_paths: bool,
    /// Skip virtual time while the game only spins waiting for the timer.
    pub idle_skip: bool,
    /// Run each fast path against the original and compare (slow).
    pub verify_fast: bool,
    /// Offer true colour (32-bit) display modes; without it the game
    /// falls back to 16-bit, like "Video definition: low".
    pub true_colour: bool,
}

impl Config {
    pub fn new(game_dir: PathBuf) -> Config {
        let mut ini = HashMap::new();
        // Any device GUID: the game only passes it back to DirectDrawCreateEx.
        ini.insert(
            ("guids".into(), "video".into()),
            "{00000000-0000-0000-0000-000000000000}".into(),
        );
        Config { game_dir, steps_per_ms: 30_000, ini, fast_paths: true, idle_skip: true, verify_fast: false, true_colour: true }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThreadState {
    Ready,
    Blocked,
    Finished,
}

pub struct Thread {
    pub id: u32,
    pub cpu: Cpu,
    pub state: ThreadState,
    /// Set while the thread sleeps (virtual ms).
    pub wake_at: Option<u64>,
}

pub struct Event {
    pub signaled: bool,
    pub manual_reset: bool,
}

pub struct Timer {
    pub id: u32,
    pub callback: u32,
    pub user: u32,
    pub period: u64,
    pub next_due: u64,
    pub periodic: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Msg {
    pub hwnd: u32,
    pub message: u32,
    pub wparam: u32,
    pub lparam: u32,
}

pub struct Platform {
    pub cfg: Config,
    pub vfs: vfs::Vfs,
    pub thunks: HashMap<u32, Thunk>,
    next_thunk: u32,
    pub com: com::Objects,
    pub ddraw: ddraw::DDraw,
    pub dsound: dsound::DSound,
    pub dinput: dinput::DInput,

    pub handles: HashMap<u32, win32::Handle>,
    next_handle: u32,
    pub heap_sizes: HashMap<u32, u32>,
    pub tls: Vec<HashMap<u32, u32>>,
    pub last_error: u32,

    /// Thread 0 is the main thread; its context is in the machine while it
    /// runs. Others are switched in by [`Platform::service`].
    pub threads: Vec<Thread>,
    pub current: usize,
    pub events: HashMap<u32, Event>,
    pub timers: Vec<Timer>,
    /// Milliseconds added to the clock by sleeps and idle waits.
    pub skipped_ms: u64,
    next_service: u64,
    depth: u32,

    pub wndproc: u32,
    pub hwnd: u32,
    pub messages: VecDeque<Msg>,
    pub cursor_count: i32,

    /// Things worth knowing after a run.
    pub log: Vec<String>,
    pub calls: BTreeMap<String, u64>,
    pub quiet: bool,
    /// Bink videos (decoder tables from the game's binkw32.dll).
    pub bink: bink::Bink,
    /// The title the game gave its window.
    pub window_title: String,
    /// Wall-clock mode (the player): time is real, idle waits sleep.
    pub realtime: Option<std::time::Instant>,
    /// Sound output (the player); None: sound only advances.
    pub mixer: Option<mixer::Mixer>,
    /// TranslateMessage makes WM_CHAR from key presses (headless input);
    /// the player sends WM_CHAR itself from the typed text.
    pub synth_chars: bool,
    /// A fast path is being verified (nested ones then just run).
    pub verifying: bool,
    /// Fast path calls and verification results, by name.
    pub fast_stats: HashMap<&'static str, fast::Stats>,
    /// Spin detection: steps at the last empty PeekMessage, and how many
    /// empty polls came close together.
    last_poll: u64,
    idle_polls: u32,
    /// Milliseconds skipped because the game was only spinning.
    pub idle_ms: u64,
    /// Main-thread instruction pointers sampled at each service tick.
    pub samples: HashMap<u32, u64>,
}

pub const THUNK_BASE: u32 = 0xF100_0000;

impl Platform {
    pub fn new(cfg: Config, m: &mut Machine) -> Platform {
        let mut p = Platform {
            vfs: vfs::Vfs::new(cfg.game_dir.clone()),
            cfg,
            thunks: HashMap::new(),
            next_thunk: THUNK_BASE,
            com: com::Objects::default(),
            ddraw: ddraw::DDraw::default(),
            dsound: dsound::DSound::default(),
            dinput: dinput::DInput::default(),
            handles: HashMap::new(),
            next_handle: 0x100,
            heap_sizes: HashMap::new(),
            tls: vec![HashMap::new()],
            last_error: 0,
            threads: vec![Thread { id: 1, cpu: Cpu::default(), state: ThreadState::Ready, wake_at: None }],
            current: 0,
            events: HashMap::new(),
            timers: Vec::new(),
            skipped_ms: 0,
            next_service: 0,
            depth: 0,
            wndproc: 0,
            hwnd: 0,
            messages: VecDeque::new(),
            cursor_count: 0,
            log: Vec::new(),
            calls: BTreeMap::new(),
            quiet: false,
            samples: HashMap::new(),
            fast_stats: HashMap::new(),
            verifying: false,
            window_title: String::new(),
            realtime: None,
            mixer: None,
            synth_chars: true,
            last_poll: 0,
            idle_polls: 0,
            idle_ms: 0,
            bink: bink::Bink::default(),
        };
        let dll = p.vfs.disk_path("binkw32.dll").and_then(|f| std::fs::read(f).ok());
        if let Err(e) = p.bink.load_tables(dll) {
            p.note(format!("Bink videos will be black: {e}"));
        }
        if p.cfg.fast_paths {
            for name in fast::install(&mut p, m) {
                p.note(format!("fast path: {name}"));
            }
        }
        // Imports: the machine already hooks their thunks; remember names.
        let names: Vec<(u32, String)> = (0..1024u32)
            .filter_map(|i| {
                let a = ra_x86::machine::THUNKS + 16 * i;
                m.import_name(a).map(|n| (a, n.rsplit('!').next().unwrap().to_string()))
            })
            .collect();
        for (a, n) in names {
            p.thunks.insert(a, Thunk::Api(n));
        }
        p
    }

    /// A new hooked address standing for `thunk`.
    pub fn new_thunk(&mut self, m: &mut Machine, thunk: Thunk) -> u32 {
        let a = self.next_thunk;
        self.next_thunk += 8;
        self.thunks.insert(a, thunk);
        m.hook(a);
        a
    }

    pub fn new_handle(&mut self, h: win32::Handle) -> u32 {
        let n = self.next_handle;
        self.next_handle += 4;
        self.handles.insert(n, h);
        n
    }

    /// Queues a window message for the game's window.
    pub fn post(&mut self, message: u32, wparam: u32, lparam: u32) {
        let hwnd = self.hwnd;
        self.messages.push_back(Msg { hwnd, message, wparam, lparam });
    }

    /// Input helpers (window messages, as the game reads them).
    pub fn mouse_move(&mut self, x: u32, y: u32) {
        self.post(0x200, 0, (y << 16) | (x & 0xffff));
    }
    pub fn mouse_button(&mut self, x: u32, y: u32, right: bool, down: bool) {
        let msg = match (right, down) {
            (false, true) => 0x201,
            (false, false) => 0x202,
            (true, true) => 0x204,
            (true, false) => 0x205,
        };
        let held = if down { if right { 2 } else { 1 } } else { 0 };
        self.post(msg, held, (y << 16) | (x & 0xffff));
    }
    pub fn key(&mut self, vk: u32, down: bool) {
        self.post(if down { 0x100 } else { 0x101 }, vk, if down { 1 } else { 0xC000_0001 });
    }

    /// Called when the main thread finds no message waiting. Several such
    /// polls in quick succession mean the game is spinning until the timer
    /// or a sound event changes something; nothing else can happen before
    /// then, so the clock jumps to the next timer tick.
    pub fn idle_poll(&mut self, m: &mut Machine) -> Result<(), Stop> {
        if self.current != 0 || self.depth > 0 || !self.cfg.idle_skip {
            return Ok(());
        }
        let gap = m.steps - self.last_poll;
        self.last_poll = m.steps;
        self.idle_polls = if gap < 5_000 { self.idle_polls + 1 } else { 0 };
        if self.idle_polls < 3 {
            return Ok(());
        }
        let now = self.now(m);
        let next = self.timers.iter().map(|t| t.next_due).min().unwrap_or(now + 1);
        // Short sleeps keep the sound production smooth on the real clock.
        let skip = next.saturating_sub(now).clamp(1, if self.realtime.is_some() { 5 } else { 10 });
        self.idle(skip);
        self.idle_ms += skip;
        self.next_service = m.steps;
        Ok(())
    }

    /// Virtual time in milliseconds.
    pub fn now(&self, m: &Machine) -> u64 {
        match self.realtime {
            Some(t0) => t0.elapsed().as_millis() as u64,
            None => m.steps / self.cfg.steps_per_ms + self.skipped_ms,
        }
    }

    /// Idle time: skipped on the virtual clock, slept on the real one.
    pub fn idle(&mut self, ms: u64) {
        if self.realtime.is_some() {
            std::thread::sleep(std::time::Duration::from_millis(ms.max(1)));
        } else {
            self.skipped_ms += ms.max(1);
        }
    }

    pub fn note(&mut self, s: impl Into<String>) {
        let s = s.into();
        if !self.quiet {
            eprintln!("[win] {s}");
        }
        self.log.push(s);
    }

    /// Runs a guest function as a callback (window procedure, timer, enum
    /// callback) on the current thread.
    pub fn callback(&mut self, m: &mut Machine, addr: u32, args: &[u32]) -> Result<u32, Stop> {
        self.depth += 1;
        let r = m.call(self, addr, args);
        self.depth -= 1;
        r
    }

    /// Runs the main thread from the executable's entry point until it
    /// stops, servicing timers, threads and sound in between, and stopping
    /// after `limit_ms` of virtual time.
    pub fn run_main(&mut self, m: &mut Machine, entry: u32, limit_ms: u64) -> Stop {
        self.start(m, entry);
        self.run_until(m, limit_ms)
    }

    /// Points the main thread at the entry point.
    pub fn start(&mut self, m: &mut Machine, entry: u32) {
        m.cpu.eip = entry;
        let esp = m.cpu.r[ESP];
        let _ = m.mem.write32(esp, SENTINEL);
        self.next_service = m.steps;
    }

    /// Runs the main thread (and the rest) until `limit_ms` of virtual time,
    /// or until something stops it. Can be called again to continue.
    pub fn run_until(&mut self, m: &mut Machine, limit_ms: u64) -> Stop {
        loop {
            if let Err(stop) = m.step(self) {
                match stop {
                    Stop::Yield { .. } => {
                        // The main thread waits: let time pass until
                        // something can wake it.
                        self.idle(1);
                        if let Err(s) = self.service(m) {
                            return s;
                        }
                    }
                    s => return s,
                }
            }
            if m.cpu.eip == SENTINEL {
                return Stop::Exit(m.cpu.r[0]);
            }
            if m.steps >= self.next_service {
                self.next_service = m.steps + self.cfg.steps_per_ms;
                *self.samples.entry(m.cpu.eip).or_default() += 1;
                if let Err(s) = self.service(m) {
                    return s;
                }
                if self.now(m) >= limit_ms {
                    return Stop::Host(format!("time limit {limit_ms} ms reached"));
                }
            }
        }
    }

    /// Fires due timers, advances sound buffers, and runs worker threads
    /// that can make progress. Called between main-thread instructions.
    pub fn service(&mut self, m: &mut Machine) -> Result<(), Stop> {
        if self.depth > 0 || self.current != 0 {
            return Ok(());
        }
        let now = self.now(m);
        // Timers (each a callback on the timer thread; run inline).
        let mut i = 0;
        while i < self.timers.len() {
            if now >= self.timers[i].next_due {
                let (id, cb, user) = (self.timers[i].id, self.timers[i].callback, self.timers[i].user);
                let t = &mut self.timers[i];
                if t.periodic {
                    t.next_due = (t.next_due + t.period).max(now.saturating_sub(100));
                } else {
                    t.next_due = u64::MAX;
                }
                // The timer runs on its own thread in Windows: it must not
                // disturb any register of the interrupted main thread.
                let saved = m.cpu.clone();
                let r = self.callback(m, cb, &[id, 0, user, 0, 0]);
                m.cpu = saved;
                r?;
            }
            i += 1;
        }
        // Sound buffers: play cursors and position notifications.
        let (signals, spans) = self.dsound.advance(now);
        if let Some(mx) = self.mixer.as_mut() {
            mx.mix(m, &self.dsound, &spans, now);
        }
        for e in signals {
            if let Some(ev) = self.events.get_mut(&e) {
                ev.signaled = true;
            }
        }
        // Worker threads.
        for k in 1..self.threads.len() {
            if self.threads[k].state != ThreadState::Finished {
                self.run_thread(m, k, 200_000)?;
            }
        }
        Ok(())
    }

    /// Switches to worker thread `k` and runs it until it blocks, finishes
    /// or uses up `budget` instructions.
    fn run_thread(&mut self, m: &mut Machine, k: usize, budget: u64) -> Result<(), Stop> {
        let main = std::mem::replace(&mut m.cpu, self.threads[k].cpu.clone());
        self.current = k;
        let start = m.steps;
        let mut result = Ok(());
        loop {
            match m.step(self) {
                Ok(()) => {}
                Err(Stop::Yield { .. }) => {
                    self.threads[k].state = ThreadState::Blocked;
                    break;
                }
                Err(e) => {
                    self.note(format!("thread {} stopped: {e}", self.threads[k].id));
                    self.threads[k].state = ThreadState::Finished;
                    result = Err(e);
                    break;
                }
            }
            if m.cpu.eip == SENTINEL {
                self.threads[k].state = ThreadState::Finished;
                break;
            }
            if m.steps - start >= budget {
                self.threads[k].state = ThreadState::Ready;
                break;
            }
        }
        self.threads[k].cpu = std::mem::replace(&mut m.cpu, main);
        self.current = 0;
        result
    }

    /// Creates a thread starting at `start(param)` with its own stack.
    pub fn spawn(&mut self, m: &mut Machine, start: u32, param: u32) -> u32 {
        let stack = m.alloc(0x40000);
        let mut cpu = Cpu::default();
        cpu.r[ESP] = stack + 0x40000 - 16;
        let _ = m.mem.write32(cpu.r[ESP] + 4, param);
        let _ = m.mem.write32(cpu.r[ESP], SENTINEL);
        cpu.eip = start;
        let id = 0x100 + self.threads.len() as u32;
        self.threads.push(Thread { id, cpu, state: ThreadState::Ready, wake_at: None });
        self.tls.push(HashMap::new());
        id
    }

    /// True when the event is signaled; auto-reset events reset.
    pub fn take_event(&mut self, h: u32) -> bool {
        match self.events.get_mut(&h) {
            Some(e) if e.signaled => {
                if !e.manual_reset {
                    e.signaled = false;
                }
                true
            }
            _ => false,
        }
    }
}

impl Host for Platform {
    fn hook(&mut self, m: &mut Machine, addr: u32) -> Flow {
        let Some(thunk) = self.thunks.get(&addr).cloned() else {
            return Flow::Stop(format!("no thunk at {addr:#x}"));
        };
        match thunk {
            Thunk::Api(name) => {
                *self.calls.entry(name.clone()).or_default() += 1;
                win32::call(self, m, &name)
            }
            Thunk::Fast(i) => fast::dispatch(self, m, i),
            Thunk::Com { iface, method } => {
                *self.calls.entry(format!("{iface:?}::{method}")).or_default() += 1;
                com::call(self, m, iface, method)
            }
        }
    }
}

/// Reads argument `n` of the current hooked call.
pub fn arg(m: &Machine, n: u32) -> u32 {
    m.arg(n).unwrap_or(0)
}

/// Returns from a stdcall function with `n` arguments.
pub fn ret(eax: u32, n: u32) -> Flow {
    Flow::Return { eax, pop: 4 * n }
}

pub fn cstr(m: &Machine, a: u32) -> String {
    if a == 0 {
        return String::new();
    }
    let b = m.mem.cstr(a, 1024).unwrap_or_default();
    b.iter().map(|&c| c as char).collect()
}

/// Writes a NUL-terminated string into a guest buffer of `cap` bytes;
/// returns the length written (without the NUL).
pub fn put_str(m: &mut Machine, a: u32, cap: u32, s: &str) -> u32 {
    if cap == 0 || a == 0 {
        return 0;
    }
    let n = s.len().min(cap as usize - 1);
    let mut b = s.as_bytes()[..n].to_vec();
    b.push(0);
    if let Ok(d) = m.mem.slice_mut(a, b.len() as u32) {
        d.copy_from_slice(&b);
    }
    n as u32
}

pub fn zero(m: &mut Machine, a: u32, n: u32) {
    if let Ok(d) = m.mem.slice_mut(a, n) {
        d.fill(0);
    }
}

pub fn guid(m: &Machine, a: u32) -> [u8; 16] {
    let mut g = [0u8; 16];
    if let Ok(s) = m.mem.slice(a, 16) {
        g.copy_from_slice(s);
    }
    g
}
