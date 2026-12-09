//! ra-engine: plays the game from its own executable and data files. The
//! original code runs in the interpreter on a Rust-implemented Windows
//! (`ra-win`), in its own thread on the wall clock; this window shows its
//! frames, plays its sound and passes it mouse and keyboard input as the
//! window messages it expects.

mod audio;
mod keys;
mod screen;

use std::num::NonZeroU32;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result};
use clap::Parser;
use ra_win::mixer::{Mixer, Ring};
use ra_win::{Config, Platform};
use ra_x86::{Machine, Pe, Stop};
use screen::Layout;
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::{ElementState, KeyEvent, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{Fullscreen, Window, WindowId};

#[derive(Parser)]
#[command(version, about = "Plays the game from its original executable and data files")]
struct Args {
    /// The game folder (holding the executable, Resource, Dataa, Datav).
    #[arg(default_value = ".")]
    game: PathBuf,
    /// Start in a window instead of full screen.
    #[arg(long)]
    window: bool,
    /// Window size as a multiple of 1024×768 (fractions allowed).
    #[arg(long, default_value_t = 1.0)]
    scale: f64,
    /// Speed of the emulated processor, in millions of instructions per
    /// second (higher: smoother, needs a faster computer).
    #[arg(long, default_value_t = 60)]
    mips: u64,
    /// Offer only 16-bit display modes (the game's "Video definition: low").
    #[arg(long)]
    low: bool,
    /// No sound.
    #[arg(long)]
    mute: bool,
    /// Run without a window for this many seconds and report (for tests).
    #[arg(long)]
    headless: Option<u64>,
}

/// Input for the game thread.
enum Input {
    Move(u32, u32),
    Button { right: bool, down: bool },
    Key { vk: u32, down: bool, repeat: bool },
    Char(u32),
}

/// What the game thread hands the window.
#[derive(Default)]
struct Shared {
    frame: Mutex<Option<(u32, u32, Vec<u32>)>>,
    title: Mutex<Option<String>>,
    exited: AtomicBool,
    error: Mutex<Option<String>>,
}

/// The game thread: runs the original executable in real time.
fn run_game(
    args_game: PathBuf,
    cfg_mips: u64,
    low: bool,
    ring: Option<Arc<Mutex<Ring>>>,
    input: Receiver<Input>,
    shared: Arc<Shared>,
    wake: Box<dyn Fn() + Send>,
) {
    let result = (|| -> Result<()> {
        let vfs = ra_win::vfs::Vfs::new(args_game.clone());
        let exe = vfs.disk_path("Runaway.exe").context("the game's executable is not in the game folder")?;
        let pe = Pe::parse(&std::fs::read(&exe)?)?;
        let mut m = Machine::new(&pe);
        let mut cfg = Config::new(args_game.clone());
        cfg.steps_per_ms = cfg_mips.max(1) * 1000;
        cfg.true_colour = !low;
        let mut p = Platform::new(cfg, &mut m);
        p.quiet = true;
        p.realtime = Some(Instant::now());
        p.synth_chars = false;
        // Saves live in the game's own save folder, shared with the original.
        p.vfs.save_dir = vfs.disk_path("SAVEGAME").filter(|d| d.is_dir()).or_else(|| Some(args_game.join("SAVEGAME")));
        if let Some(ring) = ring {
            p.mixer = Some(Mixer::new(ring));
        }
        p.start(&mut m, pe.entry_point);
        let mut frames = 0;
        let mut buttons = 0u32;
        let mut mouse = (0u32, 0u32);
        loop {
            // Input since the last slice (mouse moves coalesced).
            let mut moved = None;
            for i in input.try_iter() {
                match i {
                    Input::Move(x, y) => moved = Some((x, y)),
                    other => {
                        if let Some((x, y)) = moved.take() {
                            mouse = (x, y);
                            p.post(0x200, buttons, (y << 16) | x);
                        }
                        match other {
                            Input::Button { right, down } => {
                                let bit = if right { 2 } else { 1 };
                                buttons = if down { buttons | bit } else { buttons & !bit };
                                let msg = match (right, down) {
                                    (false, true) => 0x201,
                                    (false, false) => 0x202,
                                    (true, true) => 0x204,
                                    (true, false) => 0x205,
                                };
                                p.post(msg, buttons, (mouse.1 << 16) | mouse.0);
                            }
                            Input::Key { vk, down: true, repeat } => {
                                p.post(0x100, vk, 1 | if repeat { 1 << 30 } else { 0 });
                            }
                            Input::Key { vk, down: false, .. } => p.post(0x101, vk, 0xC000_0001),
                            Input::Char(c) => p.post(0x102, c, 1),
                            Input::Move(..) => {}
                        }
                    }
                }
            }
            if let Some((x, y)) = moved {
                mouse = (x, y);
                p.post(0x200, buttons, (y << 16) | x);
            }
            // Run a slice of real time.
            let until = p.now(&m) + 5;
            match p.run_until(&mut m, until) {
                Stop::Host(s) if s.starts_with("time limit") => {}
                Stop::Exit(_) => return Ok(()),
                other => {
                    let eip = m.cpu.eip;
                    anyhow::bail!("the game stopped: {other} (at {eip:#010x}: {})", m.disasm(eip));
                }
            }
            if p.ddraw.frames != frames {
                frames = p.ddraw.frames;
                if let Some(f) = p.ddraw.screen(&m) {
                    *shared.frame.lock().unwrap() = Some(f);
                    wake();
                }
            }
            if shared.title.lock().unwrap().is_none() && !p.window_title.is_empty() {
                *shared.title.lock().unwrap() = Some(p.window_title.clone());
            }
        }
    })();
    if let Err(e) = result {
        *shared.error.lock().unwrap() = Some(format!("{e:#}"));
    }
    shared.exited.store(true, Ordering::SeqCst);
    wake();
}

struct App {
    args: Args,
    shared: Arc<Shared>,
    input: Sender<Input>,
    window: Option<Rc<Window>>,
    surface: Option<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
    layout: Layout,
    fullscreen: bool,
    modifiers: ModifiersState,
    wslg: bool,
    error: Option<anyhow::Error>,
    titled: bool,
}

impl App {
    fn create_window(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let size = PhysicalSize::new((screen::W as f64 * self.args.scale) as u32, (screen::H as f64 * self.args.scale) as u32);
        let attrs = Window::default_attributes()
            .with_title("ra-engine")
            .with_inner_size(size)
            .with_min_inner_size(PhysicalSize::new(screen::W / 4, screen::H / 4))
            .with_decorations(!self.wslg)
            .with_fullscreen(self.fullscreen.then_some(Fullscreen::Borderless(None)))
            .with_window_icon(window_icon());
        #[cfg(windows)]
        let attrs = {
            use winit::platform::windows::WindowAttributesExtWindows;
            attrs.with_taskbar_icon(window_icon())
        };
        let window = Rc::new(event_loop.create_window(attrs)?);
        let context = softbuffer::Context::new(window.clone()).map_err(|e| anyhow::anyhow!("{e}"))?;
        let surface = softbuffer::Surface::new(&context, window.clone()).map_err(|e| anyhow::anyhow!("{e}"))?;
        // The game draws its own cursor.
        window.set_cursor_visible(false);
        let s = window.inner_size();
        self.layout = Layout::new(s.width, s.height);
        self.window = Some(window);
        self.surface = Some(surface);
        Ok(())
    }

    fn redraw(&mut self) -> Result<()> {
        let (Some(window), Some(surface)) = (&self.window, &mut self.surface) else { return Ok(()) };
        let size = window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else { return Ok(()) };
        if self.layout.window != (size.width, size.height) {
            self.layout = Layout::new(size.width, size.height);
        }
        let Some((sw, sh, pixels)) = self.shared.frame.lock().unwrap().clone() else { return Ok(()) };
        surface.resize(w, h).map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut buffer = surface.buffer_mut().map_err(|e| anyhow::anyhow!("{e}"))?;
        screen::present(&self.layout, &pixels, sw, sh, &mut buffer);
        buffer.present().map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(())
    }

    fn toggle_fullscreen(&mut self) {
        self.fullscreen = !self.fullscreen;
        if let Some(w) = &self.window {
            w.set_fullscreen(self.fullscreen.then_some(Fullscreen::Borderless(None)));
        }
    }

    fn keyboard(&mut self, event: KeyEvent) {
        let PhysicalKey::Code(code) = event.physical_key else { return };
        let down = event.state == ElementState::Pressed;
        let alt = self.modifiers.alt_key();
        if down && (code == KeyCode::F11 || (alt && code == KeyCode::Enter)) {
            self.toggle_fullscreen();
            return;
        }
        // With Alt held Windows sends WM_SYSKEY*, which the game ignores.
        if alt {
            return;
        }
        let Some(vk) = keys::virtual_key(code) else { return };
        let _ = self.input.send(Input::Key { vk: vk as u32, down, repeat: event.repeat });
        if down {
            let ctrl = self.modifiers.control_key();
            let chars: Vec<i32> = match keys::control_char(vk, ctrl) {
                Some(c) => vec![c],
                None if ctrl => vec![],
                None => event.text.iter().flat_map(|t| t.chars()).filter_map(keys::cp1252).collect(),
            };
            for c in chars {
                let _ = self.input.send(Input::Char(c as u32));
            }
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none()
            && let Err(e) = self.create_window(event_loop)
        {
            self.error = Some(e.context("opening the window"));
            event_loop.exit();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, _: ()) {
        if self.shared.exited.load(Ordering::SeqCst) {
            if let Some(e) = self.shared.error.lock().unwrap().take() {
                self.error = Some(anyhow::anyhow!(e));
            }
            event_loop.exit();
            return;
        }
        if let Some(w) = &self.window {
            if !self.titled
                && let Some(t) = self.shared.title.lock().unwrap().clone()
            {
                w.set_title(&t);
                self.titled = true;
            }
            w.request_redraw();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => {
                if let Err(e) = self.redraw() {
                    self.error = Some(e.context("drawing"));
                    event_loop.exit();
                }
            }
            WindowEvent::Resized(size) => {
                self.layout = Layout::new(size.width, size.height);
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::CursorMoved { position, .. } => {
                let (x, y) = self.layout.game_point(position.x, position.y);
                let _ = self.input.send(Input::Move(x, y));
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let right = match button {
                    MouseButton::Left => false,
                    MouseButton::Right => true,
                    _ => return,
                };
                let _ = self.input.send(Input::Button { right, down: state == ElementState::Pressed });
            }
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => self.keyboard(event),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        event_loop.set_control_flow(ControlFlow::Wait);
    }
}

/// The "RA" icon (from `tools/make_icon.py`) for the window and, on
/// Windows, the taskbar.
fn window_icon() -> Option<winit::window::Icon> {
    const RGBA: &[u8] = include_bytes!("../../../assets/ra-engine-64.rgba");
    winit::window::Icon::from_rgba(RGBA.to_vec(), 64, 64).ok()
}

/// The event loop; on Linux falls back to X11 when the Wayland socket is
/// missing (some WSLg setups).
fn event_loop() -> Result<EventLoop<()>> {
    #[allow(unused_mut)]
    let mut builder = EventLoop::with_user_event();
    #[cfg(all(unix, not(any(target_os = "macos", target_os = "ios", target_os = "android"))))]
    {
        use winit::platform::x11::EventLoopBuilderExtX11;
        let var = |k| std::env::var_os(k).filter(|v| !v.is_empty());
        let wayland_socket = var("WAYLAND_DISPLAY").map(|d| {
            let d = PathBuf::from(d);
            if d.is_absolute() { d } else { var("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_default().join(d) }
        });
        if wayland_socket.is_some_and(|p| !p.exists()) && var("DISPLAY").is_some() {
            builder.with_x11();
        }
    }
    Ok(builder.build()?)
}

/// WSLg quirks (see orcbook): its sockets live in /mnt/wslg/runtime-dir,
/// and its compositor crashes on winit's client-side decorations.
#[cfg(target_os = "linux")]
fn wslg_setup() -> bool {
    let runtime = std::path::Path::new("/mnt/wslg/runtime-dir");
    if !runtime.is_dir() {
        return false;
    }
    if let Some(display) = std::env::var_os("WAYLAND_DISPLAY").filter(|d| !d.is_empty()) {
        let current = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_default();
        if !current.join(&display).exists() && runtime.join(&display).exists() {
            // SAFETY: first thing in main, before any other thread exists.
            unsafe { std::env::set_var("XDG_RUNTIME_DIR", runtime) };
        }
    }
    true
}

#[cfg(not(target_os = "linux"))]
fn wslg_setup() -> bool {
    false
}

/// `--headless N`: the game thread alone, with scripted Esc (main menu)
/// after 31 s, then a report.
fn headless(args: &Args, seconds: u64) -> Result<()> {
    let shared = Arc::new(Shared::default());
    let (tx, rx) = channel();
    let ring = Arc::new(Mutex::new(Ring::new(44_100)));
    let (game, mips, low, sh, r) = (args.game.clone(), args.mips, args.low, shared.clone(), ring.clone());
    let frames = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let f2 = frames.clone();
    std::thread::Builder::new().stack_size(64 << 20).spawn(move || {
        run_game(game, mips, low, Some(r), rx, sh, Box::new(move || {
            f2.fetch_add(1, Ordering::Relaxed);
        }))
    })?;
    let t0 = Instant::now();
    let mut sound = 0usize;
    let mut sent = false;
    // Drain like a sound card: 10 ms blocks at real-time pace.
    let mut block = vec![0f32; 2 * 441];
    let mut pulled = 0u64;
    while t0.elapsed().as_secs() < seconds && !shared.exited.load(Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(2));
        while pulled * 10 < t0.elapsed().as_millis() as u64 {
            ring.lock().unwrap().pull(&mut block);
            sound += block.len();
            pulled += 1;
        }
        if !sent && t0.elapsed().as_secs() >= 31 {
            let _ = tx.send(Input::Move(500, 400));
            let _ = tx.send(Input::Key { vk: 0x1B, down: true, repeat: false });
            let _ = tx.send(Input::Char(0x1B));
            let _ = tx.send(Input::Key { vk: 0x1B, down: false, repeat: false });
            sent = true;
        }
    }
    let frame = shared.frame.lock().unwrap().as_ref().map(|(w, h, px)| (*w, *h, px.iter().filter(|&&p| p != 0).count()));
    println!(
        "headless {seconds} s: {} frames, title {:?}, {:.1} s of sound ({} underruns), last frame {:?} (non-black pixels), error {:?}",
        frames.load(Ordering::Relaxed),
        shared.title.lock().unwrap(),
        sound as f64 / 88_200.0,
        ring.lock().unwrap().underruns,
        frame,
        shared.error.lock().unwrap()
    );
    Ok(())
}

/// The game folder: as given; by default the current folder, or the
/// folder holding this program if the game isn't in the current one.
fn game_folder(given: PathBuf) -> PathBuf {
    let has_game = |d: &std::path::Path| ra_win::vfs::Vfs::new(d.to_path_buf()).disk_path("Runaway.exe").is_some();
    if given != std::path::Path::new(".") || has_game(&given) {
        return given;
    }
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.to_path_buf()))
        .filter(|d| has_game(d))
        .unwrap_or(given)
}

fn main() -> Result<()> {
    let wslg = wslg_setup();
    let mut args = Args::parse();
    args.game = game_folder(args.game);
    if let Some(n) = args.headless {
        return headless(&args, n);
    }
    let event_loop = event_loop()?;
    let shared = Arc::new(Shared::default());
    let (tx, rx) = channel();

    let ring = Arc::new(Mutex::new(Ring::new(44_100)));
    let audio = if args.mute {
        None
    } else {
        match audio::start(ring.clone()) {
            Ok(out) => {
                eprintln!("sound: {}", out.description);
                Some(out)
            }
            Err(e) => {
                eprintln!("no sound ({e:#})");
                None
            }
        }
    };
    let game_ring = audio.as_ref().map(|_| ring.clone());

    let wake = event_loop.create_proxy();
    let (game, mips, low) = (args.game.clone(), args.mips, args.low);
    let sh = shared.clone();
    std::thread::Builder::new()
        .name("game".into())
        .stack_size(64 << 20)
        .spawn(move || {
            run_game(game, mips, low, game_ring, rx, sh, Box::new(move || {
                let _ = wake.send_event(());
            }))
        })?;

    let mut app = App {
        fullscreen: !args.window,
        args,
        shared,
        input: tx,
        window: None,
        surface: None,
        layout: Layout::new(screen::W, screen::H),
        modifiers: ModifiersState::empty(),
        wslg,
        error: None,
        titled: false,
    };
    event_loop.run_app(&mut app)?;
    drop(audio);
    match app.error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_window_icon_loads() {
        assert!(super::window_icon().is_some(), "assets/ra-engine-64.rgba is 64×64 RGBA");
    }
}
