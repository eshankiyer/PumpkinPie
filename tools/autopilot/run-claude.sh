#!/usr/bin/env bash
# Runs one headless Claude Code session as the unprivileged worker user.
#   run-claude.sh <cwd> <result.json> <prompt-file> [extra claude args...]
# The credential file is readable by the worker user only; the supervisor (which holds the
# push key) reaches this script through sudo and never sees the token.
set -uo pipefail
CWD="${1:?cwd}"; RESULT="${2:?result file}"; PROMPT="${3:?prompt file}"; shift 3
INSTALL="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
umask 002
set -a
# shellcheck disable=SC1091
source /etc/pumpkinpie-autopilot/claude.env
set +a
[ -f "$HOME/.cargo/env" ] && source "$HOME/.cargo/env"
export PATH="$HOME/.local/bin:$PATH"
export VANILLA_DECOMPILE="${PP_ROOT:-/srv/pumpkinpie}/vanilla-src/decompiled"
export CARGO_BUILD_JOBS="${WORKER_JOBS:-6}"
# Same profile as the gate, so a session's builds and the gate share one cache.
export CARGO_PROFILE_DEV_OPT_LEVEL=1 CARGO_PROFILE_DEV_DEBUG=line-tables-only
export CARGO_PROFILE_TEST_OPT_LEVEL=1 CARGO_PROFILE_TEST_DEBUG=line-tables-only
export PUMPKIN_DECOMP="$VANILLA_DECOMPILE"
# Long cargo builds must not be cut off or pushed to the background mid-run.
export BASH_DEFAULT_TIMEOUT_MS="${BASH_DEFAULT_TIMEOUT_MS:-1800000}" BASH_MAX_TIMEOUT_MS="${BASH_MAX_TIMEOUT_MS:-3600000}"
export CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS=0
export DISABLE_AUTOUPDATER=1
cd "$CWD" || exit 2
exec nice -n "${WORKER_NICE:-5}" timeout --signal=INT --kill-after=120 "${SESSION_TIMEOUT:-10800}" \
  claude -p --output-format json --settings "$INSTALL/${CLAUDE_SETTINGS:-claude-settings.json}" \
    --permission-mode dontAsk --permission-prompts none "$@" <"$PROMPT" >"$RESULT" 2>"$RESULT.err"
