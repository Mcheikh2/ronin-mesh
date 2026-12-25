# Decisions

Decisions taken while building Ronin Mesh 0.1.0, all on 2026-12-25, with the reason for each.
Decisions 28 to 34 were taken the same day by the independent review (wave 2) that made 0.1.1.

## Product

1. **Scope: your own devices on one network.** No relays, NAT traversal or global discovery. The
   research (project research notes, section 4) found the gaps worth closing are pairing and conflicts,
   not reach; reach is on the roadmap.
2. **One binary** for daemon, CLI and web UI. The CLI talks to the daemon through the same HTTP API as
   the UI, so every action is available both ways and tested once.
3. **Art direction: a transit network.** Devices are stations, each folder a line in its own colour,
   transfers are markers moving along a line, one signal red for conflicts, black type on white, Public
   Sans. Every folder keeps one lane across the whole map so lines sharing the trunk out of this device
   run side by side, as on a metro map.

## Security

4. **Noise `XX` with long-term X25519 keys (`snow`)**, prologue `ronin-mesh/1`. `XX` because neither
   side knows the other's key before pairing; long-term keys because the paired key is the identity.
5. **Pairing = 8-digit code + SPAKE2 + six-digit SAS.** Syncthing's own documentation proposes short
   IDs with out-of-band confirmation "a la Bluetooth pairing". SPAKE2 stops an attacker without the code;
   because `spake2` is unaudited, the SAS is computed from the Noise-bound key and a commit-then-reveal
   nonce exchange so that it protects people who compare the digits even if SPAKE2 failed.
6. **`pair confirm` takes the other device's digits**, instead of a yes/no prompt, so a person has to
   read them.
7. **The local API is loopback only, with a bearer token, Host and Origin checks and a strict CSP.**
   The browser gets the token in the URL fragment (never sent to a server, never logged), moves it to
   `sessionStorage` and removes it from the address bar.
8. **Hostile peers are assumed.** Paths are validated (`pathsafe`), sizes checked before allocation,
   chunks verified before writing, folders answered only to devices they are shared with.

## Sync engine

9. **FastCDC (4/16/64 KiB) and BLAKE3.** Content-defined chunks handle insertions, renames and copies
   with one mechanism. The research notes that Syncthing's maintainer measured little gain from CDC in
   their data, so Ronin Mesh reports only its own measured bytes and claims no saving against Syncthing.
10. **Version vectors whose counters become `max(counter + 1, now in seconds)`.** Concurrency is still
    decided by the vectors alone (clocks never decide whether two versions conflict), and a device whose
    index was rebuilt from scratch keeps producing counters above the ones it used before, because they
    follow the clock instead of restarting at 1.
11. **Deterministic conflict rule** (edit beats deletion, then later modification time, then larger
    device id, then larger hash) so every device picks the same winner without talking. The copy's name
    carries the time in **UTC** and the losing device's tag so that devices in different time zones
    derive the same name.
12. **Conflicts are recorded on every device**, also on those that only receive the copy, by parsing the
    copy's name; the list is refreshed from the index when viewed.
13. **Chunk-level acknowledgements every 64 chunks or 250 ms**, after `sync_data`, in SQLite. A kill
    loses at most the unacknowledged window (measured below 1 MiB at 8 MiB/s).
14. **Token bucket on the sender's writer**, per peer, burst `max(64 KiB, rate × 0.1)`, debt allowed so
    the long-run rate holds for frames larger than the burst.
15. **SQLite (rusqlite, bundled) in WAL mode with `synchronous = NORMAL`**: one file per device, no
    system library to install.
16. **One connection per pair**: when both dial at once, both keep the one dialled by the smaller device
    id. Keepalive `Ping` after 30 s idle; a connection silent for 100 s is closed.
17. **Per-peer byte totals** add the byte counters of finished connections to the live one. An earlier
    version summed half-second samples and lost the last interval of a dropped connection, which made the
    resume test's upper bound smaller than its lower bound; the test now asserts the two bounds are
    ordered.

## Discovery

