# Security

Ronin Mesh moves your files between your own devices, so its security boundaries matter more than
its features. This page says what it defends against, what it does not, and which test exercises each
boundary. Every test named here passes in `tests/last-run.txt`.

## Reporting a vulnerability

Please open an issue in the project's issue tracker. If the details should not be public, open an issue
that only asks a maintainer to contact you privately, without the details. Supported version: 0.1.1.
Do not use 0.1.0: a paired device could write outside a shared folder that contains a symbolic link or a
junction, and the file written through the link was then deleted on every device (fixed in 0.1.1, see the
table below and `CHANGELOG.md`).

## Status: not audited

No security professional has audited this code. It has had one independent review, by another AI agent
of the same studio (`VERIFICATION.md`, 2026-12-25): it reran the tests, probed the API and the peer
boundary, found the link hole above and fixed it with a test. That review is not an audit. Ronin Mesh
writes no cryptographic primitive itself; it combines `snow` (Noise), `spake2`, `blake3`, `getrandom`
and `subtle`. Of these:

* `spake2` 0.4.0 says in its README: "This crate has never received an independent third party audit for
  security and correctness." The SAS comparison is designed so that pairing stays safe for people who
  compare the digits even if SPAKE2 were broken.
* `snow` 0.10.3's packaged README says "This library has not received any formal audit"; the project's
  GitHub page, read on 2026-12-25, says it has received one security audit by Trail of Bits. Which
  release that audit covered was not checked.

Treat Ronin Mesh as an early release: do not rely on it to protect data from a determined attacker.

## What it defends against

| Threat | Defence | Tested by |
|---|---|---|
| Someone on the network reads or changes traffic | Every connection is `Noise_XX_25519_ChaChaPoly_BLAKE2s` with long-term device keys; frames are authenticated and numbered | `tests/protocol.rs`: `handshake_authenticates_both_devices_through_a_relay`, `untouched_frames_arrive_in_order`, `a_tampered_frame_is_refused` |
| Replayed, reordered or dropped frames | Noise nonces are counters on both sides; any gap or repeat fails authentication and closes the connection | `tests/protocol.rs`: `a_replayed_frame_is_refused`, `reordered_frames_are_refused`, `a_dropped_frame_is_noticed` |
| Altered handshake, other protocol | Handshake messages are authenticated; the prologue `ronin-mesh/1` is bound into the handshake | `tests/protocol.rs`: `altered_handshake_messages_fail`, `a_peer_with_another_prologue_is_refused` |
| Memory exhaustion through a huge length | A message over 4 MiB is refused from its length prefix, before any allocation; a sender refuses to build one | `tests/protocol.rs`: `an_oversized_message_is_refused_before_allocation`, `a_truncated_stream_reports_a_closed_connection` |
| A stranger connects and asks for files | After the handshake, an unknown static key is disconnected; pairing messages are refused unless an invitation is open | `tests/peer_boundaries.rs`: `an_unpaired_device_gets_nothing` |
| Guessing the pairing code | 8 random digits, 10 minutes, 5 attempts, then the invitation closes; SPAKE2 gives one online guess per attempt and no offline test | `tests/api_boundaries.rs`: `pairing_attempts_are_limited_and_both_people_must_accept`; `tests/protocol.rs`: `a_wrong_code_fails_on_both_devices_without_a_string`; unit test `pairing::invitations_expire_and_count_attempts` |
| A man in the middle during pairing | Key confirmation is bound to each Noise session's handshake hash; a relay with the code still produces different six-digit strings on the two devices, and pairing needs both people to accept | `tests/protocol.rs`: `a_man_in_the_middle_with_the_code_shows_different_strings`, `a_man_in_the_middle_without_the_code_fails`, `both_decisions_are_needed`, `pairing_keys_are_bound_to_the_session` |
| Grinding the six digits | The inviter commits to its nonce before seeing the joiner's and reveals it after | `tests/protocol.rs`: `a_nonce_that_does_not_match_its_commitment_is_refused`; unit test `pairing::sas_depends_on_every_input` |
| A paired device sends hostile paths (`../`, absolute, drive letters, reserved Windows names, alternate data streams, the temp folder, control characters including the C1 range) | Every path is validated and mapped below the folder root, or the index entry is refused, recorded in the history and the connection dropped | `tests/peer_boundaries.rs`: `hostile_paths_from_a_paired_device_are_refused` (20 hostile paths and a lying size); unit tests in `pathsafe` |
| A paired device writes through a symbolic link or junction inside a shared folder (`docs -> C:\Users\me`, then a file named `docs/x.txt`) | Before a file is written, renamed or deleted (downloads, conflict copies, resolving a conflict), every component of its path below the folder root is checked; a link or junction stops it, and the folder shows "a symbolic link or junction is in the path; nothing is written through it". Fixed in 0.1.1: 0.1.0 wrote through the link, then its scan (which skips links) saw the file as deleted and deleted it on the other devices too | `tests/peer_boundaries.rs`: `a_link_inside_the_folder_does_not_lead_writes_outside` (a junction on Windows, a symbolic link elsewhere; the second is not run here); `scripts/review-qa.sh` step 8 |
| A paired device sends wrong chunk data | Each chunk is checked against its BLAKE3 hash before it is written, and the whole file before it is renamed into place | `tests/peer_boundaries.rs`: `forged_chunks_are_refused_and_real_ones_accepted` |
| A paired device reads folders not shared with it | Index and chunk requests are answered only for folders shared with that device, even when the chunk exists in another folder | `tests/peer_boundaries.rs`: `a_device_reads_only_the_folders_shared_with_it` |
| Another program on the same computer drives the API | Every `/api` request needs the bearer token from `<home>/api.token` (compared in constant time); the token is never accepted in the query string | `tests/api_boundaries.rs`: `every_api_request_needs_the_token` |
| A web page in the browser drives the API (CSRF, DNS rebinding) | `Host` must be the loopback address and port; state-changing requests from another `Origin` are refused; no CORS headers | `tests/api_boundaries.rs`: `foreign_host_and_origin_headers_are_refused` |
| Script injection into the UI, framing | Strict Content-Security-Policy (`default-src 'none'`, no inline script), `X-Frame-Options: DENY`, `nosniff`, `no-referrer`, `no-store`; the UI builds elements with `textContent` only | `tests/api_boundaries.rs`: `the_page_is_served_with_a_strict_policy` |
| The API reachable from the network | The UI/API address must be loopback; `init` and the daemon refuse anything else | `tests/api_boundaries.rs`: `the_api_only_listens_on_loopback`; unit test `config::ui_must_stay_on_loopback` |
| Malformed input to the API | Every field is validated with a clear error and nothing changes | `tests/api_boundaries.rs`: `invalid_input_gets_a_clear_error_and_changes_nothing` |
| A missing or unmounted folder wipes the other devices | A folder whose root is missing is reported as an error and is never turned into deletions | `tests/e2e.rs`: `a_missing_folder_is_reported_and_never_turns_into_deletions` |

