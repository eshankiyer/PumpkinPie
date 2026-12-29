#!/usr/bin/env bash
# Plays the playability scenarios (PLAYABILITY.md) with a headless 26.2 client.
#
#   run.sh --bin <server> --port N --out results.json     boot <server> on a scratch world
#   run.sh --vanilla-jar <server.jar> --port N --out r.json
#                                                         boot a private vanilla server on a
#                                                         scratch world (survival, same seed)
#   run.sh --addr host:port        --out results.json     use a server that is already running
#
#   --scenario <name>   run only this scenario; repeatable
#
# Writes {"scenarios": {"<name>": "pass"|"fail"}, "details": {"<name>": "<what was observed>"}}.
# A failing scenario is a result, so it still exits 0. Non-zero means there is no trustworthy
# result: the client did not build, the server did not boot, or the server died.
#
# The scenarios live in tools/parity-bot/src/bin/playtest.rs. The survival and restart scenarios
# need a server they can restart and a survival world, so --addr runs only the three scenarios
# that need neither (join, stay, rejoin); the rest are omitted, never reported as passed.
#
#   flock /srv/pumpkinpie/state/oracle.lock \
#     bash tools/playtest/run.sh --addr 127.0.0.1:25566 --out /tmp/vanilla.json
#
# The scenarios join as Playtest* and change no blocks, but that server keeps their player files.

set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BOOT_TIMEOUT="${PUMPKIN_BOOT_TIMEOUT:-600}"
PLAY_TIMEOUT="${PLAYTEST_TIMEOUT:-900}"
STOP_TIMEOUT="${PLAYTEST_STOP_TIMEOUT:-60}"

die() { echo "[playtest] $*" >&2; exit 1; }
usage() { die "usage: run.sh (--bin <server> --port N | --vanilla-jar <jar> --port N | --addr host:port) --out <file> [--scenario <name>]..."; }

BIN="" PORT="" ADDR="" OUT="" VANILLA_JAR="" REMOTE=0 SELECT=() SELECT_NAMES=()
while (( $# )); do
  (( $# >= 2 )) || usage
  case "$1" in
    --bin) BIN="$2" ;;
    --port) PORT="$2" ;;
    --addr) ADDR="$2"; REMOTE=1 ;;
    --out) OUT="$2" ;;
    --vanilla-jar) VANILLA_JAR="$2" ;;
    --scenario) SELECT+=(--scenario "$2"); SELECT_NAMES+=("$2") ;;
    *) usage ;;
  esac
  shift 2
done
[[ -n "$OUT" ]] || usage
rm -f "$OUT" # nobody may take the result of an earlier run for this one's
if [[ -n "$ADDR" ]]; then
  [[ -z "$BIN$PORT$VANILLA_JAR" ]] || usage
