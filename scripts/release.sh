#!/usr/bin/env bash
# Builds the Windows x64 release zip from a clean checkout and writes it with SHA256SUMS.txt and
# BUILD.txt into an output folder.
#
#   bash scripts/release.sh <output-dir>
#
# The zip holds one folder, ronin-mesh-<version>-windows-x64/, with ronin-mesh.exe, README.md, LICENSE,
# THIRD_PARTY_NOTICES.md and THIRD_PARTY_LICENSES.txt. Refuses to run with uncommitted changes, so the
# commit written into BUILD.txt is the exact source of the binary.
set -euo pipefail

[ -n "${1:-}" ] || { echo "usage: bash scripts/release.sh <output-dir>" >&2; exit 2; }
here="$(cd "$(dirname "$0")/.." && pwd)"
cd "$here"
if [ -n "$(git status --porcelain)" ]; then
  echo "uncommitted changes: commit or stash them first" >&2
  exit 1
fi

version="$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)"
name="ronin-mesh-$version-windows-x64"
out="$(mkdir -p "$1" && cd "$1" && pwd)"
stage="$here/.scratch/release/$name"
build_cmd="cargo build --release --locked"

# Compile this crate again even if target/ is up to date, so the binary comes from this step;
# dependencies already built are reused.
cargo clean --release -p ronin-mesh
start=$SECONDS
$build_cmd
build_secs=$((SECONDS - start))

rm -rf "$here/.scratch/release"
mkdir -p "$stage"
cp target/release/ronin-mesh.exe README.md LICENSE THIRD_PARTY_NOTICES.md THIRD_PARTY_LICENSES.txt "$stage/"

# A zip made by Python's standard library: same file order every time, no external zip tool needed.
py -3 - "$here/.scratch/release" "$name" "$out/$name.zip" <<'EOF'
import pathlib, sys, zipfile
root, name, dest = pathlib.Path(sys.argv[1]), sys.argv[2], sys.argv[3]
with zipfile.ZipFile(dest, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
    for f in sorted((root / name).iterdir()):
        z.write(f, f"{name}/{f.name}")
print("wrote", dest)
EOF

(cd "$out" && sha256sum "$name.zip" > SHA256SUMS.txt)

exe_sha="$(sha256sum target/release/ronin-mesh.exe | cut -d' ' -f1)"
{
  echo "Ronin Mesh $version, Windows x64 release"
  echo
  echo "commit:   $(git rev-parse HEAD) ($(git log -1 --format=%cd --date=iso-strict))"
  echo "tag:      $(git describe --tags --exact-match 2> /dev/null || echo 'none')"
  echo "built:    $(date -u '+%Y-%m-%d %H:%M:%S') UTC, in $build_secs s"
  echo "command:  bash scripts/release.sh $1   (runs $build_cmd in the repository root, then packs the zip)"
  echo "rustc:    $(rustc --version)"
  echo "cargo:    $(cargo --version)"
  echo "host:     $(rustc -vV | sed -n 's/^host: //p'), $(uname -s -r)"
  echo "profile:  release (thin LTO, 4 codegen units, symbols stripped; [profile.release] in Cargo.toml)"
  echo
  echo "$name.zip contents:"
  (cd "$stage" && for f in *; do printf '  %-26s %12s bytes\n' "$f" "$(stat -c %s "$f")"; done)
  echo
  echo "sha256 of ronin-mesh.exe: $exe_sha"
  echo "sha256 of the zip: see SHA256SUMS.txt (check with: sha256sum -c SHA256SUMS.txt)"
  echo
  echo "Unsigned. Run: unzip, then ronin-mesh.exe init --name <device> and ronin-mesh.exe daemon (README.md)."
} > "$out/BUILD.txt"

rm -rf "$here/.scratch/release"
echo "release in $out"
