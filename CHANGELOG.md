# Changelog

## 1.0.0

The first release: ra-engine plays Runaway: A Road Adventure on today's
Windows and Linux, running the game's own `Runaway.exe` in a built-in x86
interpreter on a Windows written in Rust. **No game data is included**:
put `ra-engine` in your game folder (next to `Runaway.exe`) and run it, or
pass the folder: `ra-engine path/to/game`.

- **Plays the game** from its original files: picture, sound, music,
  voices, subtitles, the cut-scene videos, the menus, saving and loading.
  It hasn't been played through end to end yet: please report anything
  that differs from the original.
- **Saves are shared** with the original game, in its `SAVEGAME` folder.
- **No setup**: no Video Card Setup, no `RUNAWAY.INI`.
- **"Video definition: high" works** (true colour); it shows grey stripes
  on today's Windows with the original. `--low` gives the 16-bit mode.
- **Smooth in the heaviest rooms**: the character drawing runs natively,
  checked against the original byte for byte.
- **Window or full screen** (F11 / Alt+Enter), scaled to fit at 4:3.
- **Sound** through PulseAudio/PipeWire on Linux and the default device on
  Windows.
- **Verifiable downloads**: SHA-256 checksums, build provenance
  attestations and VirusTotal scans (see the release notes).
