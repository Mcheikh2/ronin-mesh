#!/usr/bin/env bash
# The independent review's manual QA (wave 2, 2026-12-25): two devices on 127.0.0.1 driven from the
# command line and the HTTP API. It covers damaged files at start-up, invalid input, API probes, pairing
# with --no-wait and `pair confirm`, sync, a case-only rename, a deletion, a junction inside a shared
# folder, a conflict resolved from the CLI and the default upload limit across a restart.
# Its output is the record; it does not judge pass or fail itself. VERIFICATION.md lists what it showed.
#
# Windows only (Git Bash): it uses cygpath, `cmd /C mklink /J` (no admin rights needed), `py -3` with the
# standard sqlite3 module, netstat and node.
#
# Usage, from the repository root:
#   bash scripts/review-qa.sh target/debug/ronin-mesh.exe          # stops both devices when it ends
#   bash scripts/review-qa.sh target/debug/ronin-mesh.exe keep     # leaves alpha and bravo running
# With "keep", stop them afterwards with
#   target/debug/ronin-mesh.exe --home .scratch/review-qa/b-home stop
#   target/debug/ronin-mesh.exe --home .scratch/review-qa/a-home stop
#
# Ports on 127.0.0.1: 47220 and 47221 (web UI), 47223 and 47224 (sync), 47226 and 47227 (discovery).
# Data: .scratch/review-qa (deleted and recreated at every run).
set -u
X="$1"
KEEP="${2:-}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
R="$ROOT/.scratch/review-qa"
rm -rf "$R"; mkdir -p "$R"
A="$R/a-home"; B="$R/b-home"; AD="$R/a-data"; BD="$R/b-data"; OUT="$R/outside"
mkdir -p "$AD" "$BD" "$OUT"
w() { cygpath -w "$1"; }
RW="$(w "$R" | sed 's#\\#\\\\#g')"
short() { sed "s#$RW#<qa>#g"; }
step() { echo; echo "### $*"; }
run() { echo "\$ ronin-mesh $*" | short; "$X" "$@" 2>&1 | short; echo "[exit ${PIPESTATUS[0]}]"; }
pids=()
cleanup() { if [ -z "$KEEP" ]; then for p in "${pids[@]}"; do kill "$p" 2>/dev/null; done; fi; }
trap cleanup EXIT
start() { # start <home> <log>
  "$X" --home "$(w "$1")" daemon > "$2" 2>&1 &
  pids+=($!)
  for _ in $(seq 1 50); do "$X" --home "$(w "$1")" status > /dev/null 2>&1 && return 0; sleep 0.2; done
  echo "daemon did not come up"; cat "$2"; return 1
}
daemon_once() { # daemon_once <label>: start alpha's daemon on damaged files, expect it to refuse
  echo "- $1:"
  timeout 20 "$X" --home "$(w "$A")" daemon > "$R/once.txt" 2>&1
  local e=$?
  grep -v '^\s*$' "$R/once.txt" | short | sed 's/^/    /'
  echo "    [exit $e]"
}

step "1. errors before anything runs"
run --home "$(w "$A")" status
run --home "$(w "$A")" init --name alpha --ui 0.0.0.0:47220
run --home "$(w "$A")" init --name ""
run --home "$(w "$A")" init --name alpha --limit lots
run --home "$(w "$A")" init --name alpha
run --home "$(w "$A")" init --name alpha
run --home "$(w "$B")" init --name bravo --ui 127.0.0.1:47221 --listen 127.0.0.1:47224 --discovery-port 47227

step "2. damaged files at start-up (each restored afterwards)"
cp "$A/mesh.db" "$R/mesh.db.bak"; cp "$A/identity.key" "$R/identity.key.bak"; cp "$A/config.toml" "$R/config.toml.bak"
cp "$A/api.token" "$R/api.token.bak"
printf 'garbage, not sqlite at all......................................................................' > "$A/mesh.db"
daemon_once "mesh.db replaced by garbage"
head -c 1000 "$R/mesh.db.bak" > "$A/mesh.db"
daemon_once "mesh.db truncated to 1000 bytes"
cp "$R/mesh.db.bak" "$A/mesh.db"
py -3 -c "import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute('PRAGMA user_version=99'); c.commit(); c.close()" "$(w "$A/mesh.db")"
daemon_once "mesh.db written by a newer version (user_version 99)"
cp "$R/mesh.db.bak" "$A/mesh.db"; rm -f "$A/mesh.db-wal" "$A/mesh.db-shm"
head -c 60 "$R/identity.key.bak" > "$A/identity.key"
daemon_once "identity.key truncated"
cp "$R/identity.key.bak" "$A/identity.key"
printf 'name = "alpha"\nlisten = "127.0.0.1:47223"\nui = "192.168.1.5:47220"\n' > "$A/config.toml"
daemon_once "config.toml edited to put the UI on a LAN address"
printf 'name = "alpha"\nlisten = [broken\n' > "$A/config.toml"
daemon_once "config.toml that is not valid TOML"
cp "$R/config.toml.bak" "$A/config.toml"
: > "$A/api.token"
daemon_once "empty api.token"
cp "$R/api.token.bak" "$A/api.token"

