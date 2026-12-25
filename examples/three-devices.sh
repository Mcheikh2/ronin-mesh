#!/usr/bin/env bash
# Three devices on one machine, all on 127.0.0.1, driven only through the command line.
#
# alpha and charlie are never paired with each other: alpha pairs with bravo, charlie pairs with
# bravo (finding it through loopback discovery), and files travel alpha -> bravo -> charlie.
#
#   bash examples/three-devices.sh [demo-dir]
#
# Needs a built binary (cargo build --release, or set RONIN_MESH_BIN). Uses ports 47220-47228 on
# 127.0.0.1 only, deletes and recreates demo-dir (default: .scratch/three-devices in this
# repository), generates its own test files there and stops the three devices when it ends.
set -euo pipefail

here="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${RONIN_MESH_BIN:-}"
if [ -z "$BIN" ]; then
  for c in "$here/target/release/ronin-mesh" "$here/target/debug/ronin-mesh"; do
    if [ -x "$c" ] || [ -x "$c.exe" ]; then BIN="$c"; break; fi
  done
fi
[ -n "$BIN" ] || { echo "build first: cargo build --release" >&2; exit 1; }
DEMO="${1:-$here/.scratch/three-devices}"
rm -rf "$DEMO"
mkdir -p "$DEMO"

names=(alpha bravo charlie)
dev() { local n="$1"; shift; "$BIN" --home "$DEMO/$n/home" "$@"; }
say() { printf '\n== %s\n' "$*"; }
# Folder paths are long; status and history lines below stop before them.
short() { sed -E 's/  ([A-Za-z]:\\|\/).*$//'; }

pids=()
cleanup() {
  for n in "${names[@]}"; do dev "$n" stop >/dev/null 2>&1 || true; done
  for p in "${pids[@]}"; do wait "$p" 2>/dev/null || true; done
}
trap cleanup EXIT

wait_for() { # wait_for <seconds> <what> <command...>
  local limit=$1 what=$2 start=$SECONDS
  shift 2
  until "$@" >/dev/null 2>&1; do
    if (( SECONDS - start > limit )); then echo "timed out after ${limit} s waiting for $what" >&2; exit 1; fi
    sleep 0.3
  done
}

# The six digits of the pairing in progress on a device.
digits() { dev "$1" pair show | grep -E 'connecting|verifying|awaiting-decision' | grep -oE '[0-9]{3} [0-9]{3}' | head -1 || true; }

pair() { # pair <inviter> <joiner> <how the joiner finds the inviter...>
  local a=$1 b=$2 code da="" db="" start=$SECONDS
  shift 2
  code=$(dev "$a" pair invite --no-wait | grep -oE '[0-9]{4}-[0-9]{4}' | head -1)
  echo "$a opens an invitation, code $code; $b joins with it ($*)"
  dev "$b" pair join "$code" "$@" --no-wait >/dev/null
  while [ -z "$da" ] || [ -z "$db" ]; do
    if (( SECONDS - start > 30 )); then echo "no digits after 30 s" >&2; exit 1; fi
    sleep 0.3
    da=$(digits "$a"); db=$(digits "$b")
  done
  echo "$a shows $da and $b shows $db: each side types the other's digits"
  dev "$a" pair confirm "$db" > "$DEMO/confirm-$a.txt" 2>&1 &
  local waiter=$!
  dev "$b" pair confirm "$da" | tail -1
  wait "$waiter"
  tail -1 "$DEMO/confirm-$a.txt"
}

say "three devices, each with its own home, ports and notes folder"
for i in 0 1 2; do
  n=${names[$i]}
  mkdir -p "$DEMO/$n/notes"
  dev "$n" init --name "$n" --ui "127.0.0.1:$((47220 + i))" --listen "127.0.0.1:$((47223 + i))" \
    --discovery-port "$((47226 + i))" | head -1
  dev "$n" daemon > "$DEMO/$n/daemon.log" 2>&1 &
  pids+=($!)
done
for n in "${names[@]}"; do wait_for 30 "$n to start" dev "$n" status; done

say "pairing alpha with bravo, then charlie with bravo"
pair alpha bravo --addr 127.0.0.1:47223
bravo_id=$(dev bravo status | head -1 | awk -F' [|] ' '{print $3}')
sees() { dev "$1" status --json | grep -q "\"${2//-/}\""; }
wait_for 30 "charlie to hear bravo's discovery beacon" sees charlie "$bravo_id"
echo "charlie sees bravo through loopback discovery"
pair bravo charlie --device "$bravo_id"

for n in "${names[@]}"; do dev "$n" add-folder "$DEMO/$n/notes" --id notes >/dev/null; done
echo "each device shares its own folder under the id notes"

say "alpha writes two files; charlie gets them through bravo"
printf '# Plan\n\n- Pack the boxes\n- Book the van\n' > "$DEMO/alpha/notes/plan.md"
head -c 4194304 /dev/urandom > "$DEMO/alpha/notes/scan.raw"
wait_for 60 "the files on charlie" cmp -s "$DEMO/alpha/notes/scan.raw" "$DEMO/charlie/notes/scan.raw"
wait_for 60 "plan.md on charlie" cmp -s "$DEMO/alpha/notes/plan.md" "$DEMO/charlie/notes/plan.md"
echo "charlie has plan.md and scan.raw ($(wc -c < "$DEMO/charlie/notes/scan.raw") bytes), identical to alpha's"

say "alpha overwrites 16 bytes in the middle of scan.raw; only the changed chunks travel"
printf 'sixteen bytes!!!' | dd of="$DEMO/alpha/notes/scan.raw" bs=1 seek=2000000 conv=notrunc 2>/dev/null
dev alpha rescan >/dev/null
wait_for 60 "the edit on charlie" cmp -s "$DEMO/alpha/notes/scan.raw" "$DEMO/charlie/notes/scan.raw"
dev charlie history --limit 1 --folder notes

say "charlie edits plan.md; alpha gets the edit through bravo"
printf -- '- Label the kitchen boxes\n' >> "$DEMO/charlie/notes/plan.md"
dev charlie rescan >/dev/null
wait_for 60 "charlie's edit on alpha" cmp -s "$DEMO/alpha/notes/plan.md" "$DEMO/charlie/notes/plan.md"
tail -1 "$DEMO/alpha/notes/plan.md"

say "status of each device"
for n in "${names[@]}"; do dev "$n" status | short; done

say "bravo's history, newest first (times in UTC)"
dev bravo history --limit 8 | short
