# Agent Airlift

[![Rust](https://github.com/AgentAirlift/AgentAirlift/actions/workflows/rust.yml/badge.svg)](https://github.com/AgentAirlift/AgentAirlift/actions/workflows/rust.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE-MIT)
[![GitHub stars](https://img.shields.io/github/stars/AgentAirlift/AgentAirlift?style=social)](https://github.com/AgentAirlift/AgentAirlift/stargazers)

Provider degraded? Airlift your AI coding session to another agent without
losing the working context.

Agent Airlift is a local, deterministic CLI for moving an AI coding session from
one harness to another, for example Claude Code to Codex, Kiro, or OpenCode. It
imports the source JSONL, normalizes it into a canonical loss-accounted schema,
and emits handoff docs plus target-shaped exports.

No AI APIs are called during conversion. Nothing is uploaded. Transfers are
explicit.

<p align="center">
  <img src="assets/agent-airlift-architecture.svg" alt="Agent Airlift architecture: source sessions and provider health become a canonical session, handoff bundle, target exports, and audit gate" width="100%">
</p>

<p align="center">
  <img src="assets/agent-airlift-demo.gif" alt="Terminal demo showing a degraded provider-health signal, deterministic session migration, generated handoff, and passing audit gate" width="920">
</p>

## Install

From a checkout:

```bash
cargo install --path .
agent-airlift --help
```

For local Codex and Claude Code slash-command integration:

```bash
./scripts/agent-airlift install-all
```

Codex-only and Claude-only installers are also available:

```bash
./scripts/agent-airlift install-codex
./scripts/agent-airlift install-claude
```

The installers build the release binary, replace older local plugin files, and
back up overwritten Codex prompts/skills as `.bak`, `.bak.1`, and so on.

## Quick Start

Run a full migration using checked-in fixtures:

```bash
agent-airlift demo \
  --session examples/sessions/claude-code-realistic.jsonl \
  --project examples/projects/tiny-rust-cli \
  --out ./airlift-out \
  --source claude-code \
  --targets codex,kiro,opencode \
  --provider-health file \
  --provider-health-file examples/provider-health/degraded.fixture.json
```

Or, without installing first:

```bash
cargo run -- demo \
  --session examples/sessions/claude-code-realistic.jsonl \
  --project examples/projects/tiny-rust-cli \
  --out ./airlift-out \
  --source claude-code \
  --targets codex,kiro,opencode \
  --provider-health file \
  --provider-health-file examples/provider-health/degraded.fixture.json
```

Output is written under `airlift-out/`:

```text
raw/          source session copy, repo snapshot, provider health
normalized/   canonical-session.json
replay/       agent-airlift.session.jsonl
exports/      HANDOFF.md, AGENTS.md, target-shaped exports
audit/        conversion-report.md, warnings.json, dropped-fields.json,
              import-diagnostics.json, ci-gate.json
```

The generated `HANDOFF.md` starts with the reason for transfer, current
objective, current state, important files, decisions, risks, and a resume prompt.
The generated `audit/ci-gate.json` must pass before the migration is considered
safe to hand off.

## Demo Asset

The terminal GIF above shows the core launch story in one flow:

1. Read a degraded Claude Code provider-health signal.
2. Airlift a realistic Claude Code session into Codex, Kiro, and OpenCode.
3. Print the generated `HANDOFF.md` proof that context survived.
4. Print the CI gate proving accounting, hashes, and exports passed.

## Plugin Commands

The optional plugins add two commands to Codex and Claude Code:

- `/airlift-check` refreshes provider health and recommends an airlift only when
  the active provider looks degraded.
- `/airlift-migrate` runs the same deterministic migration pipeline and prints
  the handoff bundle path plus a resume prompt.

Pairing is cross-tool: the Claude plugin checks `claude-code` and airlifts to
`codex`; the Codex plugin checks `codex` and airlifts to `claude-code`.

## What Gets Preserved

| Data | Behavior |
|------|----------|
| User and assistant turns | Converted into canonical turns with stable hashes |
| Tool calls and tool results | Structured calls, arguments, and outputs survive imports and native exports |
| Codex compaction and rollback | Surviving history is used for resume; superseded and undone records remain in the canonical archive |
| Images and agent messages | Preserved in canonical data; supported inline images and readable agent messages are carried into native history |
| Unknown source fields | Preserved in metadata instead of silently dropped |
| Malformed JSONL rows | Recorded as structured warnings; importer does not panic |
| Claude compact summaries | Provenance-marked as summaries instead of lost |
| Decision records | `DECISION`, `RATIONALE`, and `STATUS` records are lifted into handoff docs |
| Provider health | Stored with source, status, confidence, and reason |
| Repo context | Snapshot of relevant project files, excluding sensitive/heavy paths |

For higher-fidelity handoffs, add the paste-ready snippet in
[`examples/decision-records.md`](examples/decision-records.md) to a project's
`CLAUDE.md` or `AGENTS.md`.

## Supported Import Formats

The importer tolerates JSONL variations and never panics on malformed lines.
Detected format and confidence are recorded in `audit/import-diagnostics.json`.

| Format | Shape |
|--------|-------|
| `claude-code` | `{type, message:{role, content: string | blocks}}`; tool_use / tool_result blocks captured; compact continuation summaries are provenance-marked as `summary`; meta and unknown records are preserved instead of dropped |
| `codex` | Message/event mirrors, function/custom/search tools, agent messages, compaction replacement histories, and rollback events; event-only legacy transcripts remain supported |
| `flat` | `{id, role, content, timestamp, ...}` with unknown fields preserved |

Realistic fixtures live in `examples/sessions/`.

## Provider Health

Provider health is optional. It can come from MarginLab's public status feed, a
local file, or be disabled:

```bash
agent-airlift health \
  --source claude-code \
  --provider-health marginlab \
  --provider-health-cache-file ~/.cache/agent-airlift/marginlab-status.json
```

With `--provider-health marginlab`, Agent Airlift reads
[MarginLab's status feed](https://marginlab.ai/status.json), which publishes a
daily verdict for Claude Code and Codex from a fixed set of SWE-Bench Pro tasks:

| MarginLab status | Agent Airlift status |
|------------------|----------------------|
| `normal` | `nominal` |
| `drop_detected` | `degraded` |
| `collecting_baseline` | `unknown` (drop detection paused) |

- The cache file holds the last feed response. It is reused without a request
  for an hour after each fetch, as the feed's terms ask, and used if a fetch fails.
- With no reachable feed and no cache, the status is `unknown`. A verdict whose
  latest MarginLab run is more than 3 days old is also reported as `unknown`.
- Only caches Agent Airlift wrote are read as MarginLab data. Demo fixtures and
  other health files are never used as a MarginLab fallback.
- Health output carries `Source: MarginLab (marginlab.ai)`, which the feed's
  [license](https://marginlab.ai/license/) asks users to show with the data. The
  feed is free for open-source projects with that attribution.

The health command persists `<out>/provider-health.json` and prints a
machine-readable status line:

```text
AIRLIFT_HEALTH status=nominal provider=claude-code confidence=0.75 source=marginlab
```

Generated docs distinguish the signal source from the evaluated provider and
credit MarginLab, for example: `Provider health signal from marginlab:
claude-code is nominal. ... Source: MarginLab (marginlab.ai)`.

`examples/provider-health/degraded.fixture.json` is made-up demo data for trying
the pipeline offline with `--provider-health file`. It is not MarginLab data.

## Resume Compatibility

Target exports under `exports/` are readable, deterministic representations of
the session, not guaranteed native session files. Use `HANDOFF.md`, `AGENTS.md`,
and the target-shaped exports to seed a fresh session in the destination tool.

For Codex and Claude Code, native-shaped copies are generated under
`exports/native/`. Claude exports validate message envelopes, parent chains,
and tool-call/result pairing before writing. Missing results and unsupported
content are explicitly labeled; the original data stays in the canonical archive.
Codex exports include model-visible user messages and structured tool records.
Qualified tool identities and search definitions are preserved. Inline PNG, JPEG,
GIF, and WebP images must decode locally within size and memory limits before
being included; invalid or unsupported images become omission notices.

When no replayable content survives, migration succeeds with archival exports and
handoff documents, without creating an empty native session. `audit/ci-gate.json`
records native export paths from the current run, or `null` for an archival-only
target; files from earlier runs do not count toward validation.

Installation into an agent's session store is explicitly opt-in. New session files
are created exclusively with private permissions; existing files are not overwritten.
Repeat installs reuse only compatible exports for the same history and project:


```bash
agent-airlift demo \
  --session examples/sessions/claude-code-realistic.jsonl \
  --project examples/projects/tiny-rust-cli \
  --out ./airlift-out \
  --source claude-code \
  --targets codex \
  --provider-health none \
  --native-install
```

Compacted or rolled-back Codex records remain in the audit archive but are excluded
from active handoffs and native replay. Import diagnostics report malformed control
records and unsupported content. Plaintext legacy compactions use their surviving
summary. Surviving summaries and developer context are included in replay and
preserved in full in handoff documents; encrypted content remains opaque and is
never reconstructed.

Claude plugin discovery verifies the recorded project directory before selecting
the newest transcript. Sessions with missing or conflicting directory metadata
can still be supplied explicitly with `--session`.

Native output is checked locally, without launching or contacting the destination
agent. Migration does not count tokens through a remote API or automatically shorten
the surviving conversation. Large histories may exceed the destination's context
window; native resume compatibility depends on the installed agent version.

## FAQ

### Does Agent Airlift call AI APIs?

No. The migration pipeline is deterministic and local. It converts observable
session data and project context; it does not summarize with an LLM.

### Does it upload to Box, Apify, or another external service?

No. Box upload and Apify scraping were removed. Live provider health reads
MarginLab's public status feed when requested, but migration artifacts stay local.

### Is this native resume?

Not by default. The main output is a deterministic handoff bundle. Native-shaped
Codex and Claude Code session files are available with `--native-install`, but
the portable contract is the handoff bundle.

### What gets dropped?

Dropped or unmapped fields are listed in `audit/dropped-fields.json`. The CI gate
fails if accounting is unbalanced or if exports do not match the canonical
sidecars.

### Why not copy-paste the last prompt?

Copy-paste loses provenance, tool calls, file context, decisions, warnings, and
loss accounting. Agent Airlift creates an auditable bundle that the next agent
can inspect before continuing.

### What if provider health is unavailable?

Agent Airlift uses the last cached MarginLab response. With no cache the status
is `unknown`, never a stand-in verdict. Use `--provider-health none` for explicit
manual transfers. Health failures do not require any upload or external dependency.

## Launch Prep

The launch checklist and draft copy live in [`LAUNCH.md`](LAUNCH.md). Do not
drive traffic until the README, demo recording, install path, and FAQ are all
current.

## Development

```bash
cargo test
```

Useful local checks:

```bash
git diff --check
rustfmt --check src/*.rs tests/*.rs
```