step "3. two daemons; a second daemon on the same home"
start "$A" "$R/a.log" || exit 1
start "$B" "$R/b.log" || exit 1
echo "- second daemon for alpha's home:"
timeout 20 "$X" --home "$(w "$A")" daemon 2>&1 | grep -v '^\s*$' | tail -2 | short
echo "- sockets in the 47220-47228 block (netstat):"
netstat -ano | grep -E ":4722[0-8] " | sed 's/  */ /g'

step "4. invalid CLI input against a running daemon"
run --home "$(w "$A")" add-folder "$(w "$R/does-not-exist")" --id notes
run --home "$(w "$A")" add-folder "$(w "$A")" --id home
run --home "$(w "$A")" add-folder "$(w "$AD")" --id "Bad Id"
run --home "$(w "$A")" limit lots
run --home "$(w "$A")" limit 2MiB --peer NOTADEVICE
run --home "$(w "$A")" resolve 999 keep-copy
run --home "$(w "$A")" pair join 1234 --addr 127.0.0.1:47224
run --home "$(w "$A")" pair join 12345678 --addr not-an-address
run --home "$(w "$A")" pair confirm 12

step "5. API probes (curl, alpha on 127.0.0.1:47220)"
T="$(cat "$A/api.token")"
code() { curl --noproxy '*' -s -o /dev/null -w '%{http_code}' "$@"; }
echo "no token: $(code http://127.0.0.1:47220/api/state)"
echo "token in the query string: $(code "http://127.0.0.1:47220/api/state?token=$T")"
echo "wrong token: $(code -H "Authorization: Bearer 0000" http://127.0.0.1:47220/api/state)"
echo "right token: $(code -H "Authorization: Bearer $T" http://127.0.0.1:47220/api/state)"
echo "Host evil.example with the token (DNS rebinding): $(code -H "Host: evil.example:47220" -H "Authorization: Bearer $T" http://127.0.0.1:47220/api/state)"
echo "Host evil.example on the page: $(code -H "Host: evil.example:47220" http://127.0.0.1:47220/)"
echo "POST with Origin http://evil.example: $(code -X POST -H "Origin: http://evil.example" -H "Authorization: Bearer $T" -d '{"bytes_per_sec":1}' http://127.0.0.1:47220/api/limit)"
echo "POST with Origin null: $(code -X POST -H "Origin: null" -H "Authorization: Bearer $T" -d '{"bytes_per_sec":1}' http://127.0.0.1:47220/api/limit)"
echo "POST with its own Origin: $(code -X POST -H "Origin: http://127.0.0.1:47220" -H "Authorization: Bearer $T" -d '{"bytes_per_sec":0}' http://127.0.0.1:47220/api/limit)"
head -c 3000000 /dev/zero | tr '\0' 'a' > "$R/big.json"
echo "3 MB body: $(code -X POST -H "Authorization: Bearer $T" --data-binary @"$(w "$R/big.json")" http://127.0.0.1:47220/api/limit)"
echo "malformed JSON: $(curl --noproxy '*' -s -X POST -H "Authorization: Bearer $T" -d '{"bytes_per_sec":' http://127.0.0.1:47220/api/limit)"
echo "negative rate: $(curl --noproxy '*' -s -X POST -H "Authorization: Bearer $T" -d '{"bytes_per_sec":-5}' http://127.0.0.1:47220/api/limit)"
echo "font path traversal: $(code "http://127.0.0.1:47220/fonts/..%2f..%2fapi.token")"
echo "unknown API path: $(code -H "Authorization: Bearer $T" http://127.0.0.1:47220/api/nope)"
echo "headers of the page:"; curl --noproxy '*' -s -D - -o /dev/null http://127.0.0.1:47220/ | grep -i -E "content-security|x-frame|x-content|referrer|cache-control|access-control" | tr -d '\r'

