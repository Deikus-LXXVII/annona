# Annona

Subscription quota pacing governor, task-aware provider router, Prometheus exporter, and MCP server for AI coding agents.

Annona tracks weekly and 5-hour subscription pools across Claude Code, Antigravity (Gemini and third-party Claude/GPT pools), Cursor/Grok, OpenCode, and optional Colab compute units — using only official CLIs and local read-only usage caches so host apps update cleanly without patching or scraping private endpoints.

> **Disclaimer:** Annona is an independent open-source project under the MIT License. It is not affiliated with, sponsored by, or endorsed by Anthropic, Google LLC, Cursor, xAI, or T3. All product names are trademarks of their respective owners.

## Why Annona

Paid AI coding subscriptions reset on rolling 5-hour and weekly cycles. Leaving 50–70% unused at weekly reset wastes paid capacity, while spiking a 5-hour window causes mid-task pauses. Annona computes each pool's ideal pace toward `<=10%` remaining at weekly reset (`90%` used target) and classifies every pool into **3 automatic operating modes** over MCP, CLI, HTTP JSON, and Prometheus `/metrics`:

1. **`BURN`** (`SURGE` / `ACCELERATE`): Weekly headroom is accumulating. Agents enforce a **minimum active subagent floor** (`min_subagents: 10` in `ACCELERATE`, `20` in `SURGE`, **no upper cap**) across useful backlog work (audits, tests, refactors, swarms) to burn surplus before reset.
2. **`STANDARD`** (`ON_PACE`): Usage tracks the weekly schedule. **No subagent count limit** (`min_subagents: null`, `max_subagents: null`); agents size delegation naturally for the task.
3. **`ECONOMY`** (`CONSERVE` / `COOLDOWN` / `OBSERVE_ONLY`): Quota is tight, saturated, or uncalibrated. Agents cap active metered `CONSERVE` pools at **5** (`max_subagents: 5`), pause dispatch (`max_subagents: 0`, `can_dispatch: false`) on `COOLDOWN` and uncalibrated `OBSERVE_ONLY`, **consolidate larger chunks of work into fewer subagents** to save context overhead, and **automatically offload tasks to another provider pool** that still has `BURN` or `STANDARD` headroom.

## Data Sources (100% Update-Safe)

- **Claude Code:** official `claude-quota` CLI (`status --json` and cooldown-gated `probe --json`).
- **Antigravity (Gemini + 3P Claude/GPT):** official `agy usage --json` (zero tokens consumed).
- **Cursor / Grok Build:** local read-only T3 Code usage summary cache plus optional manual calibration anchors (`annona anchor`).
- **OpenCode:** official `opencode stats --days 7 --json`.
- **Google Colab (optional):** local `fornax-daemon` `/api/overview`.

## Quick Start

Requires Python 3.11+.

```bash
git clone https://github.com/Deikus-LXXVII/annona.git
cd annona
./install.sh
annona status --refresh
annona route --task-kind code
```

Start the dashboard/telemetry daemon (`127.0.0.1:8766`):

```bash
annona serve
```

## HTTP API & Dashboards

- `GET /health` — daemon version and uptime
- `GET /api/status?refresh=0|1` — all quota pools, pacing gaps, projections, and modes
- `GET /api/route?task_kind=code&urgency=normal` — ranked provider/pool recommendation
- `GET /api/history?pool_id=claude&hours=168` — historical weekly burn trajectory
- `GET /metrics` — Prometheus exposition format
- `POST /api/probe` — cooldown-protected live refresh (`{"provider":"all"}`)
- `POST /api/anchor` — set manual anchor (`{"pool_id":"cursor-grok","used_pct":40,"resets_at":"2026-12-14T08:00:00Z"}`)

Non-loopback binds refuse to start without `ANNONA_TOKEN` (unless `ANNONA_ALLOW_UNAUTH_REMOTE=1` is set).

## Agent Integration (MCP)

```bash
annona setup-mcp --client generic   # or --client claude | --client codex
```

Exposes 5 strict-schema MCP tools (`additionalProperties: false`): `annona_status`, `annona_route`, `annona_history`, `annona_anchor`, `annona_probe`.
