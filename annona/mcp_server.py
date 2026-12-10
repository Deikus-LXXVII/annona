"""Strict stdio MCP server exposing subscription quota pacing and provider routing to coding agents."""

import json
import math
import sys
import time

from annona import __version__

SERVER_INFO = {"name": "annona", "version": __version__}
DEFAULT_PROTOCOL_VERSION = "2024-11-05"
TASK_KINDS = ["architecture", "code", "general", "research", "review"]

TOOLS = [
    {
        "name": "annona_status",
        "description": "Compact subscription quotas, weekly pace to <=10% left, 3 modes (BURN/STANDARD/ECONOMY), offload targets, and Colab CU.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "refresh": {"type": "boolean", "default": False},
                "verbose": {"type": "boolean", "default": False},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "annona_route",
        "description": "Recommend best pool, BURN/STANDARD/ECONOMY mode, subagent bounds, and cross-provider offload for a task kind.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "task_kind": {"type": "string", "enum": list(TASK_KINDS), "default": "general"},
                "urgency": {"type": "string", "enum": ["normal", "high"], "default": "normal"},
                "refresh": {"type": "boolean", "default": False},
                "verbose": {"type": "boolean", "default": False},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "annona_history",
        "description": "Historical weekly quota snapshots for a pool.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "pool_id": {"type": "string", "default": ""},
                "hours": {"type": "integer", "default": 168, "minimum": 1, "maximum": 840},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "annona_anchor",
        "description": "Set manual calibration anchor (used_pct and future ISO resets_at) for an unmetered pool.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "pool_id": {"type": "string", "minLength": 1},
                "used_pct": {"type": "number", "minimum": 0, "maximum": 100},
                "resets_at": {"type": "string", "minLength": 1},
                "note": {"type": "string", "default": ""},
            },
            "required": ["pool_id", "used_pct", "resets_at"],
            "additionalProperties": False,
        },
    },
    {
        "name": "annona_probe",
        "description": "Cooldown-protected live quota refresh (300s cooldown on claude-quota probe).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "provider": {"type": "string", "enum": ["all", "claude", "antigravity", "opencode"], "default": "all"},
            },
            "additionalProperties": False,
        },
    },
]

TOOL_BY_NAME = {t["name"]: t for t in TOOLS}


def _dump_compact(payload: object) -> str:
    return json.dumps(payload, ensure_ascii=False, separators=(",", ":"), allow_nan=False)


def _compact_pool(pool: dict) -> dict:
    pacing = pool.get("pacing") or {}
    policy = pacing.get("subagent_policy") or {}
    spend = pool.get("spend") or {}
    out: dict = {
        "pool_id": pool.get("pool_id"),
        "operating_mode": pacing.get("operating_mode"),
        "mode": pacing.get("mode"),
        "can_dispatch": pacing.get("can_dispatch"),
    }
    for k in ("used_pct", "remaining_pct", "gap_pct", "five_hour_used_pct", "min_subagents", "max_subagents"):
        if pacing.get(k) is not None:
            out[k] = pacing[k]
    if pacing.get("countdown") and pacing["countdown"] != "unknown":
        out["countdown"] = pacing["countdown"]
    if pacing.get("wait_seconds"):
        out["wait_seconds"] = pacing["wait_seconds"]
    if policy.get("consolidate_tasks"):
        out["consolidate_tasks"] = True
    if policy.get("offload_to_pool"):
        out["offload_to_pool"] = policy["offload_to_pool"]
    if spend.get("cost_7d_usd"):
        out["cost_7d_usd"] = spend["cost_7d_usd"]
    return out


def _compact_overview(overview: dict) -> dict:
    out: dict = {
        "summary": overview.get("summary"),
        "pools": [_compact_pool(p) for p in (overview.get("pools") or [])],
    }
    if overview.get("colab"):
        out["colab"] = overview["colab"]
    return out


