# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[semantic versioning](https://semver.org/).

## [0.1.1] - 2026-12-25

Fixes from the first independent review (wave 2, see [VERIFICATION.md](VERIFICATION.md)). Use 0.1.1, not
0.1.0: in 0.1.0 a paired device could write outside a shared folder that contains a link.

### Fixed

- **Security and data loss:** a paired device could write files outside a shared folder through a
  symbolic link or a junction inside it (for example `docs -> C:\Users\me`). The same hole lost files
  between honest devices: a file created in a directory that is a junction on another device was written
  through the junction there, then seen as deleted by that device's next scan (scans skip links), and
  the deletion reached every device, the one that created the file included. A path that passes through
  a link below the folder root is now refused before anything is written, renamed or deleted, and the
  folder shows why.
- File names with C1 control characters (U+0080 to U+009F) are refused like the other control characters.
- A version counter a peer pushed to the maximum no longer crashes a debug build or wraps around to an
  older-looking value in a release build.
- A folder added while a rate-limited link was busy now still asks that peer for its index; the request
  used to be dropped when the send queue was full, until the connection was replaced.
- The default upload limit set with `ronin-mesh limit <rate>` (or the UI) is saved in `config.toml` and
  survives a restart; it used to last only until the daemon stopped.

### Added

- A test for each fix above, and an end-to-end test that kills the sending device mid-transfer.
- `scripts/review-qa.sh`: the review's manual QA of two devices from the CLI and the API (Windows only).

## [0.1.0] - 2026-12-25

First release. Alpha: tested on Windows 11 with every device on `127.0.0.1`.

### Added

- One binary that is the daemon (`ronin-mesh daemon`), the command line and a local web UI.
- Device identity (X25519) and Noise `XX` encrypted connections (`snow`), accepted only for paired keys.
- Pairing with an 8-digit one-time code (SPAKE2 inside the Noise channel, key confirmation bound to the
  handshake) and a six-digit short authentication string confirmed on both devices; from the CLI
  (`pair invite`, `pair join`, `pair confirm <digits>`) or the web UI.
- Content-defined chunking (FastCDC) and BLAKE3 hashing; incremental index exchange; chunks already in a
  folder are reused for edits, renames and copies.
- Version vectors, tombstones and deterministic conflict handling: both versions kept, the conflict
  listed on every device, resolved from the CLI or UI (keep current, keep copy, keep both).
- Chunk-level acknowledgements for resumable downloads after a crash or kill.
- Upload limits per device or as a default, changed live.
- Discovery beacons over loopback UDP (tested) and LAN multicast (untested); pairing by device id.
- History of every change, decision and refusal, with bytes transferred, reused and resumed.
- Web UI drawn as a transit map: devices as stations, folders as coloured lines, transfers as moving
  markers; conflict cards; history timeline; bandwidth charts; pairing dialog. Public Sans bundled.
- Local API protected by a bearer token, Host and Origin checks and a strict Content-Security-Policy;
  loopback only.
- Tests: unit, protocol (tampering, replay, reordering, man in the middle), API and peer boundaries,
  two- and three-device end to end (create, modify, rename, delete, conflicts, resume after kill,
  bandwidth, discovery, missing folder), a throughput and memory measurement, and a browser test of the
  web UI with keyboard, label and contrast checks.
- `examples/three-devices.sh`: three devices paired and syncing from the command line.
- `scripts/run-all-tests.sh` runs every test and writes `tests/last-run.txt`; `scripts/release.sh` and
  `scripts/check-release.sh` make the Windows zip and start the packaged binary.
