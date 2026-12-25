## What and why

<!-- One topic per pull request. Link the issue it closes. -->

## How it was tested

<!-- Commands you ran and what they printed. New behaviour needs a test. -->

## Checklist

- [ ] `cargo test` passes (the end-to-end tests need ports 47220-47229 free on 127.0.0.1)
- [ ] `cargo fmt --check` and `cargo clippy --all-targets` are clean
- [ ] Security boundaries in SECURITY.md still hold; a new boundary has a test
- [ ] Docs that describe the changed behaviour are updated, and CHANGELOG.md has a line
- [ ] Wire-format changes bump the Noise prologue (`ronin-mesh/1`)
