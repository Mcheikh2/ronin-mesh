# Architecture

Ronin Mesh is one Rust binary, `ronin-mesh`, that is at once the daemon, the CLI and the web UI server.
Everything below is implemented in the `ronin_mesh` library crate (`src/`); `src/main.rs` is the CLI.

```mermaid
flowchart LR
  subgraph Device A
    W[watcher<br/>notify] --> S[scanner<br/>fastcdc + blake3]
    S --> DB[(SQLite index<br/>files, chunks, history,<br/>conflicts, transfers)]
    P[puller<br/>needs, conflicts,<br/>resume] --> DB
    API[HTTP API + web UI<br/>127.0.0.1:47220] --> DB
    C[connection<br/>Noise XX] <--> P
  end
  C <-- "TCP, Noise_XX_25519_ChaChaPoly_BLAKE2s<br/>token bucket per peer" --> C2[connection on device B]
  D[discovery beacons<br/>UDP] -. address hints .-> C
```

## Modules

| Module | Responsibility |
|---|---|
| `ids` | Device identity: the long-term X25519 key pair, `DeviceId` (base32 of 16 bytes of BLAKE3 of the public key) and `ShortId` (first 8 bytes, used in version vectors). |
| `vv` | Version vectors: increment, merge, compare (equal, newer, older, concurrent). |
| `chunker` | Content-defined chunking with FastCDC (min 4 KiB, average 16 KiB, max 64 KiB) and BLAKE3 per chunk and per file, streaming. |
| `pathsafe` | The path boundary: every path a peer sends is validated and mapped below the folder root, or refused. |
| `conflict` | Pure conflict rules: who wins, the deterministic conflict-copy name. |
| `bucket` | Token bucket (pure core with explicit time, async wrapper). |
| `proto` | Wire messages (serde + postcard) and size limits. |
| `noise` | Noise sessions over any async stream: handshake, length-prefixed frames, fragmentation of large messages. |
| `pairing` | Pairing protocol: SPAKE2 on the short code, key confirmation bound to the Noise handshake hash, commit-then-reveal nonces, short authentication string. |
| `discovery` | Beacon format, beacon table, UDP transports (loopback unicast, tested; LAN multicast, untested here), an injectable transport. |
| `db` | rusqlite schema and every query. |
| `scan` | Folder scan: new, changed and deleted files become new versions. |
| `node` | The daemon: listener, dialer, connections, index exchange, puller, watcher, history, pairing sessions. |
| `api` | axum HTTP API and the embedded web UI, with token, Host and Origin checks. |

## Identity and trust

Each device creates an X25519 static key pair at `init` (`snow` key generation) and keeps it in
`<home>/identity.key`. A device is trusted only after pairing, which stores the peer's static public key.
Every connection is a Noise `XX` handshake (`Noise_XX_25519_ChaChaPoly_BLAKE2s`, prologue `ronin-mesh/1`);
after it, the responder and the initiator look the other's static key up in the paired-devices table and
close the connection if it is unknown, unless the first message is a pairing request and an invitation is
open.

## Pairing (short code + short authentication string)

1. The inviting device opens an invitation: an 8-digit code (uniform random), valid 10 minutes, at most
   5 attempts. The joining device connects to the inviter's address (typed, stored or discovered) and runs
   the normal Noise `XX` handshake; both now know each other's static keys and the handshake hash `h`.
2. Inside the encrypted channel they run **SPAKE2** (`spake2` crate, Ed25519 group) with the code as the
   password and the two static public keys as identities. Each side sends a key confirmation
   `BLAKE3-keyed(K', role)` where `K' = BLAKE3-derive("ronin-mesh v1 pairing key", K ‖ h)`. A man in the
   middle has two Noise sessions with two different `h`, so even a relayed SPAKE2 exchange fails the
   confirmation; without the code he gets one online guess per attempt.
3. **Commit, then reveal.** The inviter sends `commit = BLAKE3-derive("ronin-mesh v1 pairing commitment", nI)`
   with its SPAKE2 message; the joiner answers with its nonce `nJ`; only then does the inviter reveal `nI`.
4. Both devices show `SAS = 6 digits of BLAKE3-derive("ronin-mesh v1 sas", K' ‖ nI ‖ nJ)`. The users compare
   and confirm on both devices; pairing completes only if both accept. Because each side's last random
   input is fixed before it sees the other's, an attacker who knows the code still cannot grind a matching
   SAS (success 10⁻⁶ per attempt). The SAS does not depend on SPAKE2 being sound, and SPAKE2 protects users
   who confirm without looking.

