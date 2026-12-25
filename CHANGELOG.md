# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[semantic versioning](https://semver.org/).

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
