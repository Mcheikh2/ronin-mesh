#!/usr/bin/env python3
"""Regenerates THIRD_PARTY_NOTICES.md and THIRD_PARTY_LICENSES.txt from the real dependency graph.

    python3 scripts/third_party.py            (on Windows: py -3 scripts/third_party.py)

It runs `cargo tree` for the Windows x64 target (the platform the release is built for), reads each
crate's licence expression from cargo, and copies the licence files of every crate out of cargo's
registry cache ($CARGO_HOME/registry/src, default ~/.cargo). Run `cargo fetch` first on a fresh machine.
"""
import collections
import hashlib
import os
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
TARGET = "x86_64-pc-windows-msvc"
FONT_SOURCE = "https://github.com/uswds/public-sans (files from `fonts/webfonts/` on the `master` branch, downloaded 2026-12-25)"


def tree(edges):
    cmd = ["cargo", "tree", "-e", edges, "--target", TARGET, "--prefix", "none", "--format", "{p}|{l}|{r}"]
    out = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True, check=True).stdout
    rows = set()
    for line in out.splitlines():
        line = line.replace(" (*)", "").strip()
        if not line:
            continue
        p, lic, repo = line.split("|")
        parts = p.split(" ")
        crate, version = parts[0], parts[1].lstrip("v")
        if crate == "ronin-mesh":
            continue
        role = "compile time (proc-macro)" if "(proc-macro)" in p else "in the binary"
        rows.add((crate, version, lic, repo, role))
    return rows


def registry_dirs():
    home = pathlib.Path(os.environ.get("CARGO_HOME") or pathlib.Path.home() / ".cargo")
    return sorted((home / "registry" / "src").glob("*"))


def notices(normal, build):
    count = collections.Counter(r[2] for r in normal | build)
    lib = next((r for r in normal if r[0] == "libsqlite3-sys"), None)
    out = [
        "# Third-party notices\n",
        "Ronin Mesh is licensed under the Apache License 2.0 (see `LICENSE`). It is built from the",
        "open-source components below, each under its own licence. None of them is modified. The full",
        "licence texts of the Rust crates are in `THIRD_PARTY_LICENSES.txt`. Both files are generated",
        "by `scripts/third_party.py`.\n",
        "## Font\n",
        "| Component | Where | Licence | Source |",
        "|---|---|---|---|",
        "| Public Sans (Regular, SemiBold, Bold, WOFF2) | `ui/fonts/`, embedded in the binary for the web UI | "
        "SIL Open Font License 1.1 (Libre Franklin original) and CC0 1.0 for the GSA modifications; full text in "
        f"`ui/fonts/LICENSE-PublicSans.md` | {FONT_SOURCE} |",
        "",
        "## Bundled C library\n",
        "| Component | Where | Licence | Source |",
        "|---|---|---|---|",
        f"| SQLite (the amalgamation shipped inside `libsqlite3-sys` {lib[1] if lib else ''}, compiled with the "
        "`bundled` feature) | in the binary | Public domain (https://sqlite.org/copyright.html) | https://sqlite.org |",
        "",
        "## Rust crates\n",
        "From the dependency graph cargo resolves for the Windows x64 build:\n",
        "```",
        f'cargo tree -e normal --target {TARGET} --prefix none --format "{{p}}|{{l}}|{{r}}"',
        f'cargo tree -e normal,build --target {TARGET} --prefix none --format "{{p}}|{{l}}|{{r}}"',
        "```\n",
        "Licence expressions are copied from each crate's own `Cargo.toml`. Where a crate offers a",
        "choice (\"MIT OR Apache-2.0\"), Ronin Mesh uses it under Apache-2.0 when that is one of the",
        "options, otherwise under the first licence listed. Other platforms resolve a slightly different",
        "set (for example no `windows-*` crates on Linux).\n",
        f"{len(normal)} crates are compiled into the program or run at compile time as procedural macros;",
        f"{len(build)} more run only while building (build scripts).\n",
        "Licences in use, by number of crates:\n",
    ]
    out += [f"- {k}: {v}" for k, v in count.most_common()]
    out += ["", "### Compiled into the program\n", "| Crate | Version | Licence | Role | Repository |", "|---|---|---|---|---|"]
    out += [f"| {r[0]} | {r[1]} | {r[2]} | {r[4]} | {r[3]} |" for r in sorted(normal, key=lambda r: (r[0].lower(), r[1]))]
    out += ["", "### Build time only\n", "| Crate | Version | Licence | Repository |", "|---|---|---|---|"]
    out += [f"| {r[0]} | {r[1]} | {r[2]} | {r[3]} |" for r in sorted(build, key=lambda r: (r[0].lower(), r[1]))]
    out += [
        "",
        "## Used by the tests only (not distributed)\n",
        "| Component | Licence | Use |",
        "|---|---|---|",
        "| playwright-core (npm) | Apache-2.0 | drives an installed Google Chrome in `tests/ui/ui_e2e.mjs`; no browser is downloaded |",
        "| Google Chrome (installed on the test machine) | Google Chrome Terms of Service | the browser the UI test runs in; not shipped |",
        "",
    ]
    return "\n".join(out)


def licence_texts(crates):
    pattern = re.compile(r"^(LICEN[CS]E|COPYING|NOTICE|UNLICENSE)", re.I)
    dirs = registry_dirs()
    texts = {}
    missing = []
    for crate, version, lic, _repo, _role in sorted(crates):
        pkg = next((d / f"{crate}-{version}" for d in dirs if (d / f"{crate}-{version}").is_dir()), None)
        files = sorted(f for f in pkg.iterdir() if f.is_file() and pattern.match(f.name)) if pkg else []
        if not files:
            missing.append(f"{crate} {version} ({lic})")
            continue
        for f in files:
            text = f.read_text(encoding="utf-8", errors="replace").replace("\r\n", "\n").strip() + "\n"
            key = hashlib.sha256(text.encode()).hexdigest()
            texts.setdefault(key, (text, []))[1].append(f"{crate} {version} ({f.name})")
    out = [
        "Licence texts of the third-party crates compiled into Ronin Mesh or run while building it.",
        "Each distinct text appears once, after the list of crates that ship it. Copied from the files",
        "named LICENSE*, COPYING*, NOTICE* and UNLICENSE* in each crate's published package by",
        "scripts/third_party.py. See THIRD_PARTY_NOTICES.md for versions, licence expressions and the",
        "font and SQLite notices.",
        "",
    ]
    if missing:
        out.append("Crates whose package has no licence file (their licence expression is in THIRD_PARTY_NOTICES.md):")
        out += ["  " + m for m in missing]
        out.append("")
    for text, users in texts.values():
        out += ["=" * 78, "Used by: " + ", ".join(users), "-" * 78, text]
    return "\n".join(out), len(texts), missing


def main():
    normal = tree("normal")
    build = tree("normal,build") - normal
    (ROOT / "THIRD_PARTY_NOTICES.md").write_text(notices(normal, build) + "\n", encoding="utf-8", newline="\n")
    text, distinct, missing = licence_texts(normal | build)
    (ROOT / "THIRD_PARTY_LICENSES.txt").write_text(text, encoding="utf-8", newline="\n")
    print(f"{len(normal)} crates in the program, {len(build)} build-only; {distinct} distinct licence texts; "
          f"{len(missing)} crates without a licence file")
    return 0


if __name__ == "__main__":
    sys.exit(main())
