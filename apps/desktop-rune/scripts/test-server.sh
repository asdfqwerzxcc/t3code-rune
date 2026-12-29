#!/usr/bin/env bash
# Runs a command against a throwaway HelmR host + T3-RPC shim with isolated state, then stops both.
# The command sees T3_URL and T3_TOKEN pointing at helmr-t3shim. The developer's real data is never touched.
set -euo pipefail
root=$(cd "$(dirname "$0")/../../.." && pwd)
desktop="$root/apps/desktop-rune"
home=$(mktemp -d "${TMPDIR:-/tmp}/helmr-test-home.XXXXXX")
host_state="$home/state/host"
mkdir -p "$host_state"
host_pid=
shim_pid=
cleanup() {
  [[ -n ${shim_pid:-} ]] && kill "$shim_pid" 2>/dev/null || true
  [[ -n ${host_pid:-} ]] && kill "$host_pid" 2>/dev/null || true
  [[ -n ${shim_pid:-} ]] && wait "$shim_pid" 2>/dev/null || true
  [[ -n ${host_pid:-} ]] && wait "$host_pid" 2>/dev/null || true
  rm -rf "$home"
}
trap cleanup EXIT

case "$(uname -s 2>/dev/null || echo unknown)" in
  MINGW*|MSYS*|CYGWIN*) exe=.exe ;;
  *) exe= ;;
esac
host_bin="$desktop/target/debug/helmr-host$exe"
shim_bin="$desktop/target/debug/helmr-t3shim$exe"
if [[ ! -x $host_bin || ! -x $shim_bin ]]; then
  (cd "$desktop" && cargo build --locked -p helmr-host -p helmr-t3shim)
fi

# Drop inherited T3 server variables and the developer's secrets; this script owns its endpoints.
while read -r name; do unset "$name"; done < <(compgen -e | grep -E '^(T3|T3CODE|OTEL)_' || true)
while read -r name; do unset "$name"; done < <(compgen -e | grep -E '(API_KEY|AUTH_TOKEN|ACCESS_TOKEN|OAUTH_TOKEN|SECRET)$' || true)

cwd=${HELMR_CWD:-$PWD}
"$host_bin" --addr 127.0.0.1:0 --state-dir "$host_state" --cwd "$cwd" --no-seed-thread >"$home/host.log" 2>&1 &
host_pid=$!
host_addr=
for _ in $(seq 1 120); do
  if [[ -f $host_state/host.json ]]; then
    host_addr=$(sed -n 's/.*"addr"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$host_state/host.json" | head -1)
    [[ -n $host_addr ]] && break
  fi
  kill -0 "$host_pid" 2>/dev/null || break
  sleep 0.1
done
if [[ -z ${host_addr:-} ]]; then
  echo "helmr-host did not start:" >&2
  cat "$home/host.log" >&2
  exit 1
fi

token="helmr-test-$$$(date +%s)"
"$shim_bin" --host-addr "$host_addr" --addr 127.0.0.1:0 --token "$token" >"$home/shim.log" 2>&1 &
shim_pid=$!
url=
for _ in $(seq 1 120); do
  if [[ -f $home/shim.log ]]; then
    url=$(sed -n 's/^helmr-t3shim listening on \(http:\/\/127\.0\.0\.1:[0-9]*\).*/\1/p' "$home/shim.log" | head -1)
    [[ -n $url ]] && break
  fi
  kill -0 "$shim_pid" 2>/dev/null || break
  sleep 0.1
done
if [[ -z ${url:-} ]]; then
  echo "helmr-t3shim did not start:" >&2
  cat "$home/shim.log" >&2
  exit 1
fi

export T3_URL="$url" T3_TOKEN="$token" HELMR_ACTIVE=1
export T3CODE_RUNE_HOME="$home/run-home" T3CODE_RUNE_STATE_DIR="$home/run-desktop"
export HELMR_MAIN_STATE_DIR="$host_state"
mkdir -p "$T3CODE_RUNE_HOME" "$T3CODE_RUNE_STATE_DIR"
"$@"
