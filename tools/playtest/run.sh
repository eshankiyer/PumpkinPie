#!/usr/bin/env bash
# Plays the playability scenarios (PLAYABILITY.md) with a headless 26.2 client.
#
#   run.sh --bin <server> --port N --out results.json              boot <server> on a scratch world
#   run.sh --vanilla-jar <server.jar> --port N --out results.json  the same with a vanilla server
#   run.sh --addr host:port        --out results.json              use a server that already runs
#
#   --scenario <name>   run only this scenario; repeatable
#
# Writes {"scenarios": {"<name>": "pass"|"fail"}, "details": {"<name>": "<what was observed>"}}.
# A failing scenario is a result, so it still exits 0. Non-zero means there is no trustworthy
# result: the client did not build, the server did not boot, or the server died.
#
# The scenarios live in tools/parity-bot/src/bin/playtest.rs. Most of them dig in a survival world,
# and one restarts the server, so check those against vanilla with a private server. It needs the
# owner's eula.txt next to the jar, and nothing is written there:
#
#   bash tools/playtest/run.sh --vanilla-jar /srv/pumpkinpie/oracle/server.jar --port 26580 \
#     --out /tmp/vanilla.json
#
# With --addr the server is somebody else's. Only the scenarios that leave its world alone run (as
# Playtest*; the server keeps their player files), and "omitted" in the results lists the others:
#
#   flock /srv/pumpkinpie/state/oracle.lock \
#     bash tools/playtest/run.sh --addr 127.0.0.1:25566 --out /tmp/oracle.json

set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# The gate allows 1800 s for all of these together.
BOOT_TIMEOUT="${PUMPKIN_BOOT_TIMEOUT:-600}"
PLAY_TIMEOUT="${PLAYTEST_TIMEOUT:-900}" # for the client before and after the restart together
STOP_TIMEOUT="${PLAYTEST_STOP_TIMEOUT:-60}"
REBOOT_TIMEOUT="${PLAYTEST_REBOOT_TIMEOUT:-180}" # the world exists by then
# The oracle's seed, so that every server offers the same landscape every time. The spawn block is
# still picked at random around the world spawn, as in vanilla (PlayerSpawnFinder).
SEED=1784236824834363978
RESTART_SCENARIO=tier1_restart_world_persists

die() { echo "[playtest] $*" >&2; exit 1; }
usage() { die "usage: run.sh (--bin <server> --port N | --vanilla-jar <jar> --port N | --addr host:port) --out <file> [--scenario <name>]..."; }

BIN="" JAR="" PORT="" ADDR="" OUT="" CLIENT_ARGS=()
while (( $# )); do
  (( $# >= 2 )) || usage
  case "$1" in
    --bin) BIN="$2" ;;
    --vanilla-jar) JAR="$2" ;;
    --port) PORT="$2" ;;
    --addr) ADDR="$2" ;;
    --out) OUT="$2" ;;
    --scenario) CLIENT_ARGS+=(--scenario "$2") ;;
    *) usage ;;
  esac
  shift 2
done
[[ -n "$OUT" ]] || usage
rm -f "$OUT" # nobody may take the result of an earlier run for this one's
if [[ -n "$ADDR" ]]; then
  [[ -z "$BIN$JAR$PORT" ]] || usage
  CLIENT_ARGS+=(--shared-server)
