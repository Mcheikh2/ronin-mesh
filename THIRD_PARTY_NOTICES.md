# Third-party notices

Ronin Mesh is licensed under the Apache License 2.0 (see `LICENSE`). It is built from the
open-source components below, each under its own licence. None of them is modified. The full
licence texts of the Rust crates are in `THIRD_PARTY_LICENSES.txt`. Both files are generated
by `scripts/third_party.py`.

## Font

| Component | Where | Licence | Source |
|---|---|---|---|
| Public Sans (Regular, SemiBold, Bold, WOFF2) | `ui/fonts/`, embedded in the binary for the web UI | SIL Open Font License 1.1 (Libre Franklin original) and CC0 1.0 for the GSA modifications; full text in `ui/fonts/LICENSE-PublicSans.md` | https://github.com/uswds/public-sans (files from `fonts/webfonts/` on the `master` branch, downloaded 2026-12-25) |

## Bundled C library

| Component | Where | Licence | Source |
|---|---|---|---|
| SQLite (the amalgamation shipped inside `libsqlite3-sys` 0.41.0, compiled with the `bundled` feature) | in the binary | Public domain (https://sqlite.org/copyright.html) | https://sqlite.org |

## Rust crates

From the dependency graph cargo resolves for the Windows x64 build:

```
cargo tree -e normal --target x86_64-pc-windows-msvc --prefix none --format "{p}|{l}|{r}"
cargo tree -e normal,build --target x86_64-pc-windows-msvc --prefix none --format "{p}|{l}|{r}"
```

Licence expressions are copied from each crate's own `Cargo.toml`. Where a crate offers a
choice ("MIT OR Apache-2.0"), Ronin Mesh uses it under Apache-2.0 when that is one of the
options, otherwise under the first licence listed. Other platforms resolve a slightly different
set (for example no `windows-*` crates on Linux).

167 crates are compiled into the program or run at compile time as procedural macros;
9 more run only while building (build scripts).

Licences in use, by number of crates:

- MIT OR Apache-2.0: 111
- MIT: 31
- Apache-2.0 OR MIT: 11
- MIT/Apache-2.0: 6
- BSD-3-Clause: 3
- Unlicense OR MIT: 3
- Unlicense/MIT: 2
- CC0-1.0 OR Apache-2.0 OR Apache-2.0 WITH LLVM-exception: 1
- (MIT OR Apache-2.0) AND Unicode-3.0: 1
- MIT AND BSD-3-Clause: 1
- CC0-1.0: 1
- Apache-2.0 OR BSL-1.0: 1
- CC0-1.0 OR MIT-0 OR Apache-2.0: 1
- Apache-2.0: 1
- BSL-1.0: 1
- Zlib: 1

### Compiled into the program

| Crate | Version | Licence | Role | Repository |
|---|---|---|---|---|
| aead | 0.6.1 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/traits |
| aes | 0.9.2 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/block-ciphers |
| aes-gcm | 0.11.1 | Apache-2.0 OR MIT | in the binary | https://github.com/RustCrypto/AEADs |
| anstream | 1.0.1 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-cli/anstyle.git |
| anstyle | 1.0.15 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-cli/anstyle.git |
| anstyle-parse | 1.0.1 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-cli/anstyle.git |
| anstyle-query | 1.1.6 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-cli/anstyle.git |
| anstyle-wincon | 3.0.12 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-cli/anstyle.git |
| anyhow | 1.0.105 | MIT OR Apache-2.0 | in the binary | https://github.com/dtolnay/anyhow |
| arrayvec | 0.7.9 | MIT OR Apache-2.0 | in the binary | https://github.com/bluss/arrayvec |
| atomic-waker | 1.1.2 | Apache-2.0 OR MIT | in the binary | https://github.com/smol-rs/atomic-waker |
| axum | 0.8.9 | MIT | in the binary | https://github.com/tokio-rs/axum |
| axum-core | 0.5.6 | MIT | in the binary | https://github.com/tokio-rs/axum |
| base64 | 0.23.1 | MIT OR Apache-2.0 | in the binary | https://github.com/marshallpierce/rust-base64 |
| bitflags | 2.13.2 | MIT OR Apache-2.0 | in the binary | https://github.com/bitflags/bitflags |
| blake2 | 0.11.0 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/hashes |
| blake3 | 1.8.9 | CC0-1.0 OR Apache-2.0 OR Apache-2.0 WITH LLVM-exception | in the binary | https://github.com/BLAKE3-team/BLAKE3 |
| block-buffer | 0.10.4 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/utils |
| block-buffer | 0.12.3 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/utils |
| byteorder | 1.5.1 | Unlicense OR MIT | in the binary | https://github.com/BurntSushi/byteorder |
| bytes | 1.12.2 | MIT | in the binary | https://github.com/tokio-rs/bytes |
| cfg-if | 1.0.5 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-lang/cfg-if |
| chacha20 | 0.10.2 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/stream-ciphers |
| chacha20poly1305 | 0.11.0 | Apache-2.0 OR MIT | in the binary | https://github.com/RustCrypto/AEADs |
| cipher | 0.5.3 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/traits |
| clap | 4.6.10 | MIT OR Apache-2.0 | in the binary | https://github.com/clap-rs/clap |
| clap_builder | 4.6.10 | MIT OR Apache-2.0 | in the binary | https://github.com/clap-rs/clap |
| clap_derive | 4.6.9 | MIT OR Apache-2.0 | compile time (proc-macro) | https://github.com/clap-rs/clap |
| clap_lex | 1.1.2 | MIT OR Apache-2.0 | in the binary | https://github.com/clap-rs/clap |
| cmov | 0.5.4 | Apache-2.0 OR MIT | in the binary | https://github.com/RustCrypto/utils |
| cobs | 0.3.0 | MIT OR Apache-2.0 | in the binary | https://github.com/jamesmunns/cobs.rs |
| colorchoice | 1.0.6 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-cli/anstyle.git |
| constant_time_eq | 0.6.2 | CC0-1.0 OR MIT-0 OR Apache-2.0 | in the binary | https://codeberg.org/cesarb/constant_time_eq |
| cpubits | 0.1.1 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/utils |
| cpufeatures | 0.2.17 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/utils |
| cpufeatures | 0.3.2 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/utils |
| crypto-common | 0.1.7 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/traits |
| crypto-common | 0.2.2 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/traits |
| ctr | 0.10.1 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/block-modes |
| ctutils | 0.4.9 | Apache-2.0 OR MIT | in the binary | https://github.com/RustCrypto/utils |
| curve25519-dalek | 4.1.3 | BSD-3-Clause | in the binary | https://github.com/dalek-cryptography/curve25519-dalek/tree/main/curve25519-dalek |
| curve25519-dalek | 5.1.0 | BSD-3-Clause | in the binary | https://github.com/dalek-cryptography/curve25519-dalek/tree/main/curve25519-dalek |
| curve25519-dalek-derive | 0.1.1 | MIT/Apache-2.0 | compile time (proc-macro) | https://github.com/dalek-cryptography/curve25519-dalek |
| data-encoding | 2.11.1 | MIT | in the binary | https://github.com/ia0/data-encoding |
| deranged | 0.5.9 | MIT OR Apache-2.0 | in the binary | https://github.com/jhpratt/deranged |
| digest | 0.10.7 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/traits |
| digest | 0.11.3 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/traits |
| fallible-iterator | 0.3.0 | MIT/Apache-2.0 | in the binary | https://github.com/sfackler/rust-fallible-iterator |
| fallible-streaming-iterator | 0.1.9 | MIT/Apache-2.0 | in the binary | https://github.com/sfackler/fallible-streaming-iterator |
| fastcdc | 5.0.0 | MIT | in the binary | https://github.com/nlfiedler/fastcdc-rs |
| foldhash | 0.2.0 | Zlib | in the binary | https://github.com/orlp/foldhash |
| form_urlencoded | 1.2.3 | MIT OR Apache-2.0 | in the binary | https://github.com/servo/rust-url |
| futures-core | 0.3.34 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-lang/futures-rs |
| futures-task | 0.3.34 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-lang/futures-rs |
| futures-util | 0.3.34 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-lang/futures-rs |
| generic-array | 0.14.7 | MIT | in the binary | https://github.com/fizyk20/generic-array.git |
| getrandom | 0.2.17 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-random/getrandom |
| getrandom | 0.3.4 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-random/getrandom |
| getrandom | 0.4.4 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-random/getrandom |
| ghash | 0.6.0 | Apache-2.0 OR MIT | in the binary | https://github.com/RustCrypto/universal-hashes |
| hash32 | 0.2.1 | MIT OR Apache-2.0 | in the binary | https://github.com/japaric/hash32 |
| hashbrown | 0.17.2 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-lang/hashbrown |
| hashlink | 0.12.3 | MIT OR Apache-2.0 | in the binary | https://github.com/djc/hashlink |
| heapless | 0.7.17 | MIT OR Apache-2.0 | in the binary | https://github.com/japaric/heapless |
| heck | 0.5.0 | MIT OR Apache-2.0 | in the binary | https://github.com/withoutboats/heck |
| hkdf | 0.12.4 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/KDFs/ |
| hmac | 0.12.1 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/MACs |
| http | 1.6.0 | MIT OR Apache-2.0 | in the binary | https://github.com/hyperium/http |
| http-body | 1.1.0 | MIT | in the binary | https://github.com/hyperium/http-body |
| http-body-util | 0.1.5 | MIT | in the binary | https://github.com/hyperium/http-body |
| httparse | 1.10.1 | MIT OR Apache-2.0 | in the binary | https://github.com/seanmonstar/httparse |
| httpdate | 1.0.4 | MIT OR Apache-2.0 | in the binary | https://github.com/pyfisch/httpdate |
| hybrid-array | 0.4.16 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/hybrid-array |
| hyper | 1.13.1 | MIT | in the binary | https://github.com/hyperium/hyper |
| hyper-util | 0.1.22 | MIT | in the binary | https://github.com/hyperium/hyper-util |
| inout | 0.2.6 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/utils |
| is_terminal_polyfill | 1.70.2 | MIT OR Apache-2.0 | in the binary | https://github.com/polyfill-rs/is_terminal_polyfill |
| itoa | 1.0.19 | MIT OR Apache-2.0 | in the binary | https://github.com/dtolnay/itoa |
| lazy_static | 1.5.1 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-lang-nursery/lazy-static.rs |
| libc | 0.2.192 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-lang/libc |
| libsqlite3-sys | 0.41.0 | MIT | in the binary | https://github.com/rusqlite/rusqlite |
| lock_api | 0.4.14 | MIT OR Apache-2.0 | in the binary | https://github.com/Amanieu/parking_lot |
| log | 0.4.35 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-lang/log |
| matchers | 0.2.0 | MIT | in the binary | https://github.com/hawkw/matchers |
| matchit | 0.8.4 | MIT AND BSD-3-Clause | in the binary | https://github.com/ibraheemdev/matchit |
| memchr | 2.8.4 | Unlicense OR MIT | in the binary | https://github.com/BurntSushi/memchr |
| mime | 0.3.18 | MIT OR Apache-2.0 | in the binary | https://github.com/hyperium/mime |
| mio | 1.2.6 | MIT | in the binary | https://github.com/tokio-rs/mio |
| notify | 9.0.1 | CC0-1.0 | in the binary | https://github.com/notify-rs/notify.git |
| notify-types | 2.3.1 | MIT OR Apache-2.0 | in the binary | https://github.com/notify-rs/notify.git |
| nu-ansi-term | 0.50.3 | MIT | in the binary | https://github.com/nushell/nu-ansi-term |
| num-conv | 0.2.2 | MIT OR Apache-2.0 | in the binary | https://github.com/jhpratt/num-conv |
| once_cell | 1.21.4 | MIT OR Apache-2.0 | in the binary | https://github.com/matklad/once_cell |
| once_cell_polyfill | 1.70.2 | MIT OR Apache-2.0 | in the binary | https://github.com/polyfill-rs/once_cell_polyfill |
| percent-encoding | 2.3.2 | MIT OR Apache-2.0 | in the binary | https://github.com/servo/rust-url/ |
| pin-project-lite | 0.2.19 | Apache-2.0 OR MIT | in the binary | https://github.com/taiki-e/pin-project-lite |
| poly1305 | 0.9.1 | Apache-2.0 OR MIT | in the binary | https://github.com/RustCrypto/universal-hashes |
| polyval | 0.7.3 | Apache-2.0 OR MIT | in the binary | https://github.com/RustCrypto/universal-hashes |
| postcard | 1.2.0 | MIT OR Apache-2.0 | in the binary | https://github.com/jamesmunns/postcard |
| powerfmt | 0.2.1 | MIT OR Apache-2.0 | in the binary | https://github.com/jhpratt/powerfmt |
| proc-macro2 | 1.0.107 | MIT OR Apache-2.0 | in the binary | https://github.com/dtolnay/proc-macro2 |
| quote | 1.0.47 | MIT OR Apache-2.0 | in the binary | https://github.com/dtolnay/quote |
| rand_core | 0.6.4 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-random/rand |
| regex-automata | 0.4.19 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-lang/regex |
| regex-syntax | 0.8.12 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-lang/regex |
| rusqlite | 0.44.0 | MIT | in the binary | https://github.com/rusqlite/rusqlite |
| ryu | 1.0.23 | Apache-2.0 OR BSL-1.0 | in the binary | https://github.com/dtolnay/ryu |
| same-file | 1.0.6 | Unlicense/MIT | in the binary | https://github.com/BurntSushi/same-file |
| scopeguard | 1.2.0 | MIT OR Apache-2.0 | in the binary | https://github.com/bluss/scopeguard |
| serde | 1.0.230 | MIT OR Apache-2.0 | in the binary | https://github.com/serde-rs/serde |
| serde_core | 1.0.230 | MIT OR Apache-2.0 | in the binary | https://github.com/serde-rs/serde |
| serde_derive | 1.0.230 | MIT OR Apache-2.0 | compile time (proc-macro) | https://github.com/serde-rs/serde |
| serde_json | 1.0.157 | MIT OR Apache-2.0 | in the binary | https://github.com/serde-rs/json |
| serde_path_to_error | 0.1.20 | MIT OR Apache-2.0 | in the binary | https://github.com/dtolnay/path-to-error |
| serde_spanned | 1.1.3 | MIT OR Apache-2.0 | in the binary | https://github.com/toml-rs/toml |
| serde_urlencoded | 0.7.1 | MIT/Apache-2.0 | in the binary | https://github.com/nox/serde_urlencoded |
| sha2 | 0.10.9 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/hashes |
| sha2 | 0.11.3 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/hashes |
| sharded-slab | 0.1.7 | MIT | in the binary | https://github.com/hawkw/sharded-slab |
| slab | 0.4.12 | MIT | in the binary | https://github.com/tokio-rs/slab |
| smallvec | 1.16.7 | MIT OR Apache-2.0 | in the binary | https://github.com/smallvec/smallvec |
| snow | 0.10.3 | Apache-2.0 OR MIT | in the binary | https://github.com/mcginty/snow |
| socket2 | 0.6.7 | MIT OR Apache-2.0 | in the binary | https://github.com/rust-lang/socket2 |
| spake2 | 0.4.0 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/PAKEs/tree/master/spake2 |
| spin | 0.9.9 | MIT | in the binary | https://github.com/mvdnes/spin-rs.git |
| stable_deref_trait | 1.2.1 | MIT OR Apache-2.0 | in the binary | https://github.com/storyyeller/stable_deref_trait |
| strsim | 0.11.1 | MIT | in the binary | https://github.com/rapidfuzz/strsim-rs |
| subtle | 2.6.1 | BSD-3-Clause | in the binary | https://github.com/dalek-cryptography/subtle |
| syn | 2.0.119 | MIT OR Apache-2.0 | in the binary | https://github.com/dtolnay/syn |
| syn | 3.0.10 | MIT OR Apache-2.0 | in the binary | https://github.com/dtolnay/syn |
| sync_wrapper | 1.0.3 | Apache-2.0 | in the binary | https://github.com/Actyx/sync_wrapper |
| thiserror | 2.0.24 | MIT OR Apache-2.0 | in the binary | https://github.com/dtolnay/thiserror |
| thiserror-impl | 2.0.24 | MIT OR Apache-2.0 | compile time (proc-macro) | https://github.com/dtolnay/thiserror |
| thread_local | 1.1.10 | MIT OR Apache-2.0 | in the binary | https://github.com/Amanieu/thread_local-rs |
| time | 0.3.55 | MIT OR Apache-2.0 | in the binary | https://github.com/time-rs/time |
| time-core | 0.1.9 | MIT OR Apache-2.0 | in the binary | https://github.com/time-rs/time |
| time-macros | 0.2.32 | MIT OR Apache-2.0 | compile time (proc-macro) | https://github.com/time-rs/time |
| tokio | 1.55.0 | MIT | in the binary | https://github.com/tokio-rs/tokio |
| tokio-macros | 2.7.2 | MIT | compile time (proc-macro) | https://github.com/tokio-rs/tokio |
| toml | 1.2.3+spec-1.1.0 | MIT OR Apache-2.0 | in the binary | https://github.com/toml-rs/toml |
| toml_datetime | 1.1.3+spec-1.1.0 | MIT OR Apache-2.0 | in the binary | https://github.com/toml-rs/toml |
| toml_parser | 1.1.7+spec-1.1.0 | MIT OR Apache-2.0 | in the binary | https://github.com/toml-rs/toml |
| toml_writer | 1.2.0+spec-1.1.0 | MIT OR Apache-2.0 | in the binary | https://github.com/toml-rs/toml |
| tower | 0.5.3 | MIT | in the binary | https://github.com/tower-rs/tower |
| tower-layer | 0.3.3 | MIT | in the binary | https://github.com/tower-rs/tower |
| tower-service | 0.3.3 | MIT | in the binary | https://github.com/tower-rs/tower |
| tracing | 0.1.45 | MIT | in the binary | https://github.com/tokio-rs/tracing |
| tracing-attributes | 0.1.32 | MIT | compile time (proc-macro) | https://github.com/tokio-rs/tracing |
| tracing-core | 0.1.37 | MIT | in the binary | https://github.com/tokio-rs/tracing |
| tracing-log | 0.2.0 | MIT | in the binary | https://github.com/tokio-rs/tracing |
| tracing-subscriber | 0.3.24 | MIT | in the binary | https://github.com/tokio-rs/tracing |
| typenum | 1.20.1 | MIT OR Apache-2.0 | in the binary | https://github.com/paholg/typenum |
| unicode-ident | 1.0.27 | (MIT OR Apache-2.0) AND Unicode-3.0 | in the binary | https://github.com/dtolnay/unicode-ident |
| universal-hash | 0.6.1 | MIT OR Apache-2.0 | in the binary | https://github.com/RustCrypto/traits |
| ureq | 3.6.0 | MIT OR Apache-2.0 | in the binary | https://github.com/algesten/ureq |
| ureq-proto | 0.7.2 | MIT OR Apache-2.0 | in the binary | https://github.com/algesten/ureq-proto |
| utf8-zero | 0.8.1 | MIT OR Apache-2.0 | in the binary | https://github.com/algesten/utf8-zero |
| utf8parse | 0.2.2 | Apache-2.0 OR MIT | in the binary | https://github.com/alacritty/vte |
| walkdir | 2.5.1 | Unlicense/MIT | in the binary | https://github.com/BurntSushi/walkdir |
| winapi-util | 0.1.11 | Unlicense OR MIT | in the binary | https://github.com/BurntSushi/winapi-util |
| windows-link | 0.101.0 | MIT OR Apache-2.0 | in the binary | https://github.com/microsoft/windows-rs |
| windows-link | 0.2.1 | MIT OR Apache-2.0 | in the binary | https://github.com/microsoft/windows-rs |
| windows-sys | 0.101.0 | MIT OR Apache-2.0 | in the binary | https://github.com/microsoft/windows-rs |
| windows-sys | 0.61.2 | MIT OR Apache-2.0 | in the binary | https://github.com/microsoft/windows-rs |
| winnow | 1.0.5 | MIT | in the binary | https://github.com/winnow-rs/winnow |
| xxhash-rust | 0.8.21 | BSL-1.0 | in the binary | https://github.com/DoumanAsh/xxhash-rust |
| zmij | 1.0.23 | MIT | in the binary | https://github.com/dtolnay/zmij |

### Build time only

| Crate | Version | Licence | Repository |
|---|---|---|---|
| cc | 1.16.0 | MIT OR Apache-2.0 | https://github.com/rust-lang/cc-rs |
| find-msvc-tools | 0.1.18 | MIT OR Apache-2.0 | https://github.com/rust-lang/cc-rs |
| pkg-config | 0.3.34 | MIT OR Apache-2.0 | https://github.com/rust-lang/pkg-config-rs |
| rustc_version | 0.4.1 | MIT OR Apache-2.0 | https://github.com/djc/rustc-version-rs |
| rustversion | 1.0.23 | MIT OR Apache-2.0 | https://github.com/dtolnay/rustversion |
| semver | 1.0.28 | MIT OR Apache-2.0 | https://github.com/dtolnay/semver |
| shlex | 2.0.1 | MIT OR Apache-2.0 | https://github.com/comex/rust-shlex |
| vcpkg | 0.2.15 | MIT/Apache-2.0 | https://github.com/mcgoo/vcpkg-rs |
| version_check | 0.9.5 | MIT/Apache-2.0 | https://github.com/SergioBenitez/version_check |

## Used by the tests only (not distributed)

| Component | Licence | Use |
|---|---|---|
| playwright-core (npm) | Apache-2.0 | drives an installed Google Chrome in `tests/ui/ui_e2e.mjs`; no browser is downloaded |
| Google Chrome (installed on the test machine) | Google Chrome Terms of Service | the browser the UI test runs in; not shipped |

