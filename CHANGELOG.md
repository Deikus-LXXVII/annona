# Changelog

## Unreleased

- The `claude` pool routes to Claude Opus 5.6 and Sonnet 5.6. Google Antigravity still offers only 5.5, so `antigravity-3p` serves the same roles with `claude-opus-5-5` and `claude-sonnet-5-5` as best-fit models. The pool registry lists these pairs in `model_equivalents`.
- `high` and `critical` work prefers the current release: a best-fit pool that serves an equivalent older release ranks after every other dispatchable best-fit pool, also when `claude` is in `CONSERVE`. `antigravity-3p` then acts as the fallback, and takes the work when the other best-fit pools cannot dispatch. `normal` work still follows quota headroom.
- An `available_models` list that names only the 5.5 releases now limits a Claude route to `antigravity-3p`.

## 1.2.0

- A client that connects while the handler cap is full now reliably reads the `503 too many connections` reply over TCP and the Unix socket, also on Linux. The daemon used to write the 503 on the accept thread and close the socket with the client's request still unread, which on Linux resets the connection and could discard the reply.
- Rejections run on one `annona-rejection` thread behind a bounded queue of 32 connections. The accept loop only hands the connection over with `try_send` and never waits; when the queue is full the connection is dropped without a reply. The worker writes the 503 (500 ms write timeout), shuts down the write side, then reads and discards up to 64 KiB of the request for at most 250 ms before it closes, so a slow client delays only other rejected clients and never an accept.
- The `annona` CLI and MCP socket client now ignore a connection reset after the reply only when the bytes received equal the reply's `Content-Length`. A reset after a partial body is returned as an error instead of being parsed.
- New MCP tools `annona_plan` and `annona_reserve`, with `POST /api/plan` and `POST /api/reserve`. `annona_plan` routes a batch of tasks and answers `start_now`, `queue`, or `combine` per task. Each `start_now` creates a 30-minute reservation keyed by the assignment `route_id`, so agents that run at once share pool concurrency limits (`antigravity-gemini` 3, other pools their mode `max_subagents`) and run one `heavy_build` per host. `annona_reserve` confirms, heartbeats, or releases a reservation; repeating `confirm` or `release` is safe. Expired reservations are swept on every plan, reserve, and route call.
- New `reservations` table. Plans run in one `BEGIN IMMEDIATE` transaction on the shared SQLite file and also work when the daemon is down.
- `annona_plan` bodies up to the worst case of its field limits (50 tasks, 64 `available_models`) are accepted by the daemon, and a rejected body now reaches the client as an error instead of a silent fallback to the database. Host names are trimmed and lower-cased. A rejected `confirm` or `heartbeat` keeps the expiry sweep it made. The plan request is validated before the overview is polled.
- The MCP server now lists 7 tools.
- `annona_route`, `GET /api/route`, and `annona route` now return an `assignment` object that an orchestrator can dispatch as-is: `route_id`, `decision` (`dispatch`, `wait`, `unavailable`), `target` (`pool_id`, `driver_kind`, `provider_instance_id`, `model`, `options`), `skill`, `fallback`, `reason`, `wait_seconds`, `snapshot_age_sec`, and `stale`.
- New optional inputs: `author_family`, `available_models`, and `require_independent_review` (defaults to `true` for the `review` role). Independent review drops every pool whose model family matches the author, so a Claude author never gets a Claude or `antigravity-3p` Claude model as reviewer.
- Independent review applies to every role whose `task_kind` is `review` (`review`, `thermos`, `interrogate`), not only `review`. `require_independent_review` overrides it either way.
- A static pool registry maps each pool to its T3 Code driver, provider instance, dispatchable models, and effort option. A pool of the same model family as the role's primary model must carry a recommended model: `antigravity-3p` no longer serves Fable roles.
- One rule decides which models a role may dispatch (`allowed_models`). `normal` work may use every model a pool registers; a model outside the role's recommendation is reported as `model_substituted`. `high` and `critical` work may use only the role's `recommended_models`, plus the `review` role's models when the role has `task_kind` `review` and independent review applies. A pool is eligible for `high` and `critical` work only if it carries at least one allowed model that passes `available_models` and the author-family filter; no `default_model` fallback and no other registered model applies, whichever pools remain. When no pool qualifies the route answers `unavailable` with `primary_model_unavailable`; a qualifying pool that is only blocked gives `wait`. `model_substituted` is no longer reported for `high` and `critical` work. This replaces the earlier per-pool carry flags, which still let `gemini-4-hydrogen` and `gemini-4-carbon` dispatch for `thermos`, `bug-fix`, `swarm`, and `general` work.
- Because pools without an allowed model are no longer candidates for `high` and `critical` work, `offload_suppressed` is set for that work only when an eligible lower-fit pool has surplus.
- A `quality_hold` now waits for the best-fit pool with the soonest known recovery. A pool whose reset time is unknown ranks after every pool with a known one, and `reset_unknown` (300 s) applies only when no best-fit pool has a known recovery.
- For `high` and `critical` work the `fallback` target must have the same `model_fit` as the primary, so a lower-fit primary can still carry a lower-fit fallback.
- `swarm_split` now covers only role-eligible pools; `swarm_split_global` keeps the all-pool split when it differs.
- Routes add `observed_outcomes` per candidate and the `outcome_tiebreak` reason when `ANNONA_TABULARIUM_URL` points at a Tabularium server that serves `/analytics/routing`. A daemon background thread refreshes the cache; routing, probe and anchor never wait on Tabularium. Stopping the daemon joins that thread within the 5 s fetch bound. Quality rates use `accepted + rework_required + rejected` as the denominator and need 10 such samples; infrastructure failures and `unknown` tasks stay out of them and `infra_failure_rate` is reported separately. Outcomes only break ties between equal candidates, never for `high` or `critical` importance, and a swapped primary gets its offload reason, guidance and subagent policy rebuilt.
- Every route decision is stored in the new `route_decisions` table with the same 35-day retention as snapshots.
- `routing_guidance` for a quality hold with an unknown reset now says `recovery time unknown` instead of `0s until recovery`.
- Daemon requests: a `POST` whose `Content-Length` exceeds the route limit gets `400` at once without reading the body. The earlier drain let a client hold a handler thread for 30 s per read; now the daemon sends the reply, closes its write side, and discards at most 4 MiB for at most 0.5 s so the client still sees the `400` instead of a connection reset. The whole request head and body must arrive within 10 seconds, else `408`. At most 64 connections are handled at once; more get `503`.
- The trusted Unix socket has its own pool of 64 handlers, so idle TCP clients can no longer make local `annona-mcp` calls get `503`. A configured request deadline above 30 s is no longer cut at 30 s: a timed-out read answers `408` only after the deadline has passed. After a `400` the daemon waits for the client's unread body only when body bytes remain, and discards at most the declared length. `annona serve --port 0` now prints the port it bound.
- A `high` or `critical` role that is not a review role, with `require_independent_review` on and an `author_family` that matches its only allowed family, now reports `independent_review_excludes_all` instead of `primary_model_unavailable`.