else
  [[ -n "$PORT" && -n "$BIN$JAR" ]] || usage
  [[ -z "$BIN" || -z "$JAR" ]] || usage
  if [[ -n "$BIN" ]]; then
    [[ -x "$BIN" ]] || die "$BIN is not executable"
    # Absolute, but with symlinks kept: the gate finds stray servers by the path it passed in.
    [[ "$BIN" == /* ]] || BIN="$PWD/$BIN"
  else
    [[ -f "$JAR" ]] || die "$JAR does not exist"
    [[ "$JAR" == /* ]] || JAR="$PWD/$JAR"
    [[ -f "${JAR%/*}/eula.txt" ]] || die "no eula.txt next to $JAR; accepting it is up to the owner"
  fi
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

show_logs() {
  local log
  for log in client-1 client-2 server; do
    [[ -f "$SCRATCH/$log.log" ]] || continue
    echo "[playtest] last lines of the $log log:"
    # Azalea's complaints about registry entries it does not model would bury the rest.
    grep -av 'registry_holder\|^NbtCompound' "$SCRATCH/$log.log" | tail -40 | cut -c1-400
  done
}

prepare_server() { # writes the settings of the server into its folder
  mkdir -p "$SCRATCH/server"
  if [[ -n "$BIN" ]]; then
    # Keys after a [section] would belong to it, so the ones without a section come first. Chat
    # reports need online mode, and without them no keys are fetched from Mojang at startup.
    cat >"$SCRATCH/server/pumpkin.toml" <<EOF
seed = "$SEED"
spawn_protection_radius = 0
default_gamemode = "Survival"
allow_chat_reports = false

[telemetry]
enabled = false

[networking.java]
address = "127.0.0.1:$PORT"
online_mode = false
encryption = false

[networking.bedrock]
enabled = false
online_mode = false

[networking.query]
enabled = false

[networking.rcon]
enabled = false

[networking.lan_broadcast]
enabled = false
EOF
  else
    cp "${JAR%/*}/eula.txt" "$SCRATCH/server/eula.txt"
    cat >"$SCRATCH/server/server.properties" <<EOF
server-ip=127.0.0.1
server-port=$PORT
level-seed=$SEED
gamemode=survival
difficulty=normal
spawn-protection=0
online-mode=false
enable-rcon=false
enable-query=false
EOF
  fi
}

boot_server() { # timeout: starts the server in its folder; if it does not get ready, $why says why
  local deadline=$((SECONDS + $1)) command=("$BIN")
  # On some hosts glibc aborts the JVM while it looks up IPv6 addresses.
  [[ -n "$BIN" ]] || command=(java -Xmx2G -Djava.net.preferIPv4Stack=true -jar "$JAR" nogui)
  ( cd "$SCRATCH/server" && exec "${command[@]}" ) </dev/null >>"$SCRATCH/server.log" 2>&1 &
  SERVER_PID=$!
  why=""
  until port_open; do
    (( SECONDS < deadline )) || why="did not accept connections within $1 s"
    kill -0 "$SERVER_PID" 2>/dev/null || why="exited before it accepted connections"
    [[ -z "$why" ]] || return 1
    sleep 0.5
  done
  echo "[playtest] server up on $ADDR"
}

stop_server() { # stops the server like its owner would; if it does not go in peace, $why says why
  local deadline=$((SECONDS + STOP_TIMEOUT)) status
  why=""
  kill "$SERVER_PID" 2>/dev/null
  while kill -0 "$SERVER_PID" 2>/dev/null; do
    if (( SECONDS >= deadline )); then
      why="did not stop within $STOP_TIMEOUT s of SIGTERM"
      return 1
    fi
    sleep 0.5
  done
  wait "$SERVER_PID"
  status=$?
  SERVER_PID=""
  # A JVM that saved the world and stopped still reports the signal.
  (( status == 0 || status == 143 )) || { why="stopped with status $status"; return 1; }
}

play() { # phase out-file [client args]: runs the client; ends the script if there is no result
  local phase="$1" out="$2" left=$((PLAY_DEADLINE - SECONDS)) status
  shift 2
  timeout "$((left > 1 ? left : 1))" "$REPO/tools/parity-bot/target/debug/playtest" \
    --server "$ADDR" --out "$out" --restart-phase "$phase" --state-file "$SCRATCH/restart.json" \
    "$@" 2>"$SCRATCH/client-$phase.log" &
  CLIENT_PID=$!
  wait "$CLIENT_PID"
  status=$?
  CLIENT_PID=""
  if (( status != 0 )) || [[ ! -s "$out" ]]; then
    show_logs >&2
    die "the client crashed or hung"
  fi
  if [[ -n "$SERVER_PID" ]] && ! kill -0 "$SERVER_PID" 2>/dev/null; then
    show_logs >&2
    die "the server died during the scenarios"
  fi
}

# Incremental: tools/run-tests.sh builds the same crate with the same profile.
# shellcheck disable=SC1091
[[ -f "$HOME/.cargo/env" ]] && source "$HOME/.cargo/env"
( cd "$REPO/tools/parity-bot" && cargo build --bin playtest ) >"$SCRATCH/build.log" 2>&1 \
  || { tail -40 "$SCRATCH/build.log" >&2; die "the client does not build"; }

if [[ -n "$PORT" ]]; then
  port_open && die "port $PORT is already in use"
  prepare_server
  boot_server "$BOOT_TIMEOUT" || { show_logs >&2; die "the server $why"; }
fi

PLAY_DEADLINE=$((SECONDS + PLAY_TIMEOUT))
play 1 "$SCRATCH/results.json" "${CLIENT_ARGS[@]}"

# Every other scenario is done by now. A server that does not stop, or does not come up again, fails
# this one.
if grep -q "\"$RESTART_SCENARIO\": \"pending\"" "$SCRATCH/results.json"; then
  if stop_server && boot_server "$REBOOT_TIMEOUT"; then
    play 2 "$SCRATCH/restarted.json" --scenario "$RESTART_SCENARIO"
  fi
  python3 - "$SCRATCH" "$RESTART_SCENARIO" "$why" <<'EOF' || die "cannot merge the results"
import json, pathlib, sys
scratch, name, why = pathlib.Path(sys.argv[1]), sys.argv[2], sys.argv[3]
results = json.loads((scratch / "results.json").read_text())
verdict, detail = "fail", f"the server {why}"
if not why:
    restarted = json.loads((scratch / "restarted.json").read_text())
    verdict, detail = restarted["scenarios"][name], restarted["details"][name]
results["scenarios"][name], results["details"][name] = verdict, detail
(scratch / "results.json").write_text(json.dumps(results, indent=2, sort_keys=True) + "\n")
print(f"[playtest] {name}: {verdict}: {detail}")
EOF
fi

grep -q ': "fail"' "$SCRATCH/results.json" && show_logs
cp "$SCRATCH/results.json" "$OUT" || die "cannot write $OUT"
