#!/usr/bin/env bash
# PumpkinPie autopilot merge gate.
#
#   gate.sh <worktree> <out-dir> [lane]
#
# Runs every check against <worktree> and writes <out-dir>/gate.json:
#   { "stages": {name: "PASS"|"FAIL"|"SKIP"}, "sets": {name: [failing ids...]}, "notes": {...} }
# The supervisor compares that file with the baseline of the integration branch and
# refuses any candidate that regresses a stage or adds an entry to a failing set.
# This script only measures; it never decides. It always exits 0 unless it could not run.
#
# It is executed from the root-owned install (/opt/pumpkinpie-autopilot), never from the
# worktree, so a candidate cannot edit its own judge.
set -uo pipefail

WT="${1:?worktree}"; OUT="${2:?out dir}"; LANE="${3:-0}"
ROOT="${PP_ROOT:-/srv/pumpkinpie}"
DECOMPILE="${VANILLA_DECOMPILE:-$ROOT/vanilla-src/decompiled}"
BOT_SECONDS="${GATE_BOT_SECONDS:-20}"
FUZZ_SECONDS="${GATE_FUZZ_SECONDS:-5}"
ORACLE_RCON="${ORACLE_RCON:-127.0.0.1:25576}"
ORACLE_PASSWORD_FILE="${ORACLE_PASSWORD_FILE:-$ROOT/oracle/rcon.password}"
PORT=$((25600 + LANE)); RCON_PORT=$((25700 + LANE))

umask 002
# shellcheck disable=SC1090
source "$HOME/.cargo/env"
# Lints are judged by the clippy stage alone (it sets -Dwarnings itself). Tests and the server
# build use plain flags, so a new compiler warning cannot blind every behavioural check at once.
export CARGO_BUILD_JOBS="${GATE_JOBS:-8}" CARGO_TERM_COLOR=never
# An unoptimized server needs minutes to generate spawn; light optimization keeps boot and the
# bot session meaningful. Debug assertions stay on. Slim debug info keeps the caches small.
export CARGO_PROFILE_DEV_OPT_LEVEL=1 CARGO_PROFILE_DEV_DEBUG=line-tables-only
export CARGO_PROFILE_TEST_OPT_LEVEL=1 CARGO_PROFILE_TEST_DEBUG=line-tables-only
export PUMPKIN_DECOMP="$DECOMPILE" PUMPKIN_BOOT_TIMEOUT="${GATE_BOOT_TIMEOUT:-600}"
export VANILLA_DECOMPILE="$DECOMPILE"
NICE="nice -n ${GATE_NICE:-5}"

# tools/run-tests.sh forgets its server when boot times out. Nothing built from this worktree may
# outlive the gate: sweep before starting and again on every exit path.
sweep() { pkill -u "$(id -u)" -f "^$WT/target/debug/pumpkin" 2>/dev/null; return 0; }
sweep; trap sweep EXIT
rm -rf "$OUT"; mkdir -p "$OUT"
cd "$WT" || exit 2
: > "$OUT/stages.tsv"
stage() { printf '%s\t%s\n' "$1" "$2" >> "$OUT/stages.tsv"; echo "[gate] $1: $2 ${3:-}"; }

# Persistent build caches live outside the worktree, one per lane, so waves build incrementally.
mkdir -p "$ROOT/targets/lane-$LANE" "$ROOT/targets/bot-lane-$LANE" "$ROOT/state"
[ -e target ] || ln -s "$ROOT/targets/lane-$LANE" target
[ -e tools/parity-bot/target ] || ln -s "$ROOT/targets/bot-lane-$LANE" tools/parity-bot/target

# 1. formatting
# (failing files and lint findings are recorded as sets, so a red stage still cannot get worse)
if $NICE cargo fmt --all -- --check -l >"$OUT/fmt.log" 2>&1; then stage fmt PASS; else stage fmt FAIL; fi
sed "s#^$WT/##" "$OUT/fmt.log" | grep -E '\.rs$' | sort -u >"$OUT/fmt.failed"