## 1.1.0

- Added `pstack 0.9.185` role-based routing (`role`: `feature`, `refactoring`, `bug-fix`, `perf-issue`, `hillclimb`, `judgment`, `strongest-judgment`, `thermos`, `no-comments`, `swarm`, `arena`, `interrogate`, `review`, `research`, `general`) alongside backward-compatible `task_kind` and `urgency` across `annona_route` (MCP), `/api/route` (HTTP), and `annona route` (CLI).
- Added explicit `importance` (`normal`, `high`, `critical`) with quality-first routing: high and critical tasks stay on their best-fit model family (for example, Claude / `antigravity-3p` for critical code, bug fixes, and architecture) even in `ECONOMY` (`offload_suppressed: true`), and hold on `COOLDOWN` (`quality_hold: true`) instead of downgrading to a lower-fit surplus pool.
- Aligned `subagent_policy` across route top-level, `recommended`, and `candidates` entries on quality-priority routes so lower-fit offload targets are never suggested for elevated-importance tasks.

## 1.0.0

- Rewrote Annona as a single pure-Rust multi-call binary. The name it is started under selects the role: `annona` (CLI), `annona-mcp` (stdio MCP server), `annona-daemon` (HTTP/Prometheus daemon).
- Kept full parity with 0.1.0: SQLite schema (`pool_snapshots`, `anchors`, `probe_log`, `latest_state`), WAL mode, `0700` data directory and `0600` database permissions, atomic `claim_probe`/`restore_probe`, the BURN/STANDARD/ECONOMY governor, task routing and offload, collectors, Prometheus metrics, HTTP routes, and the five strict MCP tools.
- The T3 usage summary cache now invalidates at local midnight in the summary's own time zone.
- `annona update` builds from the verified release tag with `cargo` instead of reinstalling a Python package.
- Added a 5-hour burn-rate guard: `five_hour_burn_pct_per_hour` and `minutes_to_5h_cap` per pool, and an automatic `CONSERVE`/`ECONOMY` switch when a pool at `55%` or more projects `90%` within 20 minutes.
- Added an advisory `swarm_split` (`pool_id -> weight_pct`) to `annona_status` and `annona_route` when several pools are in `BURN`.
- `annona-daemon` now listens on a `0600` Unix socket `daemon.sock` in the data directory; `annona-mcp` prefers it for status, route, and history and falls back to direct SQLite when the daemon is offline.
- Added a tag-triggered release workflow that publishes `macos-aarch64` and `linux-x86_64` tarballs with `sha256sums.txt`.
- Removed the Python package, `pyproject.toml`, and the Python test suite. CI now runs `cargo test`, `cargo clippy -- -D warnings`, a release build, and `bash -n install.sh`.

## 0.1.0

- Initial public MIT release of **Annona**.
- ToS-safe, update-safe collectors for Claude Code (`claude-quota`), Antigravity Gemini & 3P Claude/GPT (`agy usage --json`), Cursor/Grok local T3 Code usage caches + manual anchors, OpenCode (`opencode stats --days 7 --json`), and optional Fornax Colab CU companion view.
- Weekly pacing governor targeting `<=10%` remaining at weekly reset with 5-hour anti-throttle guard (`SURGE`, `ACCELERATE`, `ON_PACE`, `CONSERVE`, `COOLDOWN`), burn-rate projections, and task-aware provider routing.
- Hardened dual-bind HTTP/JSON/Prometheus daemon (`annona-daemon`), strict 5-tool MCP server (`annona-mcp`), unified CLI (`annona`), and tag-verified GitHub Releases self-updater.