No cryptographic primitive is written here: Noise is `snow`, the PAKE is `spake2`, hashing, key derivation,
MACs and commitments are `blake3`, randomness is `getrandom`, comparisons of secrets use `subtle`.

## Wire format

TCP. Handshake messages and transport frames are `u16` big-endian length + Noise message (≤ 65,535 bytes).
An application message is postcard-encoded, prefixed with its `u32` length and split over as many transport
frames as needed (≤ 65,519 plaintext bytes each); a message larger than 4 MiB is refused before allocation.
Noise transport nonces are counters kept by the sender and the receiver, so a replayed, reordered, dropped
or altered frame fails authentication and closes the connection.

Messages after `Hello`: `IndexRequest {folder, since}`, `IndexUpdate {folder, index_id, max_sequence,
entries}`, `ChunkRequest {id, folder, hash, len}`, `ChunkData {id, data}`, `ChunkMissing {id}`, `Ping`,
`Pong`.

## Index, versions and incremental sync

* Each file record holds: path, version vector, deleted flag (tombstone), size, BLAKE3 of the content, the
  chunk list (hash, length), modification time and modifying device, plus a local sequence number.
* The scanner compares size and modification time with the index; a changed file is re-chunked, and if its
  hash differs it gets a new version (`vv[me] += 1`) and the next local sequence number. Missing files
  become tombstones. New and changed files get lower sequence numbers than the deletions of the same scan,
  so a receiver handles a rename as "create, reusing local chunks", then "delete".
* Peers exchange index entries incrementally: each side remembers the highest sequence it has from each
  peer and folder (`IndexRequest since`), and an `index_id` resets that watermark if a peer rebuilt its
  index. Entries received are stored per peer (`remote_files`), so needs survive restarts.
* The puller compares each remote entry with the local one: older or equal is ignored, newer is applied,
  concurrent is a conflict. To apply a file, every chunk already present in the same folder (any file) is
  copied locally; only the others are requested from peers that announced the same content hash.
  Chunks are verified with BLAKE3 before they are written, and the whole file is verified before it is
  renamed into place.

## Conflicts

Concurrent versions with identical content (or two deletions) merge without a conflict. Otherwise a
deterministic rule picks the version that keeps the original name — an edit beats a deletion, then the
later modification time, then the larger device id — so every device makes the same choice. The other
version is kept as `name.sync-conflict-YYYYMMDD-HHMMSS-DEVICE.ext` (time and device of that version), which
syncs like any file; identical copies created on several devices merge. The record keeps the merged
version vector so the conflict is not raised again. Conflicts are listed in the API and UI with three
choices: keep the current file, keep the conflict copy (it replaces the current file as a new version) or
keep both. Each choice is a history line.

## Resumption

A download writes verified chunks into `<folder>/.rmesh-tmp/<target hash>.part` at their offsets. Every
64 chunks or 250 ms the file is flushed to disk (`sync_data`) and the completed chunk indexes are committed
to SQLite (`transfer_chunks`): that commit is the chunk-level acknowledgement. After a crash or kill, the
puller re-hashes every acknowledged chunk in the part file and requests only the rest.

## Bandwidth

Each peer connection's writer takes tokens from a token bucket before writing a frame (rate per peer or
the global default; 0 means unlimited; the burst is 64 KiB or 100 ms of rate, whichever is larger).
Limits change live from the API or CLI. The achieved rate per peer is measured over one-second windows.

## Discovery

Beacons (magic, protocol, device id, name, sync port, pairing-open flag) are unauthenticated hints: an
address learned from a beacon is only used to dial, and the Noise handshake decides who answered. Modes:
`loopback` (UDP unicast to a list of ports on 127.0.0.1, used by every test here), `lan` (UDP multicast,
written but never run on this machine) and `off`.

## Local API and UI

axum on `127.0.0.1:47220` by default. `/api/*` needs `Authorization: Bearer <token>` (random, in
`<home>/api.token`); the browser receives the token in the URL fragment printed by `ronin-mesh ui-url`.
Requests whose `Host` is not the loopback address and port are refused (DNS rebinding), and so are
state-changing requests whose `Origin` is another site. The UI is static HTML, CSS and JavaScript embedded in
the binary, polling `/api/state`.