def _compact_route(route: dict) -> dict:
    rec = route.get("recommended")
    rec_compact = None
    if isinstance(rec, dict):
        policy = rec.get("subagent_policy") or {}
        rec_compact = {
            "pool_id": rec.get("pool_id"),
            "provider": rec.get("provider"),
            "models": rec.get("models") or [],
            "operating_mode": rec.get("operating_mode"),
            "mode": rec.get("mode"),
            "can_dispatch": rec.get("can_dispatch"),
            "remaining_pct": rec.get("remaining_pct"),
            "gap_pct": rec.get("gap_pct"),
            "min_subagents": rec.get("min_subagents"),
            "max_subagents": rec.get("max_subagents"),
            "consolidate_tasks": bool(policy.get("consolidate_tasks")),
            "wait_seconds": rec.get("wait_seconds", 0),
        }
    alts = [
        {
            "pool_id": c.get("pool_id"),
            "operating_mode": c.get("operating_mode"),
            "remaining_pct": c.get("remaining_pct"),
            "can_dispatch": c.get("can_dispatch"),
        }
        for c in (route.get("candidates") or [])[1:]
    ]
    out: dict = {
        "task_kind": route.get("task_kind"),
        "operating_mode": route.get("operating_mode"),
        "recommended": rec_compact,
    }
    if route.get("offloaded_from"):
        out["offloaded_from"] = route["offloaded_from"]
        out["offload_reason"] = route.get("offload_reason")
    if alts:
        out["alternatives"] = alts
    return out


def _validate_args(tool_schema: dict, raw_args: object) -> dict:
    if not isinstance(raw_args, dict):
        raise ValueError("arguments must be a JSON object")
    schema = tool_schema["inputSchema"]
    props = schema.get("properties") or {}
    required = set(schema.get("required") or [])
    unknown = sorted(k for k in raw_args if k not in props)
    if unknown:
        raise ValueError(f"unknown parameter(s): {', '.join(unknown)}. Allowed: {', '.join(sorted(props.keys()))}")
    for req in schema.get("required") or []:
        if req not in raw_args or raw_args[req] is None:
            raise ValueError(f"missing required parameter: {req}")

    cleaned: dict = {}
    for k, v in raw_args.items():
        if v is None and k not in required:
            continue
        spec = props[k]
        t = spec.get("type")
        if t == "boolean":
            if not isinstance(v, bool):
                raise ValueError(f"{k} must be boolean")
        elif t == "integer":
            if isinstance(v, bool) or not (isinstance(v, int) or (isinstance(v, float) and math.isfinite(v) and v.is_integer())):
                raise ValueError(f"{k} must be integer")
            v = int(v)
            if "minimum" in spec and v < spec["minimum"]:
                raise ValueError(f"{k} must be >= {spec['minimum']}")
            if "maximum" in spec and v > spec["maximum"]:
                raise ValueError(f"{k} must be <= {spec['maximum']}")
        elif t == "number":
            if isinstance(v, bool) or not isinstance(v, (int, float)) or not math.isfinite(float(v)):
                raise ValueError(f"{k} must be finite number")
            v = float(v)
            if "minimum" in spec and v < spec["minimum"]:
                raise ValueError(f"{k} must be >= {spec['minimum']}")
            if "maximum" in spec and v > spec["maximum"]:
                raise ValueError(f"{k} must be <= {spec['maximum']}")
        elif t == "string":
            if not isinstance(v, str):
                raise ValueError(f"{k} must be string")
            if spec.get("minLength") and len(v.strip()) < spec["minLength"]:
                raise ValueError(f"{k} must be non-empty")
            if "enum" in spec and v not in spec["enum"]:
                raise ValueError(f"{k} must be one of {spec['enum']}")
        cleaned[k] = v
    return cleaned


