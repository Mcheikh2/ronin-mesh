# Architecture

Ronin Mesh is one Rust binary, `ronin-mesh`, that is at once the daemon, the CLI and the web UI server.
Everything below is implemented in the `ronin_mesh` library crate (`src/`); `src/main.rs` is the CLI,
which talks to the running daemon through its local HTTP API.

```mermaid
flowchart LR
  subgraph Device A
    W[watcher<br/>notify] --> S[scanner<br/>fastcdc + blake3]
    S --> DB[(SQLite index<br/>files, chunks, history,<br/>conflicts, transfers)]
    P[puller<br/>needs, conflicts,<br/>resume] --> DB
    API[HTTP API + web UI<br/>127.0.0.1:47220] --> DB
    CLI[CLI] --> API
    C[connection<br/>Noise XX] <--> P
  end
  C <-- "TCP, Noise_XX_25519_ChaChaPoly_BLAKE2s<br/>token bucket per peer" --> C2[connection on device B]
  D[discovery beacons<br/>UDP] -. address hints .-> C
```

## Modules

| Module | Responsibility |
|---|---|
| `ids` | Device identity: the long-term X25519 key pair; `DeviceId` = base32 of the first 15 bytes of `BLAKE3-derive("ronin-mesh v1 device id", public key)` (24 characters, shown in groups of six); `ShortId` = the first 8 bytes of the same hash, used in version vectors and conflict-copy names. |
| `vv` | Version vectors: increment, merge, compare (equal, newer, older, concurrent). |
| `chunker` | Content-defined chunking with FastCDC (v2020; min 4 KiB, average 16 KiB, max 64 KiB) and BLAKE3 per chunk and per file, streaming. |
| `pathsafe` | The path boundary: every path a peer sends is validated and mapped below the folder root, or refused; `check_no_links` refuses a path that passes through a symbolic link or junction below the root. |
| `conflict` | Pure conflict rules: who keeps the name, the deterministic conflict-copy name, and parsing a copy's name back into the original path and device tag. |
| `bucket` | Token bucket (pure core with explicit time, async wrapper). |
| `proto` | Wire messages (serde + postcard) and size limits. |
| `noise` | Noise sessions over any async stream: handshake, length-prefixed frames, fragmentation of large messages. |
| `pairing` | Pairing protocol: SPAKE2 on the short code, key confirmation bound to the Noise handshake hash, commit-then-reveal nonces, short authentication string. |
| `discovery` | Beacon format, beacon table, UDP transports (loopback unicast, tested; LAN multicast, untested here), an in-memory transport for tests. |
| `config` | The device home and its `config.toml`: addresses, discovery mode and ports, default upload limit. Refuses non-loopback UI addresses. |
| `db` | rusqlite schema and every query (WAL journal, `synchronous = NORMAL`). |
| `scan` | Folder scan: new, changed and deleted files become new versions. |
| `sync` | The puller: needs, downloads with chunk reuse and resume, conflicts and their resolution, the conflict list. |
| `node` | The daemon: listener, dialer, connections, keepalive, index exchange, watcher and scan loops, rate sampler, discovery, pairing sessions, history. |
| `api` | axum HTTP API and the embedded web UI, with token, Host and Origin checks. |
| `client` | The CLI's HTTP client (ureq) for the local API. |
| `util` | Time and byte formatting, small helpers. |

## Identity and trust

Each device creates an X25519 static key pair at `init` (`snow` key generation) and keeps it in
`<home>/identity.key`. A device is trusted only after pairing, which stores the peer's static public key.
Every connection is a Noise `XX` handshake (`Noise_XX_25519_ChaChaPoly_BLAKE2s`, prologue `ronin-mesh/1`);
after it, the responder and the initiator look the other's static key up in the paired-devices table and
close the connection if it is unknown, unless the first message is a pairing request and an invitation is
open. At most 16 handshakes run at once, and a handshake has 10 seconds to finish.

## Pairing (short code + short authentication string)

1. The inviting device opens an invitation: an 8-digit code (uniform random), valid 10 minutes, at most
   5 attempts. The joining device connects to the inviter's address (typed, stored or discovered) and runs
   the normal Noise `XX` handshake; both now know each other's static keys and the handshake hash `h`.
