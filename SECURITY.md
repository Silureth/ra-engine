# Security policy

## Reporting a vulnerability

Please report security problems **privately**, through GitHub's
[private vulnerability reporting](https://github.com/Silureth/ra-engine/security/advisories/new)
(the "Report a vulnerability" button on the repository's Security tab),
not in a public issue.

Include what you found, how to reproduce it (for example a crafted save
game or data file), and which version you used (`ra-engine --version`).
Reports are answered as soon as possible.

## What counts

ra-engine runs the game's executable in an interpreter and reads the
game's data and save games. A file that makes it crash is a bug; one that
makes it run code on the real machine, or read or write files outside the
game folder and its `SAVEGAME` folder, is a security problem. Problems in
the downloads themselves (for example a release file that doesn't match
its attestation or checksum) count too.

## Supported versions

Fixes go into the latest release. The downloads come with SHA-256
checksums, build provenance attestations and VirusTotal scans; see
"Verifying the downloads" in each release's notes.
