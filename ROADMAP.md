# Roadmap

Plans, not promises. Ordered by what would help users most.

## Next (0.2)

- **Two real machines.** Run the end-to-end suite between two physical machines on a LAN and fix what
  it finds; test LAN multicast discovery on Windows, Linux and macOS.
- **Linux and macOS builds in CI.** The workflow in `.github/workflows/ci.yml` is written but has never
  run.
- **Many small files faster.** Files are fetched one after another; fetching several at once and
  batching index writes should raise the measured throughput for 1,000 small files (7 to 14 ms each
  in the measured runs).
- **Keep the pipe full during acknowledgements.** The receiver stops requesting chunks while it flushes
  a batch of acknowledgements to disk. On a busy machine one test run reached only 66.7 % of a 2 MiB/s
  limit; flushing in the background, with at most one flush in flight, should keep transfers at the limit.
- **Ignore patterns** (`.rmeshignore`) and syncing empty directories.
- **Renames as renames** in the history and on the wire (today: a create that reuses every chunk, then a
  delete; a rename that only changes the case re-sends the content).
- **Open findings of the first review** (`VERIFICATION.md`): names that differ only in case arriving
  from another system, conflict copies of names near the 255-byte limit, direction-changing characters
  in names, a refused file shown as "Receiving", and the one database lock that async tasks wait on.

## Later

- **Protecting the device key** with the operating system's key store or a passphrase.
- **Versioned trash**: keep replaced and deleted files for a while, so a bad change on one device can
  be undone.
- **Relays or an iroh transport** for devices that cannot reach each other directly.
- **Receive-only and send-only folders.**
- **An independent security review** of the pairing protocol and the peer boundary.

## Not planned

- Interoperability with Syncthing's protocol.
- A cloud service or accounts.
