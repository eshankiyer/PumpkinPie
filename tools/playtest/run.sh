#!/usr/bin/env bash
# Plays the playability scenarios (PLAYABILITY.md) with a headless 26.2 client.
#
#   run.sh --bin <server> --port N --out results.json     boot <server> on a scratch world
#   run.sh --addr host:port        --out results.json     use a server that is already running
#
#   --scenario <name>   run only this scenario; repeatable
#
# Writes {"scenarios": {"<name>": "pass"|"fail"}, "details": {"<name>": "<what was observed>"}}.
# A failing scenario is a result, so it still exits 0. Non-zero means there is no trustworthy
# result: the client did not build, the server did not boot, or the server died.
#
# The scenarios live in tools/parity-bot/src/bin/playtest.rs. --addr runs exactly the same ones, so
# this is how a scenario is validated against the vanilla oracle, which every lane shares:
#
#   flock /srv/pumpkinpie/state/oracle.lock \
#     bash tools/playtest/run.sh --addr 127.0.0.1:25566 --out /tmp/vanilla.json
#
# The scenarios join as Playtest* and change no blocks, but that server keeps their player files.

set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BOOT_TIMEOUT="${PUMPKIN_BOOT_TIMEOUT:-600}"
PLAY_TIMEOUT="${PLAYTEST_TIMEOUT:-900}"

die() { echo "[playtest] $*" >&2; exit 1; }
usage() { die "usage: run.sh (--bin <server> --port N | --addr host:port) --out <file> [--scenario <name>]..."; }

BIN="" PORT="" ADDR="" OUT="" SELECT=()
while (( $# )); do
  (( $# >= 2 )) || usage
  case "$1" in
    --bin) BIN="$2" ;;
    --port) PORT="$2" ;;
    --addr) ADDR="$2" ;;
    --out) OUT="$2" ;;
    --scenario) SELECT+=(--scenario "$2") ;;
    *) usage ;;
  esac
  shift 2
done
[[ -n "$OUT" ]] || usage
rm -f "$OUT" # nobody may take the result of an earlier run for this one's
if [[ -n "$ADDR" ]]; then
  [[ -z "$BIN$PORT" ]] || usage
else
  [[ -n "$BIN" && -n "$PORT" ]] || usage
  [[ -x "$BIN" ]] || die "$BIN is not executable"
  # Absolute, but with symlinks kept: the gate finds stray servers by the path it passed in.
  [[ "$BIN" == /* ]] || BIN="$PWD/$BIN"
  ADDR="127.0.0.1:$PORT"
fi

SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/playtest.XXXXXXXX")" || die "no scratch directory"
SERVER_PID="" CLIENT_PID=""

stop() { # pid: ask, wait, then insist
  [[ -n "$1" ]] || return 0
  kill "$1" 2>/dev/null
  for _ in $(seq 1 40); do kill -0 "$1" 2>/dev/null || break; sleep 0.5; done
  kill -9 "$1" 2>/dev/null
  wait "$1" 2>/dev/null
}
cleanup() {
  trap - EXIT
  trap '' INT TERM # a second signal must not leave the server behind
  stop "$CLIENT_PID"
  stop "$SERVER_PID"
  rm -rf "$SCRATCH"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

port_open() { (exec 3<>"/dev/tcp/127.0.0.1/$PORT") 2>/dev/null; }

# Incremental: tools/run-tests.sh builds the same crate with the same profile.
# shellcheck disable=SC1091
[[ -f "$HOME/.cargo/env" ]] && source "$HOME/.cargo/env"
( cd "$REPO/tools/parity-bot" && cargo build --bin playtest ) >"$SCRATCH/build.log" 2>&1 \
  || { tail -40 "$SCRATCH/build.log" >&2; die "the client does not build"; }

if [[ -n "$BIN" ]]; then
  port_open && die "port $PORT is already in use"
  mkdir "$SCRATCH/server"
  # The oracle's seed, so that both servers offer the same landscape every time. The spawn block is
  # still picked at random around the world spawn, as in vanilla (PlayerSpawnFinder).
  cat >"$SCRATCH/server/pumpkin.toml" <<EOF
seed = "1784236824834363978"

[networking.java]
address = "127.0.0.1:$PORT"
online_mode = false
encryption = false

[networking.bedrock]
enabled = false

[networking.query]
enabled = false

[networking.rcon]
enabled = false

[networking.lan_broadcast]
enabled = false
EOF
  ( cd "$SCRATCH/server" && exec "$BIN" ) </dev/null >"$SCRATCH/server.log" 2>&1 &
  SERVER_PID=$!
  deadline=$((SECONDS + BOOT_TIMEOUT))
  until port_open; do
    why=""
    (( SECONDS < deadline )) || why="did not accept connections within ${BOOT_TIMEOUT}s"
    kill -0 "$SERVER_PID" 2>/dev/null || why="exited before it accepted connections"
    if [[ -n "$why" ]]; then
      tail -40 "$SCRATCH/server.log" >&2
      die "the server $why"
    fi
    sleep 0.5
  done
  echo "[playtest] server up on $ADDR"
fi

# Azalea logs to stderr; the verdicts go to stdout.
# In the background, because bash runs a trap only after a foreground child has ended.
timeout "$PLAY_TIMEOUT" "$REPO/tools/parity-bot/target/debug/playtest" \
  --server "$ADDR" --out "$SCRATCH/results.json" "${SELECT[@]}" 2>"$SCRATCH/client.log" &
CLIENT_PID=$!
wait "$CLIENT_PID"
client_rc=$?
CLIENT_PID=""

show_logs() {
  local log
  for log in client server; do
    [[ -f "$SCRATCH/$log.log" ]] || continue
    echo "[playtest] last lines of the $log log:"
    # Azalea's complaints about registry entries it does not model would bury the rest.
    grep -av 'registry_holder\|^NbtCompound' "$SCRATCH/$log.log" | tail -40 | cut -c1-400
  done
}
if [[ -n "$SERVER_PID" ]] && ! kill -0 "$SERVER_PID" 2>/dev/null; then
  show_logs >&2
  die "the server died during the scenarios"
fi
if (( client_rc != 0 )) || [[ ! -s "$SCRATCH/results.json" ]]; then
  show_logs >&2
  die "the client crashed or hung (exit $client_rc)"
fi
grep -q ': "fail"' "$SCRATCH/results.json" && show_logs
cp "$SCRATCH/results.json" "$OUT" || die "cannot write $OUT"
