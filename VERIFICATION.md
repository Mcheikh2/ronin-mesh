# Verification of Ronin Mesh (S08)

**Verdict: verified with issues.** The builder's claims reproduce: a fresh clone builds, its full test
run passes with the claimed 104 tests, the seven screenshots are real captures, and the 0.1.0 zip matches
its checksums. The review also found a real defect in 0.1.0: a file could be written outside a shared
folder through a symbolic link or junction inside it, and the same file was then deleted on every device,
the one that created it included. That and four smaller defects are fixed in 0.1.1; each was first shown
on 0.1.0 by a new test that failed there, by the shipped 0.1.0 binary, or both. The issues still open are
listed at the end with a severity; none of them is critical.

| | |
|---|---|
| Reviewed | `891dd71` (tag `v0.1.0`, the builder's last commit) and the release `builds/ronin-mesh/ronin-mesh-0.1.0-windows-x64.zip` |
| Result | 0.1.1: commits `63c8acf` to `e10da21` (tag `v0.1.1`); release `builds/ronin-mesh/ronin-mesh-0.1.1-windows-x64.zip` built from `e10da21` |
| Reviewer | verify agent, wave 2 (an AI agent of the RONIN Labs studio that did not build the project), in the roles of defensive security reviewer, network reviewer and software QA engineer |
| Date | 2026-12-25 |

This review is not a professional security audit.

## Environment

* Windows 11 Pro 10.0.26300, AMD Ryzen 9 7900X (12 cores), 63.2 GB RAM, Git Bash (MINGW64 3.4.10).
* rustc and cargo 1.100.1, node v24.21.0, Google Chrome 159.0.8154.113 driven headless by
  playwright-core 1.66.1 (from the studio's `tools/`), Git 2.46.2, Python 3.13.7 (used by the release
  script to write the zip).
* A shared machine: other projects were building and testing at the same time. The studio's memory
  check (`tools/mem-guard.sh 3`) reported 19.6 to 21.1 GB free before every build or test run.
* Every server and socket on `127.0.0.1`, ports 47220 to 47228 only. No discovery traffic on the real
  network, no other host contacted.

## 1. A newcomer's run of 0.1.0

In a git-ignored scratch folder inside the project (deleted at the end):

| Command | Result |
|---|---|
| `git clone <this repository> .scratch/rv/mesh` | HEAD `891dd71`, tag `v0.1.0` |
| `cargo build --release` | exit 0 in 80 s (first build of the clone) |
| `cargo test` | exit 0 in 200 s: 43 unit, 7 API boundary, 8 end-to-end (1 more ignored: the release measurement), 4 peer boundary, 17 protocol = **79 passed, 0 failed** |
| `bash scripts/run-all-tests.sh` | exit 0 in 148 s; log header `commit: 891dd71`, clean: 80 Rust tests (the 79 and the release measurement) and **24 of 24** web UI checks = **104 passed, 0 failed**, as claimed |
| `sha256sum` of the 0.1.0 zip | `d047a305a87fd4bbf747cd2260af34ca2eced0fa77030f7a4756fb469e43baed`, the value in its `SHA256SUMS.txt` |
| unzip it, `sha256sum ronin-mesh.exe`, `ronin-mesh.exe --version` | five files with the sizes in `BUILD.txt`; `d1a248e8b1250e82a949eca7087e3ac18e800e2e611ee2c6dfa2f058624a4e11`, the value in `BUILD.txt`; `ronin-mesh 0.1.0` |

The measurements of that run are in `docs/MEASUREMENTS.md` (column "clone of `891dd71`"); they agree
with the builder's within the run-to-run spread of a shared machine (for example 100.9 % of a 2 MiB/s
limit, 35,837 bytes sent for a 100-byte insertion, 120.5 MiB/s for one 256 MiB file).

## 2. Defects found, and how each was proven

