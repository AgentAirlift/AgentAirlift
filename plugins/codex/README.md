# Agent Airlift — Codex plugin

Adds two slash commands to Codex:

- `/airlift-check` — refresh the `codex` provider-health signal directly from
  Marginlab, with cached fallback. If degraded, recommends airlifting to Claude Code.
- `/airlift-migrate` — run the Agent Airlift migration pipeline on the current
  session and produce a Claude Code-ready handoff bundle.

These are prompt-based slash commands: each prompt instructs Codex to run the
bundled shell script (which calls the `agent-airlift` binary) and then act on the
output. The migration pipeline itself is unchanged.

## Prerequisites

- Make the binary discoverable, either:
  - put it on `PATH`, or
  - export `AGENT_AIRLIFT_BIN=/abs/path/to/target/release/agent-airlift`.
- Run Codex from the Agent Airlift repo root for the demo (the scripts use
  repo-relative paths for the session fixtures).

## Install (dev)

Install or replace the local Codex prompts and skills from the repo root:

```bash
./scripts/agent-airlift install-codex
```

The installer runs `cargo build --release`, symlinks the prompt commands into
`~/.codex/prompts/`, and copies the Codex skill templates into
`~/.codex/skills/`. Existing non-symlink prompt files and changed skill files are
backed up as `.bak` before replacement.

Useful options:

```bash
./scripts/agent-airlift install-codex --skip-build
./scripts/agent-airlift install-codex --codex-home /tmp/codex-home
./scripts/agent-airlift install-all
```

Then restart Codex and use `/airlift-check` and `/airlift-migrate`.

> Codex's packaged-plugin format is still firming up; prompt slash commands are
> the stable mechanism used here. Packaging can move to Codex's plugin layout
> later without changing the scripts.

## Configuration (env)

| Var | Default | Purpose |
|-----|---------|---------|
| `AGENT_AIRLIFT_BIN` | `agent-airlift` | Path to the CLI binary |
| `AIRLIFT_OUT` | `./airlift-out` | Output directory |
| `AIRLIFT_HEALTH_CACHE` | `${XDG_CACHE_HOME:-~/.cache}/agent-airlift/marginlab-status.json` | Cache of MarginLab's status feed, reused for an hour and used if MarginLab can't be reached |
| `AIRLIFT_HEALTH_FILE` | unset | Health file for `/airlift-migrate` to use instead of MarginLab, such as `examples/provider-health/degraded.fixture.json` |

## Provider health

The health check reads [MarginLab's status feed](https://marginlab.ai/status.json)
and reports its current verdict for Codex, credited as "Source: MarginLab
(marginlab.ai)". If MarginLab can't be reached, it uses the last cached
response; with no cache, the status is `unknown`. `/airlift-migrate` uses the
same feed and cache. The checked-in demo fixture is only used when you pass it
with `AIRLIFT_HEALTH_FILE`.

## Session detection

`/airlift-migrate` picks the newest `rollout-*.jsonl` under
`~/.codex/sessions/`. If none is found, it falls back to
`examples/sessions/codex-realistic.jsonl`.