2. Inside the encrypted channel they run **SPAKE2** (`spake2` crate, Ed25519 group) with the code as the
   password and the two static public keys as identities. Each side sends a key confirmation
   `BLAKE3-keyed(K', role)` where `K' = BLAKE3-derive("ronin-mesh v1 pairing key", len ‖ K ‖ h)`. A man in
   the middle has two Noise sessions with two different `h`, so even a relayed SPAKE2 exchange fails the
   confirmation; without the code he gets one online guess per attempt.
3. **Commit, then reveal.** The inviter sends `commit = BLAKE3-derive("ronin-mesh v1 pairing commitment", nI)`
   with its SPAKE2 message; the joiner answers with its nonce `nJ`; only then does the inviter reveal `nI`.
4. Both devices show `SAS = 6 digits of BLAKE3-derive("ronin-mesh v1 sas", K' ‖ nI ‖ nJ)`. The users compare
   and confirm on both devices; pairing completes only if both accept. Because each side's last random
   input is fixed before it sees the other's, an attacker who knows the code still cannot grind a matching
   SAS (success 10⁻⁶ per attempt). The SAS does not depend on SPAKE2 being sound, and SPAKE2 protects users
   who confirm without looking.

The CLI's `pair confirm <digits>` asks for the digits the *other* device shows and accepts only if they
equal the local ones, so a person types what they read instead of pressing "yes".

No cryptographic primitive is written here: Noise is `snow`, the PAKE is `spake2`, hashing, key derivation,
MACs and commitments are `blake3`, randomness is `getrandom`, comparisons of secrets use `subtle`.

## Connections

* One connection per pair of devices. If both dial at once, both keep the connection dialled by the
  smaller device id and drop the other.
* Paired devices that are not connected are redialled about every 0.7 s at their latest beacon address or
  stored address, with a per-device backoff from 0.5 s doubling up to 30 s.
* A connection's writer sends `Ping` after 30 seconds without traffic; the reader closes a connection that
  has been silent for 100 seconds, so a peer that vanished without closing TCP is noticed.

## Wire format

TCP. Handshake messages and transport frames are `u16` big-endian length + Noise message (≤ 65,535 bytes).
An application message is postcard-encoded, prefixed with its `u32` length and split over as many transport
frames as needed (≤ 65,519 plaintext bytes each); a message larger than 4 MiB is refused before allocation.
Noise transport nonces are counters kept by the sender and the receiver, so a replayed, reordered, dropped
or altered frame fails authentication and closes the connection.

Messages after `Hello` (device name and the folders offered to this peer): `IndexRequest {folder, since}`,
`IndexUpdate {folder, index_id, max_sequence, entries}`, `ChunkRequest {id, folder, hash, len}`,
`ChunkData {id, data}`, `ChunkMissing {id}`, `Ping`, `Pong`. A device answers index and chunk requests only
for folders it shares with that peer.

## Index, versions and incremental sync

* Each file record holds: path, version vector, deleted flag (tombstone), size, BLAKE3 of the content, the
  chunk list (hash, length), modification time and modifying device, plus a local sequence number.
* The watcher (`notify`) asks for a scan after file events (settling for 300 ms), and every folder is also
  scanned every 30 seconds. The scanner compares size and modification time with the index; a changed file
  is re-chunked, and if its hash differs it gets a new version and the next local sequence number. Missing
  files become tombstones. New and changed files get lower sequence numbers than the deletions of the same
  scan, so a receiver handles a rename as "create, reusing local chunks", then "delete". A folder whose root
  is missing or unreadable is reported as an error and never turned into deletions.
* Peers exchange index entries incrementally: each side remembers the highest sequence it has from each
  peer and folder (`IndexRequest since`), and an `index_id` resets that watermark if a peer rebuilt its
  index. Entries received are stored per peer (`remote_files`), so needs survive restarts.
* The puller compares each remote entry with the local one: older or equal is ignored, newer is applied,
  concurrent is a conflict. To apply a file, every chunk already present in the same folder (any file) is
  copied locally; only the others are requested from peers that announced the same content. Chunks are
  verified with BLAKE3 before they are written, and the whole file is verified before it is renamed into
  place with the original modification time. Up to 16 chunk requests are in flight per file; files are
  fetched one after another. Before anything is written, renamed or deleted, the path is checked for
  links (`sync::local_path`): a symbolic link or junction anywhere below the folder root stops the change,
  so a file a peer names is not written through a link to somewhere outside the folder (a link that a
  local program creates between the check and the write is not caught).