# 2. lints (the repo's own gate; it parses clippy JSON so a diagnostic cannot be missed)
if $NICE bash tools/clippy-gate.sh >"$OUT/clippy.log" 2>&1; then stage clippy PASS; else stage clippy FAIL; fi
sed -nE 's/^([^: ]+):[0-9]+: (error|warning): (.*)$/\1: \3/p' "$OUT/clippy.log" | sort -u >"$OUT/clippy.failed"
if grep -q 'FAILED' "$OUT/clippy.log" && [ ! -s "$OUT/clippy.failed" ]; then echo "__unparsed_failure__" >"$OUT/clippy.failed"; fi

# 3. unit + integration tests; the failing set is ratcheted, not just the exit code
$NICE cargo test --workspace --no-fail-fast >"$OUT/test.log" 2>&1
test_rc=$?
grep -E '^test .* \.\.\. FAILED' "$OUT/test.log" | sed -E 's/^test (.*) \.\.\. FAILED.*/\1/' | sort -u >"$OUT/tests.failed"
# A test that fails once under load and passes alone is flaky, not broken: re-run each failure by
# itself and only keep the ones that fail again. Flaky names are kept in tests.flaky for the planner.
: >"$OUT/tests.flaky"
if [ -s "$OUT/tests.failed" ] && [ "$(wc -l <"$OUT/tests.failed")" -le 25 ] && ! grep -q 'could not compile' "$OUT/test.log"; then
  while read -r t; do
    if $NICE cargo test --workspace --no-fail-fast -- --exact "$t" 2>&1 | grep -qF "test $t ... ok"; then echo "$t" >>"$OUT/tests.flaky"; fi
  done <"$OUT/tests.failed"
  if [ -s "$OUT/tests.flaky" ]; then
    grep -vxFf "$OUT/tests.flaky" "$OUT/tests.failed" >"$OUT/tests.failed.tmp" || true
    mv "$OUT/tests.failed.tmp" "$OUT/tests.failed"
    [ -s "$OUT/tests.failed" ] || test_rc=0
  fi
fi
if grep -qE '^error\[E[0-9]+\]|could not compile' "$OUT/test.log"; then
  echo "__COMPILE__" >>"$OUT/tests.failed"; stage tests FAIL "(does not compile)"
elif [ $test_rc -eq 0 ]; then stage tests PASS
else stage tests FAIL "($(wc -l <"$OUT/tests.failed") failing)"; fi
echo $(( $(grep -cE '^test .* \.\.\. ok' "$OUT/test.log") + $(wc -l <"$OUT/tests.flaky") )) >"$OUT/tests.passed.count"

# 4. server binary
if $NICE cargo build -p pumpkin >"$OUT/build.log" 2>&1; then stage build PASS; else stage build FAIL; fi

# 5. the repo's one-command suite: static coverage, boot, bot session, packet fuzz
if [ -x target/debug/pumpkin ]; then
  PUMPKIN_TEST_SCRATCH="$OUT/rt" PUMPKIN_TEST_PORT="$PORT" PUMPKIN_BOT_SECONDS="$BOT_SECONDS" \
    PUMPKIN_FUZZ_SECONDS="$FUZZ_SECONDS" \
    bash tools/run-tests.sh >"$OUT/run-tests.log" 2>&1
  awk '/^=+ SUMMARY/{f=1;next} /^=+$/{f=0} f && $1!="STAGE"{print "rt:"$1"\t"$2}' "$OUT/run-tests.log" >>"$OUT/stages.tsv"
  grep -A20 'SUMMARY' "$OUT/run-tests.log" | sed 's/^/[gate] /'
else
  stage rt:server-boot FAIL "(no binary)"
fi

# 6. playability scenarios (tools/playtest/run.sh is written and grown by the agents;
#    contract: --bin <server> --port N --out file.json -> {"scenarios": {"name": "pass"|"fail"}})
: > "$OUT/playtest.failed"; : > "$OUT/playtest.passed"
if [ -x tools/playtest/run.sh ] && [ -x target/debug/pumpkin ]; then
  if timeout "${GATE_PLAYTEST_TIMEOUT:-1800}" bash tools/playtest/run.sh --bin "$WT/target/debug/pumpkin" \
      --port $((PORT + 50)) --out "$OUT/playtest.json" >"$OUT/playtest.log" 2>&1 && [ -s "$OUT/playtest.json" ]; then
    python3 - "$OUT" <<'EOF'
