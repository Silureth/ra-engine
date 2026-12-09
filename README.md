# ra-engine

[![license: MIT / Apache-2.0](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue)](#licence)
[![platform: Windows / Linux](https://img.shields.io/badge/platform-Windows%20%2F%20Linux-blue)](https://github.com/Silureth/ra-engine/releases/latest)
[![release](https://img.shields.io/github/v/release/Silureth/ra-engine)](https://github.com/Silureth/ra-engine/releases/latest)
[![CI](https://github.com/Silureth/ra-engine/actions/workflows/ci.yml/badge.svg)](https://github.com/Silureth/ra-engine/actions/workflows/ci.yml)
[![dependency audit](https://github.com/Silureth/ra-engine/actions/workflows/audit.yml/badge.svg)](https://github.com/Silureth/ra-engine/actions/workflows/audit.yml)
[![provenance: attested](https://img.shields.io/badge/provenance-attested-brightgreen)](https://github.com/Silureth/ra-engine/attestations)
[![VirusTotal: scan reports](https://img.shields.io/badge/VirusTotal-scan%20reports-blue)](https://github.com/Silureth/ra-engine/releases/latest#verifying-the-downloads)

Plays **Runaway: A Road Adventure** (Pendulo Studios, 2001) on today's
Windows and Linux, from the game's own files, written in Rust.

The game's original code runs in a built-in x86 interpreter on a Windows
written in Rust: files, timers, threads, DirectDraw, DirectSound,
DirectInput and a Bink video decoder. Nothing of the original needs a real
Windows or a graphics driver from 2001, so it runs the same anywhere.

**This repository contains no game data.** You need your own copy of the
game (the GOG release works).

## Playing

1. Download `ra-engine` for your system from the
   [releases](https://github.com/Silureth/ra-engine/releases/latest).
2. Put it in the game folder (next to `Runaway.exe`) and run it, or pass
   the folder: `ra-engine path/to/game`.

There's no setup step: the Video Card Setup tool and `RUNAWAY.INI` aren't
needed. Your saves are the game's own, in its `SAVEGAME` folder, so the
original game and ra-engine share them.

| | |
|---|---|
| `--window` | start in a window (default: full screen); **F11** or **Alt+Enter** toggles |
| `--scale N` | window size as a multiple of 1024×768 |
| `--low` | the game's "Video definition: low" (16-bit colour) |
| `--mips N` | speed of the emulated processor (default 60): higher is smoother, needs a faster computer |
| `--mute` | no sound |

What it fixes compared with running the original on today's Windows:

- **"Video definition: high" works.** The game asks for a 24-bit display
  first; modern Windows accepts and then hands it 32-bit surfaces, which
  scrambles the picture into grey stripes. ra-engine refuses 24-bit like
  the cards of the time, so the game uses true colour as intended.
- **No video setup tool**, no writes into the game's own data files (the
  original writes video headers and settings back into them).

## How it works

See [`docs/how-it-works.md`](docs/how-it-works.md). In short:

- `crates/ra-x86`: the x86 interpreter (pre-decoded instructions, x87).
- `crates/ra-win`: the Windows the game runs on, the sound mixer, and
  native versions of a few hot routines (sprite scaling and blending,
  screen copies), each checked against the original byte for byte.
- `crates/ra-bink`: a Bink video decoder; its tables are read from the
  game's own `binkw32.dll`. Bit-exact with FFmpeg on all 86 videos.
- `crates/ra-engine`: the player (window, input, sound output).
- `crates/ra-tool`: headless runs, screenshots, sound capture, profiling.
- `assets/`: the icon, drawn by `tools/make_icon.py`.

## Building

```sh
cargo build --release                 # target/release/ra-engine
cargo run --release -p ra-engine -- /path/to/game --window
```

Windows from Linux (needs `mingw-w64`):
`cargo build --release -p ra-engine --target x86_64-pc-windows-gnu`.
Linux needs no system packages to build; sound goes through PulseAudio or
PipeWire, the window through Wayland or X11.

## Licence

MIT or Apache-2.0, at your choice: see `LICENSE-MIT` and `LICENSE-APACHE`.
This covers the engine's code only; the game and its data belong to their
owners and are not part of this repository. Sister project:
[wa-orcbook](https://github.com/Silureth/wa-orcbook).