* Devices relay: a file that reaches bravo from alpha is offered by bravo to charlie like any of its own
  files, so devices that never paired with each other still converge through a common peer.

## Conflicts

Concurrent versions with identical content (or two deletions) merge without a conflict. Otherwise a
deterministic rule picks the version that keeps the original name — an edit beats a deletion, then the
later modification time, then the larger device id, then the larger content hash — so every device makes
the same choice. The other version is kept as `name.sync-conflict-YYYYMMDD-HHMMSS-DEVICE.ext` (modification
time of that version in UTC, and the 7-character tag of the device that made it; UTC so that every device
derives the same name), which syncs like any file; identical copies created on several devices merge.

The device that detects the conflict records it; every other device records it when the copy arrives (the
copy's name says which file and device it belongs to), so the conflict is listed everywhere. Conflicts are
listed in the API, CLI and UI with three choices: keep the current file, keep the conflict copy (it
replaces the current file as a new version) or keep both. The decision syncs as ordinary file changes, so
it closes the conflict on the other devices too. Each step is a history line.

## Resumption

A download writes verified chunks into `<folder>/.rmesh-tmp/<target hash>.part` at their offsets. Every
64 chunks or 250 ms the file is flushed to disk (`sync_data`) and the completed chunk indexes are committed
to SQLite (`transfer_chunks`): that commit is the chunk-level acknowledgement. After a crash or kill, the
puller re-hashes every acknowledged chunk in the part file and requests only the rest.

## Bandwidth

Each peer connection's writer takes tokens from a token bucket before writing a frame (rate per peer or
the global default; 0 means unlimited; the burst is 64 KiB or 100 ms of the rate, whichever is larger; a
frame larger than the tokens available puts the bucket in debt and the writer sleeps it off, so the
long-run rate holds). Limits change live from the API, CLI or UI. A sampler records the bytes sent and
received per peer every half second and keeps the last two minutes for the charts.

## Discovery

Beacons (magic, protocol, device id, name, sync port, pairing-open flag; every 2 seconds) are
unauthenticated hints: an address learned from a beacon is only used to dial, and the Noise handshake
decides who answered. Modes: `loopback` (UDP unicast to a list of ports on 127.0.0.1, used by every test
here), `lan` (UDP multicast to 239.255.72.22, written but never run on this machine) and `off`.

## Local API and UI

axum on `127.0.0.1:47220` by default; the configuration refuses any address that is not loopback.
`/api/*` needs `Authorization: Bearer <token>` (random, in `<home>/api.token`, compared in constant time);
the browser receives the token in the URL fragment printed by `ronin-mesh ui-url`, keeps it in
`sessionStorage` and removes it from the address bar. Requests whose `Host` is not the loopback address and
port are refused (DNS rebinding), and so are state-changing requests whose `Origin` is another site. Every
response carries a strict Content-Security-Policy (`default-src 'none'`; scripts, styles and fonts only
from the page itself), `X-Frame-Options: DENY`, `nosniff`, `no-referrer` and `no-store`.

The UI is static HTML, CSS and JavaScript embedded in the binary (no framework, no build step). It polls
`/api/state` every second and the history and conflicts every two seconds, and builds every element with
DOM calls and `textContent`, never from HTML strings, so names and paths from other devices cannot inject
markup.

## Files on disk

```
<home>/                default: %LOCALAPPDATA%\RoninMesh, $XDG_DATA_HOME/RoninMesh or ~/.local/share/RoninMesh
  config.toml          addresses, discovery, default upload limit
  identity.key         X25519 private key (protect this directory)
  api.token            bearer token of the local API
  mesh.db              SQLite: peers, folders, folder_peers, files, chunks, remote_files,
                       peer_index_state, transfers, transfer_chunks, history, conflicts
<folder>/
  .rmesh-tmp/          partial downloads, never synced
```

Only one daemon runs per home: a second one fails to bind the same sync address.
