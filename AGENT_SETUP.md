# Annona Agent Setup Playbook

Deterministic onboarding steps for AI coding agents. All commands output JSON.

## 1. Install and Verify

```bash
./install.sh
annona doctor
```

`install.sh` runs `cargo build --release`, installs `annona` into `~/.local/bin`, and links `annona-mcp` and `annona-daemon` to it.

## 2. Register MCP Server

```bash
annona setup-mcp --client generic
```

Verify stdio handshake:

```bash
printf '{"jsonrpc":"2.0","id":1,"method":"tools/list"}\n' | annona-mcp
```

Expected: 5 tools (`annona_status`, `annona_route`, `annona_history`, `annona_anchor`, `annona_probe`).

## 3. Recommended Agent Workflow (3 Automatic Operating Modes)

1. Call `annona_status` or `annona_route(task_kind=...)` before dispatching subagents so you self-select the active `operating_mode`:
   - **`BURN`:** Keep at least `subagent_policy.min_subagents` (`10` in `ACCELERATE`, `20` in `SURGE`) active parallel subagents (**no upper cap**) on real backlog value (tests, audits, benchmarks, refactors) to burn accumulated weekly surplus toward `<=10%` left.
   - **`STANDARD`:** No subagent count limit (`min_subagents: null`, `max_subagents: null`); size delegation naturally for the task.
   - **`ECONOMY`:** Cap metered `CONSERVE` pools at `max_subagents: 5` (`0` and `can_dispatch: false` on `COOLDOWN` or uncalibrated `OBSERVE_ONLY`), consolidate multiple related steps into fewer subagents (`consolidate_tasks: true`) to minimize repeated context overhead, and offload work to `offload_to_pool` (or `recommended` from `annona_route`) whenever another provider has `BURN` or `STANDARD` headroom.
   - Before a large swarm, read `minutes_to_5h_cap` and `swarm_split`: Annona already switches a pool to `ECONOMY` when its 5-hour window projects `90%` within 20 minutes. When `swarm_split` is present, spread subagents across its pools in the given `weight_pct` proportions (advisory).
2. Never invent fake busywork — spend `BURN` surplus only on useful project progress.
3. Respect `COOLDOWN` and `wait_seconds` when a 5-hour or weekly window approaches saturation.
