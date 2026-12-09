# How ra-engine works

Runaway's game logic is compiled C in `Runaway.exe`: rooms, puzzles and
conversations are code, not scripts. Rather than rewrite that code,
ra-engine runs the original executable in an x86 interpreter and provides,
in Rust, the Windows it expects. The executable is read from the player's
own game folder; nothing of it is stored here.

## The interpreter (`ra-x86`)

- Loads the PE image at its base address (0x400000) into flat memory, plus
  a stack, a heap and a thread block for `fs:`.
- Instructions are decoded once (with `iced-x86`) and cached per address.
  About 40 common integer instructions are translated into pre-decoded
  micro-ops with their operands resolved; the rest, string instructions and
  the x87 FPU go through a general path.
- *Hooks*: an address can be handed to the host. Every imported function
  gets a fake address that is hooked, so calls into "Windows" land in Rust.
- Speed: roughly 60–100 million instructions per second.

## The platform (`ra-win`)

- **Win32**: files, heap, TLS, critical sections, code pages, time, window
  messages, the C library start-up's needs.
- **Files** resolve inside the game folder, ignoring case, drive letters
  and the DVD/hard-disk path variants. Writes to game data stay in memory;
  only the `SAVEGAME` folder is written (the player sets it; headless runs
  keep saves in memory).
- **Threads**: the game's sound threads run cooperatively. A thread that
  waits blocks; the wait is checked again when it resumes. The 10 ms
  multimedia timer runs between main-thread instructions, preserving all
  registers.
- **DirectDraw 7**: surfaces are plain guest memory, so the game's software
  renderer draws into them; 16- and 32-bit modes, gamma ramps (fades and
  brightness).
- **DirectSound**: buffers with play cursors and position notifications;
  `mixer.rs` resamples and mixes them for the sound card, with volume and
  pan.
- **DirectInput**, **DirectMusic** and **D3D8** only need to exist (the
  game's DirectX version check).
- **Bink**: `BinkOpen`… backed by `ra-bink`.
- **Clock**: headless runs use a virtual clock driven by the instruction
  count, so they are exactly repeatable; the player uses the real clock and
  sleeps while the game waits for its timer.

## Fast paths

A few hot routines run natively: the screen copy into the back buffer, the
C library's `__ftol`, and the whole sprite routine (box-filter scaling of
the characters, then shadow and alpha blending into the scene). Each is
installed only when the original code at its address matches (by hash), so
another build of the game simply runs everything interpreted.

`ra-tool boot … --verify-fast` checks them: it runs the original from the
same state, records every register, flag and written byte, undoes it, runs
the native version and compares. All of them match exactly.

## Videos (`ra-bink`)

The videos are Bink 1 (`BIKi`), all silent; the sound of the cut scenes
comes from the game's own audio files. On disk the first kilobyte of each
video is scrambled; `Datav/DATAVC00.000` holds the real headers (each byte
XOR the previous encrypted byte), and the game writes the real header in
before playing and scrambles it again afterwards. ra-engine reads through
that write in memory, never touching the files.

## Notes on the game

- **Video definition**: "high" tries a 1024×768×24 display, then 32, then
  16, and converts each 16-bit pixel through a colour table; "low" uses 16
  directly. The setting lives in byte 10 of `Resource/RESOURCE.000`.
- **Rooms** (`Resource/RESOURCE.<room>`): 40 offsets and 40 sizes; slot 0
  is the background, raw RGB565, 600 pixels high; sprites and masks are
  lists of horizontal spans.
- **Text** (`Resource/RESOURCE.003`): 321-byte records minus a 321-byte key.
- **Voices** (`Dataa/DATAACA?.000`): raw unsigned 8-bit, 16 kHz mono.

## Tools

```sh
ra-tool boot GAME --ms 40000 --every 2000 --shot out/s.png --key 27@31000   # headless run, screenshots, Esc at 31 s
ra-tool boot GAME --ms 60000 --click 186,347@36000 --save-dir COPY --measure-from 42000
ra-tool boot GAME --ms 20000 --wav out/intro.wav          # capture the mixed sound
ra-tool boot GAME --ms 20000 --no-fast --no-idle          # exact regression run
ra-tool bink FILE.bik --dll binkw32.dll --framecrc crc.txt   # compare with ffmpeg -f framecrc
```
