#!/usr/bin/env bash
# One tiny Claude call whose only purpose is the rate-limit event it returns: how much of the
# plan's 5-hour and weekly limits is used. Runs as the worker user; prints stream-json.
set -a
# shellcheck disable=SC1091
source /etc/pumpkinpie-autopilot/claude.env
set +a
export PATH="$HOME/.local/bin:$PATH" DISABLE_AUTOUPDATER=1
cd /tmp || exit 2
exec timeout 120 claude -p --output-format stream-json --verbose --model "${PROBE_MODEL:-claude-haiku-5-5}" \
  --max-turns 1 --permission-mode dontAsk "Reply with OK" </dev/null 2>/dev/null
