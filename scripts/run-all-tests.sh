#!/usr/bin/env bash
# Runs every test of the project and writes the whole output to tests/last-run.txt:
#   1. cargo test (debug): unit, protocol, API and peer boundaries, multi-device end to end
#   2. the release measurement test (throughput, memory, startup)
#   3. the web UI end-to-end test in Chrome (skipped, and said so, if Chrome or playwright-core is missing)
#
#   bash scripts/run-all-tests.sh [--shots docs/screenshots]
#
# Uses ports 47220-47229 on 127.0.0.1. Exit code 0 only if every part ran and passed.
set -uo pipefail

here="$(cd "$(dirname "$0")/.." && pwd)"
cd "$here"
log="tests/last-run.txt"
shots=()
if [ "${1:-}" = "--shots" ] && [ -n "${2:-}" ]; then shots=(--shots "$2"); fi
exe="target/release/ronin-mesh"
[ -f "$exe.exe" ] && exe="$exe.exe"

status=0
# Checked before the log is rewritten, and without the log itself, which every run changes.
dirty=""
git diff --quiet HEAD -- . ":(exclude)$log" 2>/dev/null || dirty=" (with uncommitted changes)"
{
  echo "Ronin Mesh: full test run"
  echo "date:    $(date -u '+%Y-%m-%d %H:%M:%S') UTC"
  echo "commit:  $(git rev-parse --short HEAD 2>/dev/null || echo unknown)$dirty"
  echo "rustc:   $(rustc --version)"
  echo "node:    $(node --version 2>/dev/null || echo 'not found')"
  echo "os:      $(uname -s -r)"
  echo
} > "$log"

run() { # run <title> <command...>
  local title=$1
  shift
  {
    echo "================================================================================"
    echo "== $title"
    echo "== \$ $*"
    echo "================================================================================"
  } >> "$log"
  local start=$SECONDS
  "$@" >> "$log" 2>&1
  local code=$?
  echo "-- exit code $code after $((SECONDS - start)) s" >> "$log"
  echo >> "$log"
  [ $code -eq 0 ] || status=1
  echo "$title: exit $code"
}

run "1. cargo test (debug build)" cargo test -- --nocapture
run "2. release build" cargo build --release
run "3. measurement test (release build)" cargo test --release --test e2e -- --include-ignored measure --nocapture

chrome="${CHROME_PATH:-}"
if [ -z "$chrome" ]; then
  for c in "C:/Program Files/Google/Chrome/Application/chrome.exe" "/usr/bin/google-chrome" "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"; do
    if [ -f "$c" ]; then chrome="$c"; break; fi
  done
fi
if [ -n "$chrome" ] && command -v node >/dev/null; then
  export CHROME_PATH="$chrome"
  run "4. web UI end to end (Chrome, release build)" node tests/ui/ui_e2e.mjs --bin "$exe" "${shots[@]}"
else
  {
    echo "== 4. web UI end to end: NOT RUN (Google Chrome or node not found)"
    echo
  } >> "$log"
  status=1
  echo "4. web UI end to end: not run (Chrome or node missing)"
fi

echo "finished with status $status" >> "$log"
echo "log: $log"
exit $status
