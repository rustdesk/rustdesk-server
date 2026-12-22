#!/usr/bin/env bash
# Run as root (or with CAP_SYS_ADMIN) on Linux. Nothing listens on the host network.
set -euo pipefail
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
hbbs=$(realpath -- "${1:?pass the patched hbbs path}")
hbbr=$(realpath -- "${2:?pass the existing hbbr path}")
test -x "$hbbs" && test -x "$hbbr"
state=$(mktemp -d)
trap 'rm -rf -- "$state"' EXIT
unshare --net bash -euo pipefail -c '
  ip link set lo up
  cd -- "$1"
  hbbs=$2; hbbr=$3; test_script=$4
  RUSTDESK_WS_RELAY=relay.example.invalid:21117 "$hbbs" -p 32116 -k _ >hbbs.log 2>&1 &
  id_pid=$!
  relay_pid=""
  cleanup() {
    rc=$?
    kill "$id_pid" ${relay_pid:+"$relay_pid"} 2>/dev/null || true
    wait 2>/dev/null || true
    if (( rc != 0 )); then
      # Startup logs include the disposable test key. Do not print it.
      grep -iv "Key:" hbbs.log hbbr.log >&2 || true
    fi
  }
  trap cleanup EXIT
  for i in {1..40}; do
    test -s id_ed25519.pub && nc -z -w 1 127.0.0.1 32118 && break
    kill -0 "$id_pid"
    sleep .1
  done
  "$hbbr" -p 32117 -k _ >hbbr.log 2>&1 &
  relay_pid=$!
  for i in {1..40}; do
    nc -z -w 1 127.0.0.1 32119 && break
    kill -0 "$relay_pid"
    sleep .1
  done
  node "$test_script"
' _ "$state" "$hbbs" "$hbbr" "$repo/tests/wss-registration.cjs"
