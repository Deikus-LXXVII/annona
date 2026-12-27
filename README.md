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

- **Claude Code:** official `claude-quota` CLI (`status --json` and cooldown-gated `probe --json`). `status` only reads the last observation, so the daemon runs `probe` itself when Claude was used within the last `ANNONA_CLAUDE_REFRESH_SEC` (default 900, `0` turns it off), the observation is older than that, and the use is later than the observation and the end of the last known 5-hour window. The use time is the optional `last_used_at` field of `status`.
- **Antigravity (Gemini + 3P Claude/GPT):** official `agy usage --json` (zero tokens consumed).
- **Cursor / Grok Build:** local read-only T3 Code usage summary cache plus optional manual calibration anchors (`annona anchor`).
- **OpenCode:** official `opencode stats --days 7 --json`.
- **Google Colab (optional):** local `fornax-daemon` `/api/overview`.
- **Delegation outcomes (optional):** Tabularium `/analytics/routing` via `ANNONA_TABULARIUM_URL`.

## Quick Start

Requires a stable Rust toolchain (`cargo`). The result is one native binary, `annona`, with no runtime dependencies.

```bash
git clone https://github.com/Deikus-LXXVII/annona.git
cd annona
./install.sh
annona status --refresh
annona route --task-kind code
annona route --role bug-fix --importance critical
```

`install.sh` builds `target/release/annona`, installs it to `~/.local/bin/annona`, links `annona-mcp` and `annona-daemon` to it, and runs `annona doctor`. The binary picks its role from the name it is started under: `annona-mcp` runs the stdio MCP server, `annona-daemon` runs the HTTP/Prometheus daemon, and `annona` runs the CLI.

Start the dashboard/telemetry daemon (`127.0.0.1:8766`):

```bash
annona serve
```

## HTTP API & Dashboards

- `GET /health` — daemon version and uptime
- `GET /api/status?refresh=0|1` — all quota pools, pacing gaps, projections, and modes
- `GET /api/route?task_kind=code&role=bug-fix&importance=high&urgency=normal` — quality-first provider/pool recommendation (`role` and `importance` are optional; unknown values return `400`)
- `GET /api/history?pool_id=claude&hours=168` — historical weekly burn trajectory
- `GET /metrics` — Prometheus exposition format
- `POST /api/plan` — plan a batch of tasks and reserve slots (see Plans and reservations)
- `POST /api/reserve` — `{"action":"confirm|heartbeat|release","assignment_id":"rt_..."}`; unknown id returns `404`; `confirm` or `heartbeat` on a released or expired reservation returns `409`; `release` on a released or expired reservation returns `200` with its final state
- `POST /api/probe` — cooldown-protected live refresh (`{"provider":"all"}`)
- `POST /api/anchor` — set manual anchor (`{"pool_id":"cursor-grok","used_pct":40,"resets_at":"2026-12-14T08:00:00Z"}`)

Non-loopback binds refuse to start without `ANNONA_TOKEN` (unless `ANNONA_ALLOW_UNAUTH_REMOTE=1` is set). On macOS, `ANNONA_USE_KEYCHAIN=1` reads the token from the Keychain item `annona-token`. `ANNONA_HOST` accepts a comma-separated list of IPv4 and IPv6 addresses, and `ANNONA_PORT` defaults to `8766`.

The daemon bounds slow or hostile clients. A request head plus body must arrive within 10 seconds in total (not per read); a slower client gets `408` and the connection closes. A `POST` whose `Content-Length` exceeds the route limit (16 KiB, or the worst-case plan size for `/api/plan`) gets `400` immediately without reading the body. After the reply the daemon closes its write side and discards at most 4 MiB for at most 0.5 seconds, so the client still receives the `400` instead of a connection reset. At most 64 TCP connections are handled at once; more get `503` and close. The Unix socket has its own 64 handlers, so TCP clients cannot starve local `annona-mcp` calls. The daemon waits for unread body bytes only when some remain, and discards at most the declared length.

### 1Password

`ANNONA_TOKEN`, `FORNAX_TOKEN`, and `TABULARIUM_TOKEN` accept a 1Password secret reference (`op://vault/item/field`) instead of the secret itself. The reference can also live in `~/.config/annona/secrets.env`, which the daemon, the CLI, and the MCP server all read:

```bash
ANNONA_TOKEN=op://Private/annona/credential
FORNAX_TOKEN=op://Private/fornax/credential
TABULARIUM_TOKEN=op://Private/tabularium/credential
ANNONA_OP_BIN=op
```