def call_tool(
    name: str,
    arguments: dict,
    *,
    cfg=None,
    store=None,
    collector=None,
) -> dict:
    from annona.collectors import collect_overview, parse_iso_timestamp
    from annona.config import AnnonaConfig
    from annona.pacing import recommend_routing
    from annona.store import AnnonaStore

    tool_schema = TOOL_BY_NAME.get(name)
    if not tool_schema:
        raise ValueError(f"unknown tool: {name}")
    args = _validate_args(tool_schema, arguments)

    cfg = cfg or AnnonaConfig()
    active_collector = collector or collect_overview
    owned_store = store is None
    st = store or AnnonaStore(cfg.db_path)
    try:
        if name == "annona_status":
            raw = active_collector(cfg, st, probe_claude=False) if args.get("refresh") else (st.load_latest_overview() or active_collector(cfg, st, probe_claude=False))
            data = raw if args.get("verbose") else _compact_overview(raw)
        elif name == "annona_route":
            overview = active_collector(cfg, st, probe_claude=False) if args.get("refresh") else (st.load_latest_overview() or active_collector(cfg, st, probe_claude=False))
            raw_route = recommend_routing(
                overview.get("pools") or [],
                task_kind=args.get("task_kind", "general"),
                urgency=args.get("urgency", "normal"),
            )
            data = raw_route if args.get("verbose") else _compact_route(raw_route)
        elif name == "annona_history":
            pid = (args.get("pool_id") or "").strip()
            hours = args.get("hours", 168)
            pts = st.history(pool_id=pid, hours=hours)
            data = {"pool_id": pid or None, "hours": hours, "count": len(pts), "points": pts}
        elif name == "annona_anchor":
            resets_at = parse_iso_timestamp(args["resets_at"])
            if resets_at is None or resets_at <= time.time():
                raise ValueError("resets_at must be a future ISO-8601 timestamp")
            anchor = st.set_anchor(args["pool_id"].strip(), args["used_pct"], resets_at, note=args.get("note", "")[:200])
            overview = active_collector(cfg, st, probe_claude=False)
            data = {"anchor": anchor, "overview": _compact_overview(overview)}
        elif name == "annona_probe":
            provider = args.get("provider", "all")
            want_claude = provider in ("all", "claude")
            prev_ts: float | None = None
            claimed_ts: float | None = None
            claimed_claude = False
            if want_claude:
                allowed, wait_sec, prev_ts, claimed_ts = st.claim_probe("claude", cfg.probe_cooldown_sec)
                if not allowed:
                    cached = st.load_latest_overview() or active_collector(cfg, st, probe_claude=False)
                    data = {"status": "cooldown", "cooldown_remaining_sec": wait_sec, "overview": _compact_overview(cached)}
                    return {"content": [{"type": "text", "text": _dump_compact(data)}]}
                claimed_claude = True
            try:
                overview = active_collector(cfg, st, probe_claude=want_claude)
            except Exception:
                if claimed_claude:
                    st.restore_probe("claude", prev_ts, claimed_ts)
                raise
            data = {"status": "ok", "overview": _compact_overview(overview)}
        else:
            raise ValueError(f"unknown tool: {name}")
        return {"content": [{"type": "text", "text": _dump_compact(data)}]}
    finally:
        if owned_store:
            st.close()


def handle_request(
    msg,
    *,
    cfg=None,
    store=None,
    collector=None,
) -> dict | None:
    if not isinstance(msg, dict):
        return {"jsonrpc": "2.0", "id": None, "error": {"code": -32600, "message": "Invalid Request"}}
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "notifications/initialized":
        return None
    if method == "ping":
        return {"jsonrpc": "2.0", "id": msg_id, "result": {}}
    if method == "initialize":
        raw_params = msg.get("params")
        if raw_params is not None and not isinstance(raw_params, dict):
            return {"jsonrpc": "2.0", "id": msg_id, "error": {"code": -32602, "message": "Invalid params"}}
        req_ver = (raw_params or {}).get("protocolVersion") or DEFAULT_PROTOCOL_VERSION
        return {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": req_ver,
                "capabilities": {"tools": {}},
                "serverInfo": SERVER_INFO,
            },
        }
    if method == "tools/list":
        return {"jsonrpc": "2.0", "id": msg_id, "result": {"tools": TOOLS}}
    if method == "tools/call":
        raw_params = msg.get("params")
        if raw_params is not None and not isinstance(raw_params, dict):
            return {"jsonrpc": "2.0", "id": msg_id, "error": {"code": -32602, "message": "Invalid params"}}
        params = raw_params or {}
        try:
            raw_args = params.get("arguments")
            result = call_tool(
                params.get("name", ""),
                {} if raw_args is None else raw_args,
                cfg=cfg,
                store=store,
                collector=collector,
            )
            return {"jsonrpc": "2.0", "id": msg_id, "result": result}
        except Exception as exc:
            from annona.collectors import scrub_text

            return {
                "jsonrpc": "2.0",
                "id": msg_id,
                "result": {
                    "content": [{"type": "text", "text": f"Error: {scrub_text(f'{type(exc).__name__}: {exc}')}"}],
                    "isError": True,
                },
            }
    if msg_id is None:
        return None
    return {"jsonrpc": "2.0", "id": msg_id, "error": {"code": -32601, "message": f"Method not found: {method}"}}


def main() -> None:
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            err = {"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "Parse error"}}
            sys.stdout.write(json.dumps(err) + "\n")
            sys.stdout.flush()
            continue
        response = handle_request(msg)
        if response is not None:
            sys.stdout.write(json.dumps(response, ensure_ascii=False, allow_nan=False) + "\n")
            sys.stdout.flush()


if __name__ == "__main__":
    main()
