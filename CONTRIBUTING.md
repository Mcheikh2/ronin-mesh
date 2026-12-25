# Contributing to Ronin Mesh

Thank you for helping. Bug reports, tests, documentation and code are all welcome.

## Before you start

* Read [ARCHITECTURE.md](ARCHITECTURE.md) for the modules and the wire protocol, and
  [SECURITY.md](SECURITY.md) for the boundaries every change must keep.
* For anything larger than a small fix, open an issue first so the approach can be agreed.
* Everyone taking part follows the [code of conduct](CODE_OF_CONDUCT.md).

## Build and test

```sh
cargo build
cargo test                                             # about 80 tests; the end-to-end ones start real daemons
cargo test --release --test e2e -- --include-ignored   # also the throughput and memory measurement
cargo fmt --check
cargo clippy --all-targets
```

The end-to-end tests start several devices on `127.0.0.1` and use TCP and UDP ports **47220-47229**;
make sure nothing else uses them. They run one at a time (a lock inside the tests) and keep their
scratch folders under `.scratch/` (ignored by git).

The web UI test drives an installed Google Chrome through `playwright-core`:

```sh
npm install --no-save playwright-core     # or point RONIN_ROOT at a folder whose tools/ has it
CHROME_PATH="/path/to/chrome" node tests/ui/ui_e2e.mjs --bin target/debug/ronin-mesh
```

It never downloads a browser.

## Rules for changes

* **No new cryptography.** Use established crates; do not write primitives or invent constructions
  without discussing it in an issue first.
* **Every boundary keeps its test.** A change to the protocol, pairing, paths, API checks or folder
  sharing must keep the tests listed in SECURITY.md passing and add one for any new boundary.
* **Never trust a peer.** Paths go through `pathsafe`, sizes and counts are checked before allocation,
  chunks are verified before they are written.
* **Loopback by default.** The API and UI must never listen on a non-loopback address. Tests use only
  `127.0.0.1` and processes they start.
* **Honest numbers.** Performance claims in docs come from a test or script in this repository, with
  the method and the date.
* Keep the UI free of HTML-string rendering: build elements with DOM calls and `textContent`.
* Wire-format changes bump the Noise prologue (`ronin-mesh/1`) so that mismatched versions refuse to
  talk instead of misreading each other.

## Pull requests

* One topic per pull request, with a short description of what and why.
* Include tests, update the docs that describe the behaviour, and add a line to CHANGELOG.md.
* `cargo test`, `cargo fmt --check` and `cargo clippy --all-targets` should pass.

## Licence

By contributing you agree that your contribution is licensed under the Apache License 2.0, the licence
of this project.