- An environment variable wins over the file. The file accepts only `op://` references; a plain value there is an error, so no secret is stored in it.
- `ANNONA_OP_BIN` names the `op` binary or a wrapper that signs in with a service account (default `op`). `ANNONA_SECRETS_FILE` moves the file.
- A value is cached in memory for 1 hour and a failed read for 5 minutes, because 1Password limits service account requests per day. If a later read fails, the last value stays in use. Requests to other services use a rotated token after at most 1 hour. A server checks its own clients against the token it read at start, so restart it after a rotation.
- When a reference is set and cannot be read, a server refuses to start, also on loopback, and the macOS Keychain is not used as a fallback. Without a reference the Keychain lookup works as before.

## pstack roles and quality-first routing

`annona_route`, `annona route --role`, and `GET /api/route?role=` route by pstack 1.0.0 role. Each role names a pstack model, a set of best-fit pools, and a default importance. Without `role`, `task_kind` picks one: `code` -> `feature`, `architecture` -> `strongest-judgment`, `review` -> `review`, `research` -> `research`, anything else -> `general`.

| Role | Task kind | Tier / model | Best-fit pools | Default importance |
| --- | --- | --- | --- | --- |
| `feature`, `refactoring`, `no-comments` | code | worker / sonnet (`claude-sonnet-5-6` `high` = `gemini-helium` `xhigh`) | claude, antigravity-3p, antigravity-gemini | normal |
| `bug-fix`, `perf-issue`, `hillclimb` | code | default / opus | claude, antigravity-3p | high |
| `judgment` | architecture | default / opus | claude, antigravity-3p | high |
| `strongest-judgment` | architecture | strongest / fable | claude, antigravity-3p | critical |
| `thermos` | review | default / opus | claude, antigravity-3p | high |
| `swarm` | general | worker / sonnet (`claude-sonnet-5-6`, `gemini-helium`, `gemini-4-neon`) | all four pools | normal |
| `arena`, `interrogate` | general, review | panel / panel (includes `gemini-helium`) | all four pools | high |
| `review` | review | cross-provider / grok (`grok-4.7`, `gemini-4-neon`, `gemini-helium`, `claude-sonnet-5-6`) | cursor-grok, antigravity-gemini, claude, antigravity-3p | normal |
| `research` | research | cross-provider / grok (`grok-4.7`, `gemini-4-neon`, `gemini-helium`, `claude-sonnet-5-6`) | cursor-grok, antigravity-gemini | normal |
| `general` | general | balanced / sonnet (`claude-sonnet-5-6`, `gemini-helium`, `gemini-4-neon`) | claude, antigravity-gemini, antigravity-3p, cursor-grok | normal |

The table names the models of the `claude` pool. `antigravity-3p` serves the same roles with its equivalent releases, `claude-opus-5-5` and `claude-sonnet-5-5`.

`importance` is `normal`, `high`, or `critical`. A caller value wins; otherwise the role default applies, and `urgency=high` lifts a `normal` default to `high`.

- **`normal`** work follows quota headroom across every pool the role allows, so routine work offloads to a surplus pool (`offloaded_from`, `offload_reason`).
- **`high` and `critical`** work (`quality_priority: true`) stays on the role's best-fit pools even in `CONSERVE`/`ECONOMY`. Another best-fit pool with better headroom (`antigravity-gemini` with `gemini-helium` at `xhigh` for Sonnet-tier roles) is used first. A best-fit pool that serves an equivalent older release (`antigravity-3p` with Claude 5.5) ranks after every other dispatchable best-fit pool, whatever its headroom, and is never an offload target for this work; exact mode-and-gap ties still prefer `claude` because `antigravity-gemini` carries a 3-slot concurrency cap. Annona never offloads it to a lower-fit pool that has surplus, and it sets `offload_suppressed` with a reason. When every best-fit pool is in `COOLDOWN`, the route holds on the one that recovers first (`quality_hold: true`, `can_dispatch: false`, `wait_seconds`) and lists lower-fit pools only as `model_fit: "fallback"` alternatives. When no best-fit pool is dispatchable or recovering, it falls back to the best dispatchable pool. Only pools that carry a model the role may use at this importance are candidates (see `assignment` below), so a pool of another family with surplus quota never appears for work it cannot run. An unknown recovery time is reported as `recovery time unknown`, not as `0s`.
- Every candidate carries `model_fit` (`best_fit` or `fallback`). Compact `annona_route` output adds `routing_guidance` whenever a hold or suppression applies.

## Rate-limit guard and swarm split

