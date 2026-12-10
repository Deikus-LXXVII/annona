# Changelog

## 0.1.0

- Initial public MIT release of **Annona**.
- ToS-safe, update-safe collectors for Claude Code (`claude-quota`), Antigravity Gemini & 3P Claude/GPT (`agy usage --json`), Cursor/Grok local T3 Code usage caches + manual anchors, OpenCode (`opencode stats --days 7 --json`), and optional Fornax Colab CU companion view.
- Weekly pacing governor targeting `<=10%` remaining at weekly reset with 5-hour anti-throttle guard (`SURGE`, `ACCELERATE`, `ON_PACE`, `CONSERVE`, `COOLDOWN`), burn-rate projections, and task-aware provider routing.
- Hardened dual-bind HTTP/JSON/Prometheus daemon (`annona-daemon`), strict 5-tool MCP server (`annona-mcp`), unified CLI (`annona`), and tag-verified GitHub Releases self-updater.