step "6. pairing from the CLI with --no-wait and pair confirm"
inv="$("$X" --home "$(w "$A")" pair invite --no-wait)"; echo "$inv"
c="$(echo "$inv" | grep -o '[0-9]\{4\}-[0-9]\{4\}' | head -1)"
run --home "$(w "$B")" pair join "$c" --addr 127.0.0.1:47223 --no-wait
sas() { "$X" --home "$(w "$1")" pair show --json | node -e 'let s="";process.stdin.on("data",d=>s+=d).on("end",()=>{const v=JSON.parse(s);const x=v.sessions.find(z=>z.phase==="awaiting-decision");process.stdout.write(x&&x.sas?x.sas:"")})'; }
sa=""; sb=""
for _ in $(seq 1 50); do sa="$(sas "$A")"; sb="$(sas "$B")"; [ -n "$sa" ] && [ -n "$sb" ] && break; sleep 0.2; done
echo "alpha shows '$sa', bravo shows '$sb'"
"$X" --home "$(w "$A")" pair confirm "$sb" > "$R/a-confirm.txt" 2>&1 &
cpid=$!
run --home "$(w "$B")" pair confirm "$sa"
wait $cpid; echo "alpha's confirm:"; cat "$R/a-confirm.txt"

step "7. share, sync, case-only rename, delete"
printf 'first line\n' > "$AD/Plan.md"
head -c 3000000 /dev/urandom > "$AD/photo.raw"
run --home "$(w "$A")" add-folder "$(w "$AD")" --id notes
run --home "$(w "$B")" add-folder "$(w "$BD")" --id notes
wait_for() { for _ in $(seq 1 150); do eval "$1" && return 0; sleep 0.2; done; echo "TIMEOUT: $1"; return 1; }
wait_for '[ -f "$BD/Plan.md" ] && cmp -s "$AD/photo.raw" "$BD/photo.raw"' && echo "bravo has Plan.md and photo.raw (identical)"
mv "$AD/Plan.md" "$AD/tmp-name.md" && mv "$AD/tmp-name.md" "$AD/plan.md"
run --home "$(w "$A")" rescan
wait_for 'ls "$BD" | grep -qx "plan.md"' && echo "bravo now lists: $(ls "$BD" | tr '\n' ' ')"
"$X" --home "$(w "$B")" history --limit 6 | short
rm "$AD/photo.raw"; run --home "$(w "$A")" rescan
wait_for '[ ! -f "$BD/photo.raw" ]' && echo "photo.raw deleted on bravo too"

step "8. a junction on bravo; alpha has a real folder with the same name"
cmd //C mklink //J "$(w "$BD/link")" "$(w "$OUT")" | tr -d '\r' | short
mkdir -p "$AD/link"; printf 'made on alpha\n' > "$AD/link/planted.txt"
run --home "$(w "$A")" rescan
sleep 6
echo "the folder the junction points to holds: [$(ls -A "$OUT" | tr '\n' ' ')]"
"$X" --home "$(w "$B")" status | sed -n '/^Folders/,$p' | short

step "9. a concurrent edit while bravo is stopped, resolved from the CLI"
"$X" --home "$(w "$B")" stop; sleep 2
printf 'alpha edit\n' >> "$AD/plan.md"; run --home "$(w "$A")" rescan
printf 'bravo edit\n' >> "$BD/plan.md"
start "$B" "$R/b2.log" || exit 1
wait_for '"$X" --home "$(w "$B")" conflicts | grep -q "^#"' && "$X" --home "$(w "$B")" conflicts
id="$("$X" --home "$(w "$B")" conflicts | grep -o '^#[0-9]*' | head -1 | tr -d '#')"
wait_for '"$X" --home "$(w "$A")" conflicts | grep -q "^#"' && echo "alpha lists the conflict too"
run --home "$(w "$B")" resolve "$id" keep-copy
run --home "$(w "$B")" resolve "$id" keep-both
wait_for '! "$X" --home "$(w "$A")" conflicts | grep -q "^#"' && echo "alpha's conflict closed by bravo's decision"
echo "bravo: $(ls "$BD" | tr '\n' ' ')"; echo "alpha: $(ls "$AD" | tr '\n' ' ')"
echo "plan.md on alpha:"; cat "$AD/plan.md"

step "10. the default limit survives a restart"
run --home "$(w "$A")" limit 3MiB
"$X" --home "$(w "$A")" stop; sleep 2
start "$A" "$R/a2.log" || exit 1
"$X" --home "$(w "$A")" status --json | grep default_limit_bps
grep upload_bytes_per_sec "$A/config.toml"
run --home "$(w "$A")" limit 0
if [ -n "$KEEP" ]; then echo; echo "alpha and bravo keep running (shell job ids ${pids[*]}); bravo's page: $("$X" --home "$(w "$B")" ui-url)"; fi
