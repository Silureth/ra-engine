//! `ra-tool boot GAMEDIR [--ms N] [--shot FILE] [--quiet]`: starts the game
//! from its real entry point on the emulated Windows platform and reports
//! where it stops; optionally saves the screen.

use std::path::PathBuf;

use ra_win::{Config, Platform};
use ra_x86::{Machine, Pe};

pub fn run(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut game = None;
    let mut ms = 10_000u64;
    let mut shot = None;
    let mut quiet = false;
    let mut every = 0u64;
    let mut save_dir = None;
    let mut fast = true;
    let mut idle = true;
    let mut verify = false;
    let mut low = false;
    let mut realtime = false;
    let mut wav: Option<PathBuf> = None;
    let mut measure_from: Option<u64> = None;
    let mut profile_ops = false;
    let mut mips: Option<u64> = None;
    let mut samples_file: Option<PathBuf> = None;
    let mut peeks: Vec<u32> = Vec::new();
    // Scripted input: (time ms, action).
    let mut input: Vec<(u64, Input)> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--ms" => ms = it.next().ok_or("--ms needs a value")?.parse()?,
            "--shot" => shot = Some(PathBuf::from(it.next().ok_or("--shot needs a file")?)),
            "--quiet" => quiet = true,
            "--no-fast" => fast = false,
            "--no-idle" => idle = false,
            "--verify-fast" => verify = true,
            "--low" => low = true,
            "--realtime" => realtime = true,
            "--measure-from" => measure_from = Some(it.next().ok_or("--measure-from needs ms")?.parse()?),
            "--wav" => wav = Some(PathBuf::from(it.next().ok_or("--wav needs a file")?)),
            "--profile-ops" => profile_ops = true,
            "--mips" => mips = Some(it.next().ok_or("--mips needs a value")?.parse::<u64>()?),
            "--samples" => samples_file = Some(PathBuf::from(it.next().ok_or("--samples needs a file")?)),
            "--save-dir" => save_dir = Some(PathBuf::from(it.next().ok_or("--save-dir needs a folder")?)),
            "--peek" => {
                let v = it.next().ok_or("--peek needs an address")?;
                peeks.push(u32::from_str_radix(v.trim_start_matches("0x"), 16)?);
            }
            "--every" => every = it.next().ok_or("--every needs a value")?.parse()?,
            "--key" | "--move" | "--click" | "--rclick" => {
                let v = it.next().ok_or("input needs VALUE@MS")?;
                let (what, at) = v.split_once('@').ok_or("input needs VALUE@MS")?;
                let at: u64 = at.parse()?;
                let nums: Vec<u32> = what.split(',').map(|n| n.parse()).collect::<Result<_, _>>()?;
                // Presses last 150 ms, like a person's.
                match (a.as_str(), nums.as_slice()) {
                    ("--key", [vk]) => {
                        input.push((at, Input::Key(*vk, true)));
                        input.push((at + 150, Input::Key(*vk, false)));
                    }
                    ("--move", [x, y]) => input.push((at, Input::Move(*x, *y))),
                    ("--click" | "--rclick", [x, y]) => {
                        let right = a == "--rclick";
                        input.push((at, Input::Move(*x, *y)));
                        input.push((at + 50, Input::Button(*x, *y, right, true)));
                        input.push((at + 200, Input::Button(*x, *y, right, false)));
                    }
                    _ => return Err(format!("bad input {a} {v}").into()),
                }
            }
            _ => game = Some(PathBuf::from(a)),
        }
    }
    input.sort_by_key(|e| e.0);
    let game = game.ok_or("usage: ra-tool boot GAMEDIR [--ms N] [--shot FILE] [--every MS] [--key VK@MS] [--move X,Y@MS] [--click X,Y@MS] [--rclick X,Y@MS] [--save-dir DIR] [--realtime] [--wav FILE] [--quiet]")?;
    let vfs = ra_win::vfs::Vfs::new(game.clone());
    let exe = vfs.disk_path("Runaway.exe").ok_or("Runaway.exe not found in GAMEDIR")?;
    let pe = Pe::parse(&std::fs::read(exe)?)?;
    let mut m = Machine::new(&pe);
    let mut cfg = Config::new(game);
    cfg.fast_paths = fast;
    cfg.idle_skip = idle;
    cfg.verify_fast = verify;
    cfg.true_colour = !low;
    if let Some(n) = mips {
        cfg.steps_per_ms = n * 1000;
    }
    let mut p = Platform::new(cfg, &mut m);
    p.quiet = quiet;
    // Saves stay in memory unless a folder is given (never the real one
    // by default: test runs must not touch the player's saves).
    p.vfs.save_dir = save_dir;

    if profile_ops {
        m.slow_counts = Some(Default::default());
    }
    let ring = std::sync::Arc::new(std::sync::Mutex::new(ra_win::mixer::Ring::new(44_100)));
    let mut sound: Vec<f32> = Vec::new();
    if wav.is_some() {
        p.mixer = Some(ra_win::mixer::Mixer::new(ring.clone()));
    }
    if realtime {
        p.realtime = Some(std::time::Instant::now());
    }
    let start = std::time::Instant::now();
    p.start(&mut m, pe.entry_point);
    let mut t = if every > 0 { every } else { ms };
    if let Some(at) = measure_from {
        input.push((at, Input::Mark));
        input.sort_by_key(|e| e.0);
    }
    let mut mark: Option<(u64, u64, u64, std::time::Instant)> = None;
    let mut pending = input.into_iter().peekable();
    let stop = loop {
        // Run up to the next input event or screenshot time.
        let target = t.min(ms);
        let stop = loop {
            let next = pending.peek().map(|e| e.0).filter(|&at| at < target);
            let Some(at) = next else {
                // Run in small slices so the captured sound can be drained.
                let s = loop {
                    let until = (p.now(&m) + 50).min(target);
                    let s = p.run_until(&mut m, until);
                    sound.extend(ring.lock().unwrap().data.drain(..));
                    if !matches!(&s, ra_x86::Stop::Host(x) if x.starts_with("time limit")) || until >= target {
                        break s;
                    }
                };
                break s;
            };
            let s = p.run_until(&mut m, at);
            if !matches!(&s, ra_x86::Stop::Host(x) if x.starts_with("time limit")) {
                break s;
            }
            let (_, ev) = pending.next().unwrap();
            println!("  {at} ms: input {ev:?}");
            match ev {
                Input::Key(vk, down) => p.key(vk, down),
                Input::Move(x, y) => p.mouse_move(x, y),
                Input::Button(x, y, right, down) => p.mouse_button(x, y, right, down),
                Input::Mark => {
                    mark = Some((m.steps, p.ddraw.frames, p.idle_ms, std::time::Instant::now()));
                    p.samples.clear();
                }
            }
        };
        let limit = matches!(&stop, ra_x86::Stop::Host(s) if s.starts_with("time limit"));
        if every > 0 && limit
            && let (Some(path), Some((w, h, px))) = (&shot, p.ddraw.screen(&m)) {
                let stem = path.with_extension("");
                let f = PathBuf::from(format!("{}_{:06}.png", stem.display(), t.min(ms)));
                crate::png::rgb888(&f, w, h, &px)?;
                println!("  {} ms: frames {}, wrote {}", t.min(ms), p.ddraw.frames, f.display());
            }
        if !limit || t >= ms {
            break stop;
        }
        t += every;
    };
    let secs = start.elapsed().as_secs_f64();
    if let (Some((steps0, frames0, idle0, t0)), Some(from)) = (mark, measure_from) {
        let virt = (p.now(&m) - from) as f64 / 1000.0;
        let real = t0.elapsed().as_secs_f64();
        let steps = (m.steps - steps0) as f64;
        println!(
            "  segment: {virt:.1} s game, {real:.1} s real ({:.2}x real time), {:.1} fps, busy {:.0}%, {:.0} M instructions per game second",
            virt / real,
            (p.ddraw.frames - frames0) as f64 / virt,
            100.0 - 100.0 * (p.idle_ms - idle0) as f64 / 1000.0 / virt,
            steps / virt / 1e6
        );
    }

    let eip = m.cpu.eip;
    println!("stopped: {stop}");
    println!("  at {eip:#010x}: {}", m.disasm(eip));
    let esp = m.cpu.r[ra_x86::machine::ESP];
    let trail: Vec<String> = (0..(ra_x86::machine::STACK_TOP - esp) / 4)
        .filter_map(|i| m.mem.read32(esp + 4 * i).ok())
        .filter(|v| (0x401000..0x5a5000).contains(v))
        .map(|v| format!("{v:x}"))
        .collect();
    println!("  code addresses on the stack: {}", trail.join(" "));
    let r = &m.cpu.r;
    println!(
        "  eax={:x} ecx={:x} edx={:x} ebx={:x} esp={:x} ebp={:x} esi={:x} edi={:x}",
        r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7]
    );
    println!(
        "  {} instructions, {} ms virtual, {:.2} s real ({:.1} M instructions/s)",
        m.steps,
        p.now(&m),
        secs,
        m.steps as f64 / secs / 1e6
    );
    println!("  frames presented: {}, threads: {}, idle skipped: {} ms", p.ddraw.frames, p.threads.len(), p.idle_ms);
    let mut calls: Vec<_> = p.calls.iter().collect();
    calls.sort_by(|a, b| b.1.cmp(a.1));
    let top: Vec<String> = calls.iter().take(80).map(|(n, c)| format!("{n}×{c}")).collect();
    println!("  calls: {}", top.join(" "));
    for a in &peeks {
        let b = m.mem.slice(*a, 4).map(|s| s.to_vec()).unwrap_or_default();
        println!("  peek {a:#x}: {b:02x?}");
    }
    if let Some(c) = &m.slow_counts {
        let total: u64 = c.values().sum();
        let mut v: Vec<_> = c.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1));
        let top: Vec<String> = v.iter().take(20).map(|(k, n)| format!("{k:?}×{n}")).collect();
        println!("  slow path: {total} of {} instructions ({:.1}%): {}", m.steps, 100.0 * total as f64 / m.steps as f64, top.join(" "));
    }
    for (name, st) in &p.fast_stats {
        println!(
            "  fast path {name}: {} calls{}",
            st.calls,
            if verify { format!(", {} verified, {} mismatches, {} skipped", st.verified, st.mismatches, st.skipped) } else { String::new() }
        );
    }
    let mut samples: Vec<_> = p.samples.iter().collect();
    samples.sort_by(|a, b| b.1.cmp(a.1));
    let hot: Vec<String> = samples.iter().take(12).map(|(a, n)| format!("{a:x}×{n}")).collect();
    println!("  main thread samples: {}", hot.join(" "));
    if let Some(f) = &samples_file {
        let text: String = samples.iter().map(|(a, n)| format!("{a:x} {n}\n")).collect();
        std::fs::write(f, text)?;
    }
    if let Some(g) = &p.ddraw.gamma {
        println!("  gamma ramp: red[255] = {:#06x}, green[128] = {:#06x}", g[255], g[256 + 128]);
    }
    for (i, b) in p.dsound.buffers.iter().enumerate() {
        if !b.notify.is_empty() || b.playing {
            println!(
                "  sound {i}: {} Hz {}ch {}bit size {} playing {} looping {} pos {} notify {} fired {}",
                b.rate, b.channels, b.bits, b.size, b.playing, b.looping, b.play, b.notify.len(), b.fired
            );
        }
    }
    let opened: std::collections::BTreeSet<_> = p.vfs.opened.iter().collect();
    println!("  files: {opened:?}");

    if let Some(path) = &wav {
        let mut out = Vec::with_capacity(44 + sound.len() * 2);
        let data_len = (sound.len() * 2) as u32;
        out.extend(b"RIFF");
        out.extend((36 + data_len).to_le_bytes());
        out.extend(b"WAVEfmt ");
        out.extend(16u32.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(2u16.to_le_bytes());
        out.extend(44_100u32.to_le_bytes());
        out.extend((44_100u32 * 4).to_le_bytes());
        out.extend(4u16.to_le_bytes());
        out.extend(16u16.to_le_bytes());
        out.extend(b"data");
        out.extend(data_len.to_le_bytes());
        for x in &sound {
            out.extend(((x.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_le_bytes());
        }
        std::fs::write(path, out)?;
        let peak = sound.iter().fold(0f32, |a, &x| a.max(x.abs()));
        let rms = (sound.iter().map(|x| x * x).sum::<f32>() / sound.len().max(1) as f32).sqrt();
        println!("  wrote {} ({:.1} s of sound, peak {peak:.2}, rms {rms:.3})", path.display(), sound.len() as f64 / 88_200.0);
    }
    if let Some(path) = shot {
        match p.ddraw.screen(&m) {
            Some((w, h, px)) => {
                crate::png::rgb888(&path, w, h, &px)?;
                println!("  wrote {}", path.display());
            }
            None => println!("  no primary surface yet"),
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum Input {
    Key(u32, bool),
    Move(u32, u32),
    Button(u32, u32, bool, bool),
    /// Start of the measured segment.
    Mark,
}
