#!/usr/bin/env bash
# Agent Airlift — Claude Code migration.
# Locates the current live Claude Code session for this directory and airlifts it
# to the target harness (default: codex) via the Agent Airlift migration pipeline.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd -P)"
BIN="${AGENT_AIRLIFT_BIN:-agent-airlift}"
TARGET="${1:-codex}"
CACHE="${AIRLIFT_HEALTH_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/agent-airlift/marginlab-status.json}"
OUT="${AIRLIFT_OUT:-./airlift-out}"
PROJECT_CWD="$(pwd -P)"

# Claude Code replaces every non-ASCII-alphanumeric path character with '-'.
session="$(
  python3 - "$HOME/.claude/projects" "$PROJECT_CWD" <<'PY'
import re
import sys
import json
import os
from pathlib import Path

project = os.path.realpath(sys.argv[2])
root = Path(sys.argv[1]) / re.sub(r"[^a-zA-Z0-9]", "-", project)

def belongs_to_project(path):
    # Encoding is lossy: acme.app and acme_app share a directory. Require
    # recorded, absolute cwd evidence and reject conflicting project records.
    found = False
    try:
        with path.open(encoding="utf-8") as transcript:
            for line in transcript:
                try:
                    record = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if not isinstance(record, dict) or "cwd" not in record:
                    continue
                cwd = record["cwd"]
                if not isinstance(cwd, str) or not os.path.isabs(cwd):
                    return False
                if os.path.realpath(cwd) != project:
                    return False
                found = True
    except (OSError, UnicodeError, ValueError):
        return False
    return found

candidates = []
if root.exists():
    for path in root.glob("*.jsonl"):
        if path.is_file() and belongs_to_project(path):
            try:
                candidates.append((path.stat().st_mtime, str(path)))
            except OSError:
                continue
if candidates:
    print(max(candidates)[1])
PY
)"
if [ -z "$session" ]; then
  if [ "${AIRLIFT_ALLOW_FIXTURE_FALLBACK:-}" = "1" ]; then
    session="$ROOT/examples/sessions/claude-code-realistic.jsonl"
    echo "No live Claude Code session found for $PROJECT_CWD; using fixture: $session" >&2
  else
    echo "No live Claude Code session found for $PROJECT_CWD. Set AIRLIFT_ALLOW_FIXTURE_FALLBACK=1 to run the demo fixture explicitly." >&2
    exit 2
  fi
fi

# Provider health comes from MarginLab's status feed (through the same cache the
# check uses). Set AIRLIFT_HEALTH_FILE to use a specific health file instead, such
# as the demo fixture in examples/provider-health/.
if [ -n "${AIRLIFT_HEALTH_FILE:-}" ]; then
  health_args=(--provider-health file --provider-health-file "$AIRLIFT_HEALTH_FILE")
else
  health_args=(--provider-health marginlab --provider-health-cache-file "$CACHE")
fi

"$BIN" migrate \
  --session "$session" \
  --project . \
  --out "$OUT" \
  --source claude-code \
  --targets "$TARGET" \
  "${health_args[@]}"