import json, sys, pathlib
out = pathlib.Path(sys.argv[1])
s = json.loads((out / "playtest.json").read_text()).get("scenarios", {})
(out / "playtest.failed").write_text("".join(f"{k}\n" for k, v in sorted(s.items()) if v != "pass"))
(out / "playtest.passed").write_text("".join(f"{k}\n" for k, v in sorted(s.items()) if v == "pass"))
EOF
    stage playtest PASS "($(wc -l <"$OUT/playtest.passed") pass, $(wc -l <"$OUT/playtest.failed") fail)"
  else
    stage playtest FAIL "(runner crashed or wrote no result)"
  fi
else
  stage playtest SKIP
fi

# 7. differential probes against the real vanilla 26.2 server (the oracle service)
: > "$OUT/differential.failed"
oh="${ORACLE_RCON%:*}"; op="${ORACLE_RCON##*:}"
if [ -x target/debug/pumpkin ] && [ -r "$ORACLE_PASSWORD_FILE" ] && [ -d "$DECOMPILE" ] \
    && (exec 3<>"/dev/tcp/$oh/$op") 2>/dev/null; then
  D="$OUT/diff-srv"; mkdir -p "$D"
  cat >"$D/pumpkin.toml" <<EOF
[networking.java]
address = "127.0.0.1:$((PORT + 200))"
online_mode = false
encryption = false

[networking.bedrock]
enabled = false

[networking.query]
enabled = false

[networking.lan_broadcast]
enabled = false

[networking.rcon]
enabled = true
address = "127.0.0.1:$RCON_PORT"
password = "pumpkintest"
EOF
  ( cd "$D" && exec "$WT/target/debug/pumpkin" ) >"$OUT/diff-server.log" 2>&1 &
  spid=$!
  for _ in $(seq 1 600); do (exec 3<>"/dev/tcp/127.0.0.1/$RCON_PORT") 2>/dev/null && break; kill -0 $spid 2>/dev/null || break; sleep 1; done
  # The oracle world is shared, so probes are serialized across lanes.
  flock "$ROOT/state/oracle.lock" timeout 900 python3 tools/differential/run.py \
      --vanilla "$ORACLE_RCON" --vanilla-password "$(cat "$ORACLE_PASSWORD_FILE")" \
      --pumpkin "127.0.0.1:$RCON_PORT" --pumpkin-password pumpkintest \
      --vanilla-source "$DECOMPILE" --allow-destructive --out "$OUT/differential.json" \
      >"$OUT/differential.log" 2>&1
  drc=$?
  kill $spid 2>/dev/null; sleep 2; kill -9 $spid 2>/dev/null
  if [ -s "$OUT/differential.json" ]; then
    python3 - "$OUT" <<'EOF'
import json, sys, pathlib
out = pathlib.Path(sys.argv[1])
r = json.loads((out / "differential.json").read_text())
bad = [str(c.get("probe") or c.get("name") or i) for i, c in enumerate(r.get("comparisons", [])) if not c.get("equal")]
bad += [f"__error__:{k}" for k in r.get("errors", {})]
(out / "differential.failed").write_text("".join(f"{b}\n" for b in sorted(bad)))
EOF
    [ $drc -eq 0 ] && stage differential PASS || stage differential FAIL "($(wc -l <"$OUT/differential.failed") unequal)"
  else
    echo "__norun__" >"$OUT/differential.failed"; stage differential FAIL "(runner wrote no result)"
  fi
else
  stage differential SKIP "(oracle, decompile or binary missing)"
fi

python3 - "$OUT" <<'EOF'
import json, sys, pathlib
out = pathlib.Path(sys.argv[1])
stages = dict(l.split("\t")[:2] for l in (out / "stages.tsv").read_text().splitlines() if "\t" in l)
rd = lambda n: [x for x in (out / n).read_text().split("\n") if x] if (out / n).exists() else []
gate = {"stages": stages,
        "sets": {"fmt": rd("fmt.failed"), "clippy": rd("clippy.failed"), "tests": rd("tests.failed"), "playtest": rd("playtest.failed"), "differential": rd("differential.failed")},
        "passing": {"playtest": rd("playtest.passed")},
        "notes": {"tests_passed": (rd("tests.passed.count") or ["0"])[0], "flaky_tests": rd("tests.flaky")}}
(out / "gate.json").write_text(json.dumps(gate, indent=1, sort_keys=True) + "\n")
print(json.dumps(gate["stages"], sort_keys=True))
EOF
exit 0
