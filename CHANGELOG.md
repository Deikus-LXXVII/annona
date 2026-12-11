# Changelog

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
