#!/usr/bin/env bash
# Checks a release folder made by scripts/release.sh by starting the packaged binary unpacked from its zip:
#   1. SHA256SUMS.txt matches the zip
#   2. the zip is unpacked into a scratch folder (.scratch/release-unpacked/) and ronin-mesh.exe --version runs
#   3. one device: init, daemon, the web UI page, the API with and without the token, stop
#   4. examples/three-devices.sh with the unpacked binary (pairing, relayed sync, history)
# then removes the unpacked folder and appends the results to BUILD.txt.
#
#   bash scripts/check-release.sh <release-dir>
#
# Uses ports 47220-47228 on 127.0.0.1 only. Device homes and test files go under .scratch/ here.
set -euo pipefail

[ -n "${1:-}" ] || { echo "usage: bash scripts/check-release.sh <release-dir>" >&2; exit 2; }
here="$(cd "$(dirname "$0")/.." && pwd)"
out="$(cd "$1" && pwd)"
zip="$(cd "$out" && ls ronin-mesh-*-windows-x64.zip | head -1)"
name="${zip%.zip}"
log="$here/.scratch/release-check.txt"
mkdir -p "$here/.scratch"
: > "$log"
note() { echo "$*" | tee -a "$log"; }

note "check of $zip, $(date -u '+%Y-%m-%d %H:%M:%S') UTC"
(cd "$out" && sha256sum -c SHA256SUMS.txt) | tee -a "$log"

unpacked="$here/.scratch/release-unpacked"
rm -rf "$unpacked"
mkdir -p "$unpacked"
py -3 -c "import sys, zipfile; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])" "$out/$zip" "$unpacked"
X="$unpacked/$name/ronin-mesh.exe"
note "unpacked into a scratch folder: $(cd "$unpacked/$name" && ls | tr '\n' ' ')"
note "--version: $("$X" --version)"

# One device from the unpacked binary.
home="$here/.scratch/release-home"
rm -rf "$home"
# Lines 2 and 6 of init's output name the home folder (a local path): left out of the log.
"$X" --home "$home" init --name release-check | sed -n '1p;3,5p' | tee -a "$log"
"$X" --home "$home" daemon > "$here/.scratch/release-daemon.txt" 2>&1 &
pid=$!
stopped=0
finish() { if [ $stopped -eq 0 ]; then "$X" --home "$home" stop > /dev/null 2>&1 || kill "$pid" 2> /dev/null || true; fi; }
trap finish EXIT
for _ in $(seq 1 50); do
  "$X" --home "$home" status > /dev/null 2>&1 && break
  sleep 0.2
done
token="$(cat "$home/api.token")"
code() { curl --noproxy '*' -s -o /dev/null -w '%{http_code}' "$@"; }
page=$(code http://127.0.0.1:47220/)
api_no_token=$(code http://127.0.0.1:47220/api/state)
api_token=$(code -H "Authorization: Bearer $token" http://127.0.0.1:47220/api/state)
named=$(curl --noproxy '*' -s -H "Authorization: Bearer $token" http://127.0.0.1:47220/api/state | grep -c '"release-check"' || true)
note "daemon: $(grep -m1 'ready in' "$here/.scratch/release-daemon.txt" || echo 'no ready line')"
note "web UI page: HTTP $page; /api/state without the token: HTTP $api_no_token; with it: HTTP $api_token (device name in the reply: $([ "$named" -ge 1 ] && echo yes || echo no))"
st="$("$X" --home "$home" status)"
printf '%s\n' "$st" | head -2 | tee -a "$log"
"$X" --home "$home" stop > /dev/null
daemon_exit=0
wait "$pid" || daemon_exit=$?
stopped=1
note "stop: daemon exited with code $daemon_exit"
if ! { [ "$page" = 200 ] && [ "$api_no_token" = 401 ] && [ "$api_token" = 200 ] && [ "$named" -ge 1 ] &&
  [ "$daemon_exit" = 0 ]; }; then
  note "FAILED: one-device check"
  exit 1
fi

# Three devices from the unpacked binary.
set +e
RONIN_MESH_BIN="$X" bash "$here/examples/three-devices.sh" "$here/.scratch/release-three" > "$here/.scratch/release-three.txt" 2>&1
three=$?
set -e
note "examples/three-devices.sh with this binary: exit code $three"
grep -E "^charlie has|^bravo shows|transferred, .* reused; changed on" "$here/.scratch/release-three.txt" | sed 's/^/  /' | tee -a "$log" || true
if [ $three -ne 0 ]; then
  note "FAILED: three-device example (output in .scratch/release-three.txt)"
  exit 1
fi

rm -rf "$unpacked"
note "unpacked folder removed; all checks passed"
{
  echo
  echo "Started from this folder (bash scripts/check-release.sh <this folder>):"
  sed 's/^/  /' "$log"
} >> "$out/BUILD.txt"