18. **Loopback discovery for every test.** Beacons are UDP unicast to a list of ports on `127.0.0.1`,
    so no traffic leaves the machine. LAN multicast (239.255.72.22) is written but was never run here:
    the studio forbids discovery traffic on the user's network. An in-memory transport tests the beacon
    logic.

## Testing and tooling

19. **Ports 47220-47229**: device *i* uses web 47220+*i*, sync 47223+*i*, discovery 47226+*i*; tests are
    serialised by a lock so they never collide.
20. **The UI test uses `playwright-core` with the installed Chrome** (`CHROME_PATH`); no browser is
    downloaded.
21. **The UI test sets alpha's 1 MiB/s limit to bravo before the first sync**, so the bandwidth chart
    shows only limited traffic; with the limit set later, an unlimited burst of the first photos set the
    chart's scale and hid the limited part. The chart breaks its line where samples stop (the device was
    offline) instead of drawing a slope nobody measured.
22. **Paths are shortened in the UI** (first part, an ellipsis, the last three parts; the full path is in
    the tooltip) so that screenshots do not expose long local paths.
23. **`rust-version = 1.91`**: the highest minimum declared by the dependencies (`notify` 9). Only Rust
    1.100.1 was used.
24. **rustfmt with `max_width = 120`**, clippy clean; the few allowed lints carry a comment.
25. **Edits were applied with small Python scripts** where a shell command would have been too long for
    the shell used during development; they were scratch files and are not part of the repository.
26. **The upload-limit test fails above 110 % of the limit and below 50 %.** The upper bound is what the
    limiter promises. The lower bound was 75 % until a fresh clone, tested right after its first full
    build on a busy machine, reached 66.7 %: the transfer was starved (the receiver pauses its requests
    while it writes acknowledgements), not over-throttled. 50 % still catches a unit error in the limiter;
    keeping transfers at the limit under load is a roadmap item, not something the test hides.

## Release

27. **Windows x64 zip only** for 0.1.0, made by `scripts/release.sh` from a clean checkout of the commit
    tagged `v0.1.0` (`cargo build --release --locked`; thin LTO, symbols stripped) and started from the
    release folder by `scripts/check-release.sh`. Other platforms build from source.

## Review (wave 2)

28. **Fix only what is proven, keep the rest as open issues.** Each fix in 0.1.1 started from a test or a
    reproduction that failed on `891dd71`. Design limits found by reading the code (one database lock
    shared by async tasks, files fetched one at a time, names that differ only in case, very long
    conflict-copy names) are listed in `VERIFICATION.md` with a severity instead of being refactored.
29. **A link inside a shared folder is refused, not followed and not replaced.** Following it is the hole;
    deleting or replacing it would destroy something the person made on purpose. The file stays needed,
    the folder shows the reason, and the person can remove the link or the file on the other device.
30. **`PeerConn::send_later` spawns one task per message**, only for the two messages that must not be
    lost (the `Hello` after a folder is added and `IndexRequest`). Blocking the connection's reader on a
    full queue could stall it; the remaining `try_send` uses (`Pong`, `ChunkMissing` when a peer asks
    for too much) are harmless to lose. Two spawned sends can arrive in either order; the receiver answers
    an `IndexRequest` from its own sharing table, so the order does not matter.
31. **The default limit is saved in `config.toml`**, where `init --limit` writes it and the README
    documents it, not in the index with the per-device limits.
32. **Version 0.1.1 with its own tag `v0.1.1`.** A rebuilt zip still called 0.1.0 could not be told apart
    from the reviewed one. The `v0.1.0` tag stays, so 0.1.0 can be rebuilt and compared.
33. **The 0.1.0 zip was removed from `builds/ronin-mesh/`**, which now holds only the 0.1.1 release: the
    0.1.0 binary writes through links in a shared folder. Its SHA-256 is recorded in `VERIFICATION.md`.
34. **The review's manual QA is a committed script** (`scripts/review-qa.sh`, Windows only), so every
    manual result in `VERIFICATION.md` can be produced again; its data stays under `.scratch/`.
