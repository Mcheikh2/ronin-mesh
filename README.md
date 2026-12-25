# Ronin Mesh

**Peer-to-peer folder sync between your own devices, drawn as a transit map.**

Ronin Mesh keeps folders in step across your computers without a cloud account or a server in the
middle. Devices pair with an eight-digit code and a six-digit check you compare on both screens, talk
over Noise-encrypted links, split files into content-defined chunks so an edit re-sends only what
changed, keep both versions when two devices edit the same file, resume interrupted transfers chunk by
chunk, respect an upload limit per device, and write every change into a history you can read.

It is one Rust binary that is the daemon, the command line and a local web UI.

![The network: devices are stations, each shared folder is a coloured line, markers move along a line while chunks travel](docs/screenshots/02-network-syncing.png)

> **Status: alpha (0.1.1).** Every feature below is exercised by automated tests, but only on one
> Windows 11 machine, with all devices on `127.0.0.1`. Syncing between two physical machines on a real
> network has not been tried. Not security-audited (see [SECURITY.md](SECURITY.md)); one independent
> review found and fixed a hole in 0.1.0 ([VERIFICATION.md](VERIFICATION.md)).

## Why

Syncthing is the reference for open-source folder sync, and it is excellent. Two complaints come back in
its forum year after year: conflicts are invisible ("the Syncthing UI doesn't signal any conflicts, it
says everything is Up to Date") and pairing means copying a 56-character device ID; Syncthing's own
documentation suggests "shorter device IDs with an out of band authentication, a la Bluetooth pairing"
as the fix. Ronin Mesh is a small, readable take on exactly those two points:

* **Pairing in one step**: a one-time code on the new device, then the same six digits on both screens.
* **Conflicts as a screen**: both versions are kept, every device lists the conflict, and you choose
  what stays (keep the current file, keep the copy, keep both).
* **Visible sync**: devices are stations, folders are lines, transfers move along them, and every change
  is a line in a timeline with the bytes transferred and the bytes reused from what was already there.

What it does **not** do that Syncthing does: NAT traversal and relays, global discovery, mobile apps,
file permissions and extended attributes, ignore patterns, interoperability with other sync tools, and
years of use in the field. Sources for the quotes and the comparison are in the project's research notes.

## Who it is for

People who want to sync folders between a few of their own computers on the same network and want to
see what happened, and Rust developers who want a small sync engine they can read in an afternoon.

## Screenshots

| | |
|---|---|
| ![Pairing: the six digits shown on this device while the other device shows its own](docs/screenshots/01-pairing-sas.png) | ![A conflict: the current version keeps the name, the other version is kept as a copy, three choices](docs/screenshots/03-conflict.png) |
| Pairing: compare the six digits on both devices | A conflict and the three ways to resolve it |
| ![History timeline: received, edited, conflict, connected events with bytes transferred](docs/screenshots/04-history.png) | ![Bandwidth: upload to bravo held at the 1 MiB/s limit, with a gap while bravo was offline](docs/screenshots/05-bandwidth-limit.png) |
| History: every change with the bytes it cost | Upload held at a 1 MiB/s limit |
| ![Bravo's page while it receives a 64 MiB file: progress, bytes transferred and reused](docs/screenshots/06-folder-receiving.png) | ![Terminal: three devices paired and syncing from the command line](docs/screenshots/07-three-devices-cli.png) |
| A transfer in progress on the receiving device | Three devices from the command line (`examples/three-devices.sh`) |

Every picture is a capture of the running program; [docs/screenshots/README.md](docs/screenshots/README.md)
gives the command that produced each one.

## Install

**Windows x64, prebuilt:** unzip `ronin-mesh-0.1.1-windows-x64.zip` anywhere; it contains
`ronin-mesh.exe` and the licence files. Check it against `SHA256SUMS.txt`. The binary is not signed, so
Windows SmartScreen may warn the first time.

**From source** (any platform with Rust; only Windows 11 has been tested):

```sh
git clone <this repository> ronin-mesh
cd ronin-mesh
cargo build --release          # the binary is target/release/ronin-mesh(.exe)
```

Requirements: Rust 1.91 or newer (the minimum its dependencies declare; built and tested with 1.100.1)
and a C compiler for the bundled SQLite (MSVC Build Tools on Windows, `cc` on Linux and macOS). No other
system library is needed.

**Making the Windows zip:** `bash scripts/release.sh <output-dir>` builds from a clean checkout and
writes the zip, `SHA256SUMS.txt` and `BUILD.txt` (commit, date, command, compiler).
`bash scripts/check-release.sh <output-dir>` then starts the packaged binary: one device with its web UI
and API, then `examples/three-devices.sh`.

## Run

```sh
ronin-mesh init --name laptop      # creates the device home: key, config, API token, empty index
ronin-mesh daemon                  # runs in the foreground; stop with Ctrl+C or `ronin-mesh stop`
ronin-mesh ui-url                  # prints http://127.0.0.1:47220/#token=... ; open it in a browser
```

Pair a second device. On the first one:

```sh
ronin-mesh pair invite             # shows an 8-digit code, then waits
```

On the second one (its own `init` and `daemon` first):

```sh
ronin-mesh pair join 1234-5678 --addr 192.168.1.20:47223   # the first device's sync address
ronin-mesh pair join 1234-5678 --device QPSN3A-CROEGR-...   # or its id, when discovery shows it
```

Both devices then show six digits. Each person types the digits shown on the *other* device; pairing
completes only if both match and both accept. The web UI does the same with buttons (Invite a device,
Join a device).

Share a folder on each device under the same id:

```sh
ronin-mesh add-folder ~/Documents/notes --id notes
ronin-mesh add-folder ~/Photos --id photos --peer <device id>   # only with that device
```

Without `--peer`, a folder is shared with every paired device, including devices you pair later.

Everyday commands: `status`, `history [--folder notes]`, `conflicts [--all]`,
`resolve <id> keep-current|keep-copy|keep-both`, `limit 2MiB [--peer <id>]`, `rescan`, `stop`.
Every command takes `--home <dir>` to pick a device home (several devices can run on one machine).

A complete scripted run of three devices on one machine is in
[examples/three-devices.sh](examples/three-devices.sh).

## Configure

`ronin-mesh init` writes `<home>/config.toml`. The device home is `--home`, else `RONIN_MESH_HOME`, else
`%LOCALAPPDATA%\RoninMesh` on Windows or `$XDG_DATA_HOME/RoninMesh` / `~/.local/share/RoninMesh`.

```toml
name = "laptop"
listen = "127.0.0.1:47223"     # sync listener (TCP). Loopback by default: set a LAN address to sync with other machines
ui = "127.0.0.1:47220"         # web UI and API; only loopback addresses are accepted

[discovery]
mode = "loopback"              # loopback (127.0.0.1 only) | lan (UDP multicast, untested) | off
port = 47226                   # this device's beacon port
ports = [47226, 47227, 47228]  # loopback mode: beacon ports of the devices on this machine
interval_secs = 2

[limits]
upload_bytes_per_sec = 0       # default upload limit per device; 0 = unlimited
```

The same settings are `init` options (`--listen`, `--ui`, `--discovery`, `--discovery-port`,
`--discovery-ports`, `--limit`). Logging: `RONIN_MESH_LOG=debug ronin-mesh daemon`.

**Two machines:** give each device a `listen` address on the network (for example `0.0.0.0:47223`, which
makes the operating system's firewall ask for permission) and pair with `--addr`. With
`discovery.mode = "lan"` devices announce themselves by UDP multicast. **Neither has been tested**: every
test in this repository runs all devices on `127.0.0.1`.

## How it works

* **Identity and encryption**: each device has an X25519 key; connections are
  `Noise_XX_25519_ChaChaPoly_BLAKE2s` (snow); only paired keys are accepted.
* **Pairing**: SPAKE2 on the code inside the Noise channel, key confirmation bound to the handshake,
  commit-then-reveal nonces, six-digit short authentication string.
* **Chunks and hashes**: FastCDC (4/16/64 KiB) and BLAKE3; a changed file re-sends only new chunks, and
  chunks already in the folder are reused for renames and copies.
* **Versions**: version vectors per file, tombstones for deletions, a deterministic rule for which
  version keeps the name in a conflict, the other kept as `name.sync-conflict-YYYYMMDD-HHMMSS-DEVICE.ext`.
* **Resumption**: verified chunks are written into a partial file and acknowledged in SQLite; after a
  crash only unacknowledged chunks are fetched again.
* **Bandwidth**: a token bucket per device on the sending side.
* **Discovery**: unauthenticated beacons used only as address hints.

Details, wire format and file layout: [ARCHITECTURE.md](ARCHITECTURE.md). Threat model and the test
behind each security boundary: [SECURITY.md](SECURITY.md).

## Measured

On one Windows 11 machine over loopback, on 2026-12-25 (method and the full tables in
[docs/MEASUREMENTS.md](docs/MEASUREMENTS.md); the raw output is in `tests/last-run.txt`):

| What | Result |
|---|---|
| 100 bytes inserted into a 4 MiB file | 35,837 bytes transferred, 4,158,567 reused |
| A renamed file | 0 bytes of content transferred (a rename that only changed the case re-sent the file in the review's test) |
| Receiver killed a third of the way through 48 MiB | 16,598,503 bytes kept from the partial file; 0.66 to 0.88 MB sent twice (0.40 to 0.70 MB in earlier runs) |
| Sender killed a third of the way through 48 MiB | all 17,234,378 bytes the receiver had were kept; done 8.0 s after the kill, mostly retry waits |
| 12 MiB with a 2 MiB/s upload limit | 100.7 % of the limit (one run on a busy machine: 66.7 %) |
| One 256 MiB file (release build) | 127.0 MiB/s in the latest run; 111.0 to 169.0 MiB/s in four earlier runs |
| 1,000 files of 4 KiB plus the 256 MiB file | 16.6 MiB/s overall (16.0 to 29.1 earlier): small files are slow |
| Peak memory while syncing them | 19.3 MiB sender, 22.4 MiB receiver |

These are loopback numbers with both devices on one machine that other jobs were using at the same
time; nothing was measured over a real network.

## Tests

```sh
cargo test                                             # unit, protocol, API and peer boundaries, multi-device end to end
cargo test --release --test e2e -- --include-ignored   # adds the throughput, memory and startup measurement
node tests/ui/ui_e2e.mjs --bin target/release/ronin-mesh.exe   # the web UI in Chrome (needs playwright-core and Chrome)
```

The last full run is in [tests/last-run.txt](tests/last-run.txt); accessibility checks are described in
[docs/ACCESSIBILITY.md](docs/ACCESSIBILITY.md).

## Limitations

* Tested on Windows 11 only, all devices on one machine over loopback. Linux and macOS builds were not
  tried; LAN multicast discovery and syncing between physical machines were never run.
* No NAT traversal, relays or global discovery: devices must reach each other directly.
* Empty directories, file permissions, extended attributes and symbolic links are not synced. There are
  no ignore patterns. A symbolic link or junction inside a shared folder is never written through: a
  file that would land behind one is refused, and the folder shows the reason.
* Files are fetched one at a time, so thousands of small files sync much slower than one large file
  (see the measurements).
* A rename is seen as a new file plus a deletion (the content is reused, not re-sent), except a rename
  that only changes upper and lower case on Windows, which re-sent the content in the review's test.
* The device key and API token are plain files in the device home, protected only by its file
  permissions.
* The pairing crate (`spake2`) has never been audited; see SECURITY.md for why pairing still holds when
  people compare the digits.

## Contributing

Issues and pull requests are welcome; see [CONTRIBUTING.md](CONTRIBUTING.md) and the
[code of conduct](CODE_OF_CONDUCT.md). Plans are in [ROADMAP.md](ROADMAP.md), changes in
[CHANGELOG.md](CHANGELOG.md).

## Licence

Apache-2.0 ([LICENSE](LICENSE)). Third-party components and their licences:
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) and [THIRD_PARTY_LICENSES.txt](THIRD_PARTY_LICENSES.txt).
The bundled font is Public Sans (SIL Open Font License 1.1).
