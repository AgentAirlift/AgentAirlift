#!/usr/bin/env bash
# Agent Airlift — Claude Code health check.
# Reads MarginLab's status feed for claude-code. The last response is cached and
# reused for an hour; if MarginLab can't be reached the cached response is used,
# and with no cache the status is unknown. Demo fixtures are never used here.
set -euo pipefail

BIN="${AGENT_AIRLIFT_BIN:-agent-airlift}"
CACHE="${AIRLIFT_HEALTH_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/agent-airlift/marginlab-status.json}"
OUT="${AIRLIFT_OUT:-./airlift-out}"

"$BIN" health \
  --source claude-code \
  --provider-health marginlab \
  --provider-health-cache-file "$CACHE" \
  --out "$OUT"
