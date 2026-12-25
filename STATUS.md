# Ronin Mesh — status

Started 2026-12-25 by the wave-2 builder agent (Rust, network, security, product design).

## Plan

1. Research competitors and open-source implementations (`../../research/ronin-mesh.md`).
2. ARCHITECTURE.md: modules, wire protocol, pairing, sync algorithm.
3. Rust core: chunking (fastcdc), hashing (blake3), version vectors, conflict rules, token bucket,
   Noise sessions (snow), pairing (short code + short authentication string).
4. Daemon: index in SQLite (rusqlite), scanner and watcher (notify), peer connections, puller with
   chunk-level resume, discovery (loopback-tested), history, web UI on 127.0.0.1:47220, CLI.
5. Tests: unit, protocol (tampered and replayed packets), multi-node end to end with two and three
   devices, kill-and-resume, bandwidth; measurements of throughput and memory.
6. Screenshots, docs, open-source package, fresh-clone check, release zip in `../../builds/ronin-mesh/`.

## Next steps

- Research.

## Done

- Folder and git repository created.