- **5-hour burn guard.** Annona measures the recent 5-hour window burn rate from stored snapshots (`five_hour_burn_pct_per_hour`, last 45 minutes, same 5-hour cycle) and reports `minutes_to_5h_cap` (time to `90%`). When a pool is at `55%` or more of its 5-hour window and projects `90%` within 20 minutes, it switches to `CONSERVE`/`ECONOMY` (`max_subagents: 5`) before a large swarm triggers a hard cooldown.
- **`assignment`.** Every route returns a ready-to-dispatch `assignment`: `route_id` (`rt_` plus 26 lowercase time-sortable characters), `decision` (`dispatch`, `wait`, `unavailable`), `target` (`pool_id`, `driver_kind`, `provider_instance_id`, `model`, `options`), `skill`, `fallback` (same shape as `target`), `reason`, `wait_seconds`, `snapshot_age_sec`, and `stale` (older than 10 minutes, or a quota reset passed since the snapshot). Optional inputs: `author_family`, `available_models`, and `require_independent_review` (default `true` for every role with `task_kind` `review`: `review`, `thermos`, `interrogate`). `author_family` accepts `claude`, `gemini`, `grok`, `gpt`, vendor names (`anthropic`, `google`, `xai`, `openai`, `codex`), a model id, or an unambiguous driver kind or provider id; any other value is rejected (MCP error, HTTP 400, CLI error). Independent review drops every pool whose family equals `author_family`. `available_models` limits targets to models the caller can dispatch. One rule picks the models a role may use (`allowed_models`): `normal` work may use every model a pool registers (role-recommended models come first; any other model gets `reason: model_substituted`). `high` and `critical` work may use only the role's recommended models and their pool equivalents (`model_equivalents`), plus the `review` role's models (`grok-4.7`, `gemini-4-neon`, `gemini-helium`, `claude-sonnet-5-6`) when the role has `task_kind` `review` and independent review applies, so cross-provider review stays possible. `gemini-helium` emits `{"thought_level": "xhigh"}` on `antigravity-gemini`, while other Antigravity models default to `"high"`. On `claude`, `claude-opus-5-6` emits `{"effort": "medium"}` for `normal` and `high` work and `{"effort": "high"}` for `critical` work; every other Claude model emits `"high"`. A pool is eligible for `high` and `critical` work only if it carries at least one allowed model that is also in `available_models` and outside the author family; no default model and no other registered model stands in. If no pool qualifies the decision is `unavailable` with `primary_model_unavailable`; if a qualifying pool is only blocked, the decision is `wait`. `model_substituted` is never reported for `high` and `critical` work. For `high` and `critical` work the `fallback` target must have the same `model_fit` as the primary. When every eligible pool is blocked, the decision is `wait` with the shortest positive `wait_seconds` (`all_pools_blocked`). A `quality_hold` waits for the best-fit pool with the soonest known recovery; a pool with an unknown reset ranks after every pool with a known one, and only when no best-fit pool has a known recovery does the decision wait 300 s (`reset_unknown`). `unavailable` means no pool is eligible or observed. Each decision is stored in the `route_decisions` table for 35 days.
- **`observed_outcomes`.** With `ANNONA_TABULARIUM_URL` set (for example `http://127.0.0.1:8742`), a background thread of the daemon fetches `/analytics/routing?since_days=30` from Tabularium at most every 6 hours (token from `TABULARIUM_TOKEN` or the Keychain item `tabularium-token`, never logged; 5 s total fetch timeout with 2 s connect and 3 s read limits, 15 minutes between failed attempts measured on a monotonic clock, a cache that cannot be parsed counts as stale) and caches the aggregate counts in SQLite. `annona_route`, `annona_probe`, `annona_anchor` and the CLI never call Tabularium; routing reads only the cache, and a cache older than 12 h is ignored. Each candidate whose role, provider and model have samples carries `observed_outcomes`: `n` (all tasks), `quality_samples` (`accepted + rework_required + rejected`), `acceptance_rate`, `rework_rate` and `rejection_rate` (each over `quality_samples`), and `infra_failure_rate` (infrastructure failures over `quality_samples` plus infrastructure failures, reported separately and never used as quality). `unknown` tasks and infrastructure failures are excluded from every quality rate. The numbers are a tie-breaker only: when the primary and another candidate have equal `model_fit`, `mode`, `operating_mode`, `can_dispatch` and model substitution, both have `quality_samples >= 10`, and the other candidate's acceptance rate is at least 0.05 higher, it becomes primary, the route (`recommended`, `offloaded_from`, `offload_reason`, `routing_guidance`, `subagent_policy`, `operating_mode`) is rebuilt for the new primary, and the reason is `outcome_tiebreak`. `high` and `critical` importance, quality holds, ineligible pools and failed or stale fetches never change the routing. Roles match when the delegated brief starts with `Route: <route_id> role=<annona role> task_kind=<kind>` (Tabularium reads the first 3 non-empty lines), and a follow-up brief marks rework with `Rework-of: <route_id>` and a parent rejects with a `Discarding <route_id>` or `Rejected <route_id>:` line.
- **`swarm_split`.** When two or more pools are in `BURN` and can dispatch, `annona_status` (`summary.swarm_split`) and `annona_route` return an advisory map `pool_id -> weight_pct`, proportional to `(100 - five_hour_used_pct) * max(1, gap_pct)`, so an orchestrator can spread a large swarm across pools.

