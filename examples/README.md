# Examples

## `three-devices.sh`

Three devices on one machine, driven only through the command line:

```sh
cargo build --release
bash examples/three-devices.sh            # or: bash examples/three-devices.sh /some/empty/dir
```

It creates alpha, bravo and charlie with their own homes under `.scratch/three-devices/` (or the folder
you give), starts their daemons on `127.0.0.1` (web UI 47220-47222, sync 47223-47225, discovery
47226-47228), pairs alpha with bravo by code and address, lets charlie find bravo through loopback
discovery and pair by device id, shares a `notes` folder on each, then:

1. writes `plan.md` and a 4 MiB file on alpha and waits until charlie has identical copies (they travel
   through bravo: alpha and charlie are never paired);
2. overwrites 16 bytes in the middle of the 4 MiB file and shows charlie's history line: only the
   changed chunks are transferred (tens of KiB; chunks are 4 to 64 KiB) and the rest of the file reused;
3. appends a line to `plan.md` on charlie and waits until alpha has it;
4. prints the status of each device and bravo's history.

It stops the three daemons when it ends, also on errors. A real run is captured in
`docs/screenshots/07-three-devices-cli.png`. Needs bash (Git Bash on Windows), `cmp`, `dd`, `head`
and `/dev/urandom`.