| # | Defect in 0.1.0 | Severity | How it was shown | Fix (commit) |
|---|---|---|---|---|
| 1 | **Writes through a link, then deletion everywhere.** If a shared folder contains a junction or symbolic link (`link -> somewhere else`), a file a paired device names `link/x` is written through it, outside the folder. The device's next scan skips links, sees `link/x` as deleted and syncs that deletion, so the file also disappears from the device that created it. A malicious paired device can place files wherever such a link points; two honest devices lose a file when one has a junction where the other has a real directory of the same name. | high | New test `peer_boundaries::a_link_inside_the_folder_does_not_lead_writes_outside`, run on the clone of `891dd71`: **failed** with "a paired device wrote outside the shared folder through a link (1 chunk requests)"; the junction's target held `planted.txt` ("planted through a link"). `scripts/review-qa.sh` with the shipped 0.1.0 binary: the junction's target held `planted.txt`, bravo reported the folder "in sync", bravo's history shows `remote-create notes/link/planted.txt` then `local-delete` one second later, and alpha's shows `remote-delete notes/link/planted.txt ... deleted on bravo`; alpha's own `link/planted.txt` was gone. | Every path is checked with `pathsafe::check_no_links` before anything is written, renamed or deleted (downloads, both conflict-copy paths, conflict resolution). The file stays needed and the folder shows "a symbolic link or junction is in the path; nothing is written through it" (`63c8acf`) |
| 2 | **A folder added during a busy limited transfer never asked for the peer's index.** The `Hello` and `IndexRequest` went through `try_send`, which drops the message when the connection's queue is full, as it stays while a rate-limited link carries chunks. The folder stayed unsynced with that peer until the connection was replaced. | medium | New test `peer_boundaries::a_folder_added_while_a_limited_link_is_busy_still_asks_for_the_index` on the clone of `891dd71`: **failed** with "the node never asked mallory for the index of the folder it added" (both new tests together: 46.5 s) | Those two messages are queued by a spawned task (`PeerConn::send_later`) (`63c8acf`) |
| 3 | **The default upload limit was lost at restart.** `ronin-mesh limit 3MiB` (and the UI's default limit) changed only memory; per-device limits survived because they live in the index. | low | `scripts/review-qa.sh` step 10 with the shipped 0.1.0 binary: after a restart `"default_limit_bps": 0` and `upload_bytes_per_sec = 0` | Saved in `config.toml` (`adc8683`); asserted in the new test `e2e::a_transfer_resumes_after_the_sender_is_killed` |
| 4 | **C1 control characters were allowed in file names** (U+0080 to U+009F; U+009B is an 8-bit CSI to some terminals), while names are printed by `history` and `status`. | low | Found by reading `pathsafe::validate` (it refused only below U+0020 and U+007F). The two new unit cases, added to the clone of `891dd71`: `cargo test --lib -- pathsafe::tests::refuses_escapes_and_reserved_names` **failed**: `validate("csi\u{9b}31m.txt")` returned `Ok(())` | `char::is_control` (`63c8acf`) |
| 5 | **A version counter at `u64::MAX` overflowed** in `VersionVector::increment` (`*c + 1`): a panic in a debug build, a wrap to a small, older-looking value in a release build. A peer can send any counter. | low | Found by reading `vv.rs`. The new unit case on the clone of `891dd71`: `vv::tests::increment_uses_wall_clock_floor` **failed** with "attempt to add with overflow" (debug build; the release-build wrap was not run) | `saturating_add` (`63c8acf`) |

A coverage gap was also closed: only the *receiver* was ever killed mid-transfer. The new test
`e2e::a_transfer_resumes_after_the_sender_is_killed` kills the sender a third of the way through 48 MiB;
the receiver kept all 17,234,378 bytes it had and nothing half-written appeared in its folder. 0.1.0
already behaved correctly here; the test is new, the behaviour is not.

## 3. Tests of 0.1.1

| Command | Result |
|---|---|
| `cargo fmt --check` | no changes needed |
| `cargo clippy --all-targets -- -D warnings` | exit 0, no warnings |
| `bash scripts/run-all-tests.sh` at `1dfa6ea`, clean tree | exit 0 in 218 s. Debug `cargo test`: 43 unit, 7 API boundary, 9 end-to-end (1 ignored), 6 peer boundary, 17 protocol = **82 passed, 0 failed**; release build; release measurement **1 passed**; web UI **24 of 24**. **107 passed, 0 failed.** Log: `tests/last-run.txt` |
| `git diff --stat 1dfa6ea e10da21 -- src ui Cargo.toml Cargo.lock tests/*.rs tests/common tests/ui` | empty: the released commit has the tested code; it adds only documentation and the test log |

Every test listed in `SECURITY.md` appears as `ok` in that log. Measurements of this run are the
`1dfa6ea` column of `docs/MEASUREMENTS.md`: 100.7 % of a 2 MiB/s limit, 35,837 bytes sent for a
100-byte insertion, 0 bytes for a rename, 16,598,503 bytes resumed after the receiver was killed,
127.0 MiB/s for one 256 MiB file, 16.6 MiB/s for the set with 1,000 small files, peak working sets of
19.3 MiB (sender) and 22.4 MiB (receiver), 0.989 MiB/s against a 1 MiB/s limit in the browser test,
lowest text contrast 5.33:1.

## 4. Manual QA: `scripts/review-qa.sh`

Two devices on `127.0.0.1` driven from the command line and the API. The script is committed, so
every line below can be produced again. It ran four times: against the debug build of the fixed code,
twice against the shipped 0.1.0 binary, and against the packaged 0.1.1 binary. Apart from ids, codes,
times, sockets left in `TIME_WAIT` and how many changes a manual `rescan` found (the watcher had sometimes
indexed them already), the runs printed the same lines, except that 0.1.0 differs in steps 8 and 10
below and, because of step 8, in alpha's file list at the end of step 9.

| Step | What was done | 0.1.1 | 0.1.0 |
|---|---|---|---|
| 1 | `status` before `init`; `init` with `--ui 0.0.0.0:47220`, an empty name, `--limit lots`; `init` twice | each refused with a clear message and exit code 1; the second `init` says "already initialised" | same |
| 2 | start the daemon on: `mesh.db` replaced by garbage, truncated to 1,000 bytes, `user_version` 99; `identity.key` truncated; `config.toml` with the UI on `192.168.1.5`, invalid TOML; an empty `api.token` | every start refused with exit code 1 and a message naming the file and the problem ("file is not a database", "database disk image is malformed", "has index format 99, this build reads 1", "is not a valid identity file", "is refused: the API and web UI only listen on a loopback address", the TOML error with line and column, "too short to be an API token") | same |
| 3 | a second daemon on the same home; `netstat` | "binding the sync listener on 127.0.0.1:47223 (is another device running?)"; listening sockets only on `127.0.0.1` (TCP 47220, 47221, 47223, 47224; UDP 47226, 47227) | same |
| 4 | nine invalid commands against a running daemon (missing folder, the device home as a folder, `Bad Id`, `limit lots`, an invalid device id, `resolve 999`, a 4-digit code, `--addr not-an-address`, `pair confirm 12`) | each refused with a clear message (HTTP 400 or 404 behind it) and exit code 1 | same |
| 5 | API probes with curl | no token 401; token in the query string 401; wrong token 401; right token 200; `Host: evil.example` 403 (API and page); `POST` with `Origin: http://evil.example` 403, `Origin: null` 403, its own origin 200; 3 MB body 413; malformed JSON and a negative rate: clear 400 messages; `/fonts/..%2f..%2fapi.token` 404; unknown API path 404; the page carries the strict CSP, `nosniff`, `no-referrer`, `DENY`, `no-store` and no CORS header | same |
| 6 | `pair invite --no-wait`, `pair join --no-wait`, `pair confirm` on both | both devices showed the same six digits; both said "Paired with ..." | same |
| 7 | share `notes` on both; a 3 MB file; rename `Plan.md` to `plan.md`; delete | identical copies; bravo ends with `plan.md` only; the deletion arrived. The case-only rename was applied as "delete `Plan.md`" then "create `plan.md`, 11 B transferred, 0 B reused" (the content was sent again) | same |
| 8 | a junction `link` in bravo's folder pointing outside it; alpha creates a real `link/planted.txt` | **the junction's target stayed empty**; bravo: "needs 1 file(s), 14 B ... last problem: link/planted.txt: a symbolic link or junction is in the path; nothing is written through it"; alpha keeps its file | **`planted.txt` written into the junction's target**; bravo "in sync"; the file then deleted on alpha |
| 9 | edit `plan.md` on both while bravo is stopped; resolve from bravo's CLI | the conflict listed on bravo and alpha; `resolve 1 keep-copy` done; a second `resolve` refused ("already resolved"); alpha's conflict closed by bravo's decision; both folders end with `link` and `plan.md` | same, but alpha ends with `plan.md` only: its `link/planted.txt` had been deleted (step 8) |
| 10 | `limit 3MiB`, restart, read the state and `config.toml` | `"default_limit_bps": 3145728`, `upload_bytes_per_sec = 3145728` | `0` and `0` |

After each run no `ronin-mesh` process was left (`ps -W`).

## 5. Release

| Command | Result |
|---|---|
| `git tag -a v0.1.1` on `e10da21` | tag made (local only; the repository has no remote) |
| removed `builds/ronin-mesh/ronin-mesh-0.1.0-windows-x64.zip` | it writes through links (defect 1); it can be rebuilt from tag `v0.1.0`; its hashes are in section 1 |
| `bash scripts/release.sh ../../builds/ronin-mesh` | exit 0, release build in 30 s; `ronin-mesh-0.1.1-windows-x64.zip`, 3,643,303 bytes, SHA-256 `e887989cd36bd56fc20c2046713e5e3138b7c12db45906af191f1773d2fcf649`; `ronin-mesh.exe` 8,494,592 bytes, SHA-256 `63561d79dcb31677c15200fc22fb0f1275cb731cfbadf57390348bb4cbafec9e`; the zip holds the binary, README, LICENSE, THIRD_PARTY_NOTICES.md and THIRD_PARTY_LICENSES.txt |
| `bash scripts/check-release.sh ../../builds/ronin-mesh` | exit 0: checksum OK; `--version` prints `ronin-mesh 0.1.1`; one device: page HTTP 200, API without token 401, with it 200, clean stop; `examples/three-devices.sh` exit 0 (same six digits on both sides, charlie's copy identical, a 16-byte edit sent 31.0 KiB and reused 4.0 MiB). Appended to `BUILD.txt` |
| `scripts/review-qa.sh` with the unzipped 0.1.1 binary | section 4, column 0.1.1 |

## 6. Screenshots

Each was opened and looked at.

| File | Real capture | Matches its caption |
|---|---|---|
| `01-pairing-sas.png` | yes, headless Chrome | the pairing dialog with charlie's six digits (907 243) and the two choices; that the accept button has focus is checked by the browser test, the picture does not show it as a visible ring |
| `02-network-syncing.png` | yes | the transit map: stations, three coloured folder lines in lanes, markers, the red conflict diamond |
| `03-conflict.png` | yes | the conflict card for `notes/plan.md` with the copy's device and time and the three choices |
| `04-history.png` | yes | the timeline with pairing, connections, edits, the conflict and bytes transferred |
| `05-bandwidth-limit.png` | yes | the upload chart held at 1 MiB/s with the grey offline band |
| `06-folder-receiving.png` | yes | bravo's page during the 64 MiB transfer (54 %), transferred and reused bytes |
| `07-three-devices-cli.png` | yes, the studio's termshot | the three-device example, exit 0, the 16-byte edit at 15.2 KiB |
| `review-link-refused.png` (new) | yes, taken by this review from the packaged 0.1.1 binary (command in `docs/screenshots/README.md`) | bravo's folder card: "Receiving 1 file, 14 B" and "Problem: link/planted.txt: a symbolic link or junction is in the path; nothing is written through it" |

The test data in all of them is generated by the tests (pseudo-random files with plausible names); the
screenshots README says so.

## 7. Code, architecture, licences and design

Read in full: `noise`, `proto`, `pairing`, `node`, `sync`, `scan`, `pathsafe`, `chunker`, `conflict`,
`db`, `api`, `config`, `discovery`, `main`, `client`, `bucket`, `vv`, `ids`, `util`, the web UI and the
tests.

* **Sound, and exercised:** Noise XX with counter nonces (replay, reordering, dropping and tampering fail;
  protocol tests ran); pairing with SPAKE2, key confirmation bound to the handshake hash, commit-then-reveal
  and a 5-attempt, 10-minute invitation; length limits checked before allocation; chunks verified before
  they are written and before they are served (`read_local_chunk` re-hashes what it reads); index and
  chunk requests answered only for folders shared with that device; the API's token (constant-time
  compare), Host and Origin checks and CSP; the UI never uses `innerHTML`. The probes in section 4 agree.
* **Licences:** `cargo tree -e normal --target x86_64-pc-windows-msvc` resolves 167 crates, and
  `THIRD_PARTY_NOTICES.md` lists exactly those 167 (names and versions compared one by one), plus 9
  build-only crates. All permissive (MIT, Apache-2.0, BSD-3-Clause, Zlib, BSL-1.0, CC0, Unicode-3.0,
  Unlicense); nothing copyleft. Public Sans is OFL 1.1 with its licence file; SQLite is public domain.
* **Open-source files present:** README, LICENSE (Apache-2.0), CONTRIBUTING, CODE_OF_CONDUCT, SECURITY,
  CHANGELOG, ROADMAP, ARCHITECTURE, THIRD_PARTY_NOTICES, THIRD_PARTY_LICENSES, issue and pull request
  templates, a CI workflow (never run), `docs/` and `examples/`.
* **Design:** the UI keeps its own art direction throughout: white ground, black Public Sans, heavy rules,
  devices as stations and folders as coloured lines, a red diamond and red count for conflicts. The
  browser test checks keyboard order, visible focus, accessible names and contrast (lowest 5.33:1). Two
  weak spots: a refused file still reads "Receiving 1 file" with the problem in one small line under it,
  and the network panel is mostly empty space with two devices.

## 8. Open issues

| Severity | Issue |
|---|---|
| medium | One `std::sync::Mutex<rusqlite::Connection>` serves every async task (`db.rs`): each query blocks a tokio worker thread, and acknowledgement flushes inside the request loop stall transfers on a busy machine (the builder's 66.7 % run). Not changed: a refactor, not a fix. |
| medium | Large folders: `compute_needs` reads every local and remote entry of a folder on each round, and files are fetched one at a time (16.6 MiB/s for 1,000 files of 4 KiB plus 256 MiB). Folders of 100,000 files were never tried. |
| medium | Names that differ only in case (`A.txt` and `a.txt`), which a Linux or macOS device or a hostile paired device can offer, are one file on Windows. Reading `sync::process` and `puller_loop`: `A.txt` is written; for `a.txt` the disk never matches the index (`a.txt` "exists"), so `process` rescans the whole folder and reports progress, and the loop goes round again: up to 50 full rescans per 5-second wake-up, for as long as the entry exists, and `a.txt` never syncs. Not reproduced (only Windows was available, and a hostile-peer test for it was not written). |
| low | Replacing a synced directory with a link or junction makes its files look deleted to the scan, and the deletion syncs to the other devices. Consistent with "links are not synced", but surprising. Inferred from the 0.1.0 run in section 4 (the scan recorded `local-delete` for a file behind a junction); not run separately on 0.1.1. |
| low | A file refused because of a link stays needed for good, shown as "Receiving 1 file" plus the problem line; the person has to remove the link or the file. |
| low | A conflict copy of a name close to 255 bytes gets a name over the 255-byte limit (`conflict::copy_name` does not shorten the stem), so that conflict can never complete and is retried. Found by reading the code; not reproduced. |
| low | Direction-changing and invisible format characters (for example U+202E) are allowed in names, so a paired device can make a name display misleadingly. Documented in `SECURITY.md`. |
| low | The link check and the write are separate steps: a link created between them by a local program is not caught. Documented in `SECURITY.md`. |
| low | A rename that only changes the case re-sends the content (11 of 11 bytes in the QA run; not tried with a large file). |
| low | After a sender restarts, the receiver waits out its retry back-off: 8.0 s from kill to finished file for 33 MB that otherwise take under 2.6 s. |
| low | Lowering an upload limit and raising it again does not wake a writer already sleeping off its debt; at 1 KiB/s a 64 KiB frame sleeps about a minute. Found by reading `bucket.rs`. |
| low | `pairing::run_inviter` and `run_joiner` wait for the other side's next message with no time limit of their own; a peer that goes silent holds its session and connection until the connection drops. Each try uses one of the invitation's 5 attempts. |
| low | The table of nearby devices has no size limit; in LAN mode a flood of beacons could grow it until entries expire (documented in `SECURITY.md`; LAN mode is untested). |
| low | Folders added without `--peer` are shared with every paired device, including devices paired later. Intended, and now said in the README and `SECURITY.md`. |
| info | Never run: syncing between physical machines, LAN multicast discovery, Linux and macOS, the CI workflow, screen readers and zoom. `spake2` 0.4.0 has never been audited. The link test runs with a junction on Windows only; the symbolic-link branch for other systems compiles there but was not run. |

## 9. What changed in the repository

* `63c8acf` the link check, C1 controls, saturating counters, messages that must not be dropped; two
  new peer-boundary tests.
* `adc8683` the default limit saved in `config.toml`; the sender-killed resumption test.
* `1dfa6ea` version 0.1.1, `scripts/review-qa.sh`, changelog.
* `e10da21` the test log of `1dfa6ea` and the documentation (`README.md`, `SECURITY.md`, `ARCHITECTURE.md`,
  `docs/MEASUREMENTS.md`, `docs/DECISIONS.md` 28 to 34, `ROADMAP.md`); tagged `v0.1.1` and released.
* The last commit: this file, `docs/screenshots/review-link-refused.png` and its README entry,
  `ronin.project.json`, `STATUS.md`, and the data-loss wording in `CHANGELOG.md` and `SECURITY.md`.
  Documentation only; the release in `builds/ronin-mesh/` is unchanged by it.

The review's scratch folders (`.scratch/rv`, `.scratch/review-qa`, `.scratch/e2e`, the clone and its
build) were deleted at the end; every result above comes from commands that can be run again.