else
  [[ -n "$PORT" && -n "$BIN$VANILLA_JAR" ]] || usage
  if [[ -n "$BIN" && -n "$VANILLA_JAR" ]]; then usage; fi # exactly one of --bin / --vanilla-jar
  if [[ -n "$BIN" ]]; then
    [[ -x "$BIN" ]] || die "$BIN is not executable"
    # Absolute, but with symlinks kept: the gate finds stray servers by the path it passed in.
    [[ "$BIN" == /* ]] || BIN="$PWD/$BIN"
  else
    [[ -f "$VANILLA_JAR" ]] || die "$VANILLA_JAR is not a file"
    [[ "$VANILLA_JAR" == /* ]] || VANILLA_JAR="$PWD/$VANILLA_JAR"
    [[ -f "$(dirname "$VANILLA_JAR")/eula.txt" ]] || die "no eula.txt next to $VANILLA_JAR"
  fi
  ADDR="127.0.0.1:$PORT"
fi

# The restart scenario needs the server stopped and rebooted on the same world folder, which
# --addr cannot do, and the survival scenarios need a survival world, which the shared
# creative oracle is not. Omit all but the three scenarios that need neither there.
RESTART="tier1_restart_world_persists"
REMOTE_OK=(tier1_join_spawn_solid_ground tier1_stay_connected_short tier1_rejoin_same_position)
if (( REMOTE == 1 )); then
  if (( ${#SELECT_NAMES[@]} == 0 )); then
    SELECT=()
    for name in "${REMOTE_OK[@]}"; do SELECT+=(--scenario "$name"); done
    echo "[playtest] --addr: running only the scenarios that need neither a restart nor survival; omitting tier2_break_dirt_pick_up, tier2_place_block, tier1_rejoin_same_inventory, $RESTART"
  else
    FILTERED=()
    for name in "${SELECT_NAMES[@]}"; do
      ok=0
      for allowed in "${REMOTE_OK[@]}"; do [[ "$name" == "$allowed" ]] && ok=1; done
      if (( ok == 0 )); then
        echo "[playtest] --addr: omitting $name (it needs a restart or a survival world)" >&2
      else
        FILTERED+=(--scenario "$name")
      fi
    done
    SELECT=("${FILTERED[@]}")
    (( ${#SELECT[@]} > 0 )) || die "--addr: no scenarios left after omitting the restart and survival scenarios"
  fi
fi
WANT_RESTART=0
if (( ${#SELECT_NAMES[@]} == 0 )); then
  WANT_RESTART=1 # no explicit selection runs every scenario, restart included
else
  for name in "${SELECT_NAMES[@]}"; do [[ "$name" == "$RESTART" ]] && WANT_RESTART=1; done
fi
if (( REMOTE == 1 )); then WANT_RESTART=0; fi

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

boot_server() { # starts the server in $SCRATCH/server and waits for its port
  port_open && die "port $PORT is already in use"
  mkdir -p "$SCRATCH/server"
  if [[ -n "$BIN" ]]; then
    # The oracle's seed, so that both servers offer the same landscape every time. The spawn block is
    # still picked at random around the world spawn, as in vanilla (PlayerSpawnFinder).
    # Top-level keys must come before any [table] header: a key after [telemetry] would
    # be nested under telemetry and silently ignored (seed, spawn protection, gamemode).
    cat >"$SCRATCH/server/pumpkin.toml" <<EOF
seed = "1784236824834363978"
spawn_protection_radius = 0
default_gamemode = "Survival"
# No Mojang key fetch at startup: the background fetch intermittently aborts the
# whole process in glibc getaddrinfo (IN6_IS_ADDR_V4MAPPED assertion). Offline
# playtests do not need chat reports, and validate() requires online_mode for them.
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
    ( cd "$SCRATCH/server" && exec "$BIN" ) </dev/null >"$SCRATCH/server.log" 2>&1 &
  else
    # A private vanilla server, in a scratch folder, so the shared oracle is untouched. The EULA
    # is copied from next to the jar, never written fresh.
    cp "$(dirname "$VANILLA_JAR")/eula.txt" "$SCRATCH/server/eula.txt"
    cat >"$SCRATCH/server/server.properties" <<EOF
server-ip=127.0.0.1
server-port=$PORT
level-seed=1784236824834363978
gamemode=survival
difficulty=normal
online-mode=false
enable-rcon=false
enable-query=false
level-name=world
spawn-protection=0
view-distance=10
simulation-distance=10
EOF
    # preferIPv4Stack: this sandbox's glibc intermittently aborts in getaddrinfo
    # (IN6_IS_ADDR_V4MAPPED assertion) on the startup DNS lookup; IPv4 avoids it.
    ( cd "$SCRATCH/server" && exec java -Djava.net.preferIPv4Stack=true -jar "$VANILLA_JAR" nogui ) </dev/null >"$SCRATCH/server.log" 2>&1 &
  fi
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
}

# Ask the server to stop and wait for it to save and exit. Returns non-zero if it did not
# exit within STOP_TIMEOUT; the caller then insists and records the restart as failed.
stop_server_graceful() {
  [[ -n "$SERVER_PID" ]] || return 0
  kill "$SERVER_PID" 2>/dev/null || return 1
  for _ in $(seq 1 "$((STOP_TIMEOUT * 2))"); do
    kill -0 "$SERVER_PID" 2>/dev/null || { wait "$SERVER_PID" 2>/dev/null; SERVER_PID=""; return 0; }
    sleep 0.5
  done
  return 1
}

run_client() { # out-file phase [extra --scenario ...]
  local out="$1" phase="$2"; shift 2
  timeout "$PLAY_TIMEOUT" "$REPO/tools/parity-bot/target/debug/playtest" \
    --server "$ADDR" --out "$out" --restart-phase "$phase" \
    --state-file "$SCRATCH/restart-state.json" "$@" 2>"$SCRATCH/client-$phase.log" &
  CLIENT_PID=$!
  wait "$CLIENT_PID"
  local rc=$?
  CLIENT_PID=""
  (( rc == 0 )) && [[ -s "$out" ]] || return 1
  return 0
}

show_logs() {
  local log
  for log in client-1 client-2 server; do
    [[ -f "$SCRATCH/$log.log" ]] || continue
    echo "[playtest] last lines of the $log log:"
    # Azalea's complaints about registry entries it does not model would bury the rest.
    grep -av 'registry_holder\|^NbtCompound' "$SCRATCH/$log.log" | tail -40 | cut -c1-400
  done
}

server_died() {
  if [[ -n "$SERVER_PID" ]] && ! kill -0 "$SERVER_PID" 2>/dev/null; then
    show_logs >&2
    die "the server died during the scenarios"
  fi
}

if [[ -n "$BIN$VANILLA_JAR" ]]; then
  boot_server
fi

if (( WANT_RESTART == 1 )); then
  # Phase 1: every selected scenario, including the restart setup, which records the world
  # state it will check again after the reboot.
  if ! run_client "$SCRATCH/phase1.json" 1 "${SELECT[@]}"; then
    show_logs >&2
    die "the client crashed or hung in phase 1"
  fi
  server_died
  if python3 -c 'import json,sys; sys.exit(0 if json.load(open(sys.argv[1]))["scenarios"].get("'"$RESTART"'")=="pass" else 1)' "$SCRATCH/phase1.json"; then
    if stop_server_graceful; then
      boot_server
      if run_client "$SCRATCH/phase2.json" 2 --scenario "$RESTART"; then
        server_died
        python3 - "$SCRATCH/phase1.json" "$SCRATCH/phase2.json" "$SCRATCH/results.json" "$RESTART" <<'PY' || die "cannot merge phase results"
import json, sys
phase1, phase2, out, restart = sys.argv[1:5]
results = json.load(open(phase1))
second = json.load(open(phase2))
# Phase 2 is the verdict on what survived the restart; everything else is phase 1's.
results["scenarios"][restart] = second["scenarios"].get(restart, "fail")
results["details"][restart] = second["details"].get(restart, "phase 2 produced no verdict")
with open(out, "w") as handle:
    json.dump(results, handle, indent=2)
    handle.write("\n")
PY
      else
        show_logs >&2
        die "the client crashed or hung in phase 2"
      fi
    else
      # A server that will not stop cleanly cannot be trusted to have saved the world.
      stop "$SERVER_PID"; SERVER_PID=""
      python3 - "$SCRATCH/phase1.json" "$SCRATCH/results.json" "$RESTART" <<'PY' || die "cannot record the restart failure"
import json, sys
phase1, out, restart = sys.argv[1:4]
results = json.load(open(phase1))
results["scenarios"][restart] = "fail"
results["details"][restart] = "the server did not stop gracefully within the timeout, so its world was not rebooted"
with open(out, "w") as handle:
    json.dump(results, handle, indent=2)
    handle.write("\n")
PY
    fi
  else
    cp "$SCRATCH/phase1.json" "$SCRATCH/results.json" || die "cannot keep phase 1 results"
  fi
else
  if ! run_client "$SCRATCH/results.json" 1 "${SELECT[@]}"; then
    show_logs >&2
    die "the client crashed or hung"
  fi
  server_died
fi

grep -q ': "fail"' "$SCRATCH/results.json" && show_logs
cp "$SCRATCH/results.json" "$OUT" || die "cannot write $OUT"