## What it does not defend against

* **A compromised device.** A paired device can change or delete every file in the folders shared with
  it, and those changes sync. There is no versioned backup; keep one.
* **Someone who can read your device home.** `identity.key` (the device's private key) and `api.token`
  are plain files in the device home. Their protection is the operating system's file permissions on
  that directory; Ronin Mesh does not encrypt them or set permissions itself.
* **Traffic analysis.** File sizes and timing are visible to someone watching the network; names and
  contents are not.
* **Discovery spoofing.** Beacons are unauthenticated hints. A forged beacon can make a device dial the
  wrong address, but the handshake then fails because the key is not the paired one. A flood of beacons
  could fill the nearby list (it expires entries after a short time).
* **Denial of service by a paired device or someone on the network.** Handshakes are limited to 16 at
  once with a 10-second timeout, and messages to 4 MiB, but there is no rate limiting of connection
  attempts.
* **Comparing the six digits carelessly.** If both people accept without comparing, an attacker who also
  knows the code could pair in the middle; SPAKE2 still stops one who does not know the code.
* **Folders shared with everyone you pair.** A folder added without `--peer` is shared with every paired
  device, including devices paired later. Use `--peer` for folders only some devices should get.
* **A link made at the last moment by a local program.** The link check runs just before each write; a
  program on the same computer that turns a directory into a link between the check and the write is
  not caught. A paired device cannot create links: links are never synced.
* **Look-alike names.** Control characters are refused, but other invisible or direction-changing
  characters (for example U+202E, right-to-left override) are allowed in names, so a paired device can
  make a name look different from what it is in the UI and the command line.

## Data on disk

Synced files are stored as ordinary files. Partial downloads live in `<folder>/.rmesh-tmp/` and are
verified chunk by chunk when a transfer resumes. Nothing is encrypted at rest.