## Plans and reservations

Several agents that run at once must not exceed a provider's concurrency limit or start heavy builds on one host together. `annona_plan` routes a batch of tasks and hands out short-lived reservations. All callers share one ledger in SQLite, so a second agent sees the slots the first agent took.

```json
{"tasks": [{"key": "build-x", "role": "feature", "resource_class": "heavy_build", "host": "usa-vps"},
           {"key": "review-x", "role": "review", "author_family": "claude"}],
 "available_models": ["claude-sonnet-5-6", "gemini-4-neon", "grok-4.7"]}
```

Task fields: `key` (required, unique in the batch), `role`, `importance`, `task_kind`, `author_family`, `resource_class` (`subagent` default, or `heavy_build`), `host` (default `local`; trimmed and compared in lower case). A plan holds 1 to 50 tasks, each text field at most 100 characters, `available_models` at most 64 entries; `POST /api/plan` accepts bodies up to the worst case of those limits and answers `400` above it. The answer holds `plan` (one entry per task), `active_counts` (planned plus active reservations per pool), `limits` (per pool, `null` = no cap), and `heavy_builds`.

Each plan entry has `key`, `decision`, `reason`, and `assignment` (the same object as `annona_route`, with `route_id`):

- `start_now` — a slot is reserved. `reservation_expires_at` says when it lapses. `assignment.route_id` is the reservation id.
- `combine` — the pool is full and the task is routine (`importance` `normal`, `subagent`). `combine_with` names the earlier task in the batch with the same role and pool that should absorb it. No slot is reserved.
- `queue` — no slot now. `reason` is `pool_limit`, `host_heavy_build_limit`, `assignment_wait`, or `assignment_unavailable`. Plan again later.

Limits: `antigravity-gemini` allows 3 at once (the Neon rule). Every other pool allows its mode `max_subagents` (`null` in `BURN` and `STANDARD`). A pool with both takes the smaller. A `heavy_build` task also counts against its pool, and a host runs one `heavy_build` at a time.

`annona_reserve` (`action`, `assignment_id`) moves a reservation through `planned -> active -> released`. `confirm` activates it, `heartbeat` extends the lease, `release` frees the slot. A reservation lasts 30 minutes from its last confirm or heartbeat; after that it is `expired`, frees its slot, and can no longer be confirmed or extended. Repeating `confirm` or `release` returns the same state. `confirm` or `heartbeat` on a released or expired reservation fails with `409`, and the expiry of other reservations found during that call is still saved. Expired reservations are swept on every plan, reserve, and route call, so no background timer runs. Both tools work directly on the database when the daemon is offline, and each plan runs in one `BEGIN IMMEDIATE` transaction so two agents cannot take the last slot.

## Local Unix socket

`annona-daemon` also listens on `$ANNONA_DATA_DIR/daemon.sock` (default `~/.local/share/annona/daemon.sock`, mode `0600`, stale socket replaced on start, removed on shutdown). The socket needs no bearer token because only the owning user can open it. `annona-mcp` uses the socket for `annona_status`, `annona_route`, `annona_plan`, `annona_reserve`, and `annona_history`, so it does not open SQLite in every MCP process, and it falls back to direct SQLite access when the daemon is offline. `annona_probe` and `annona_anchor` always run directly.

## Development

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
```

The SQLite state lives in `~/.local/share/annona/state.sqlite` (`ANNONA_DATA_DIR` overrides it). The schema is unchanged from the 0.1 Python release, so an existing database keeps working.

## Agent Integration (MCP)

```bash
annona setup-mcp --client generic   # or --client claude | --client codex
```

Exposes 7 strict-schema MCP tools (`additionalProperties: false`): `annona_status`, `annona_route`, `annona_plan`, `annona_reserve`, `annona_history`, `annona_anchor`, `annona_probe`.
