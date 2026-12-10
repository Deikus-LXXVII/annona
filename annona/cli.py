"""Unified Annona CLI for humans, agents, and external dashboards."""

import argparse
import json
import math
import os
import shutil
import sys
import time

from annona import __version__, updater
from annona.collectors import collect_overview, parse_iso_timestamp
from annona.config import AnnonaConfig
from annona.daemon import run_daemon
from annona.metrics import render_prometheus_metrics
from annona.pacing import TASK_POOL_PREFERENCES, recommend_routing
from annona.store import AnnonaStore


def _bin_ready(path_or_name: str) -> bool:
    return os.path.isfile(path_or_name) or bool(shutil.which(path_or_name))


def cmd_doctor(args):
    cfg = AnnonaConfig()
    store = AnnonaStore(cfg.db_path)
    try:
        overview = collect_overview(cfg, store, probe_claude=False)
        print(
            json.dumps(
                {
                    "version": __version__,
                    "python": sys.version.split()[0],
                    "data_dir": str(cfg.data_dir),
                    "target_remaining_pct": cfg.target_remaining_pct,
                    "bins": {
                        "claude_quota": {"path": cfg.claude_quota_bin, "found": _bin_ready(cfg.claude_quota_bin)},
                        "agy": {"path": cfg.agy_bin, "found": _bin_ready(cfg.agy_bin)},
                        "opencode": {"path": cfg.opencode_bin, "found": _bin_ready(cfg.opencode_bin)},
                    },
                    "t3_summary_exists": (cfg.t3_userdata_dir / "usage-summary-cache-v1.json").is_file(),
                    "summary": overview["summary"],
                },
                ensure_ascii=False,
                indent=2,
            )
        )
    finally:
        store.close()


def cmd_status(args):
    cfg = AnnonaConfig()
    store = AnnonaStore(cfg.db_path)
    try:
        overview = collect_overview(cfg, store, probe_claude=False) if args.refresh else (store.load_latest_overview() or collect_overview(cfg, store, probe_claude=False))
        if args.prometheus:
            print(render_prometheus_metrics(overview), end="")
        else:
            print(json.dumps(overview, ensure_ascii=False, indent=2))
    finally:
        store.close()


def cmd_route(args):
    cfg = AnnonaConfig()
    store = AnnonaStore(cfg.db_path)
    try:
        overview = collect_overview(cfg, store, probe_claude=False) if args.refresh else (store.load_latest_overview() or collect_overview(cfg, store, probe_claude=False))
        print(json.dumps(recommend_routing(overview.get("pools") or [], task_kind=args.task_kind, urgency=args.urgency), ensure_ascii=False, indent=2))
    finally:
        store.close()


def cmd_history(args):
    cfg = AnnonaConfig()
    store = AnnonaStore(cfg.db_path)
    try:
        pts = store.history(pool_id=args.pool_id, hours=args.hours)
        print(json.dumps({"pool_id": args.pool_id or None, "hours": args.hours, "count": len(pts), "points": pts}, ensure_ascii=False, indent=2))
    finally:
        store.close()


def cmd_anchor(args):
    resets_at = parse_iso_timestamp(args.resets_at)
    if resets_at is None or resets_at <= time.time():
        sys.exit("resets_at must be a future ISO-8601 timestamp (e.g. 2026-12-14T08:00:00Z)")
    if not math.isfinite(args.used) or not (0.0 <= args.used <= 100.0):
        sys.exit("--used must be a finite number between 0 and 100")
    cfg = AnnonaConfig()
    store = AnnonaStore(cfg.db_path)
    try:
        anchor = store.set_anchor(args.pool_id, args.used, resets_at, note=args.note)
        overview = collect_overview(cfg, store, probe_claude=False)
        print(json.dumps({"anchor": anchor, "summary": overview["summary"]}, ensure_ascii=False, indent=2))
    finally:
        store.close()


def cmd_probe(args):
    cfg = AnnonaConfig()
    store = AnnonaStore(cfg.db_path)
    try:
        want_claude = args.provider in ("all", "claude")
        prev_ts = None
        claimed_ts = None
        claimed = False
        if want_claude:
            if args.force:
                store.mark_probed("claude")
            else:
                allowed, wait_sec, prev_ts, claimed_ts = store.claim_probe("claude", cfg.probe_cooldown_sec)
                if not allowed:
                    cached = store.load_latest_overview() or collect_overview(cfg, store, probe_claude=False)
                    print(json.dumps({"status": "cooldown", "cooldown_remaining_sec": wait_sec, "overview": cached}, ensure_ascii=False, indent=2))
                    return
                claimed = True
        try:
            overview = collect_overview(cfg, store, probe_claude=want_claude)
        except Exception:
            if claimed:
                store.restore_probe("claude", prev_ts, claimed_ts)
            raise
        print(json.dumps({"status": "ok", "overview": overview}, ensure_ascii=False, indent=2))
    finally:
        store.close()


def cmd_setup_mcp(args):
    exe = shutil.which("annona-mcp")
    entry = {"command": exe, "args": []} if exe else {"command": sys.executable, "args": ["-m", "annona.mcp_server"]}
    if args.client == "codex" and not args.json:
        print(f'[mcp_servers.annona]\ncommand = "{entry["command"]}"\nargs = {json.dumps(entry["args"])}\n', end="")
    else:
        print(json.dumps({"mcpServers": {"annona": entry}}, ensure_ascii=False, indent=2))


def cmd_serve(args):
    cfg = AnnonaConfig(bind_host=args.host, bind_port=args.port, poll_interval_sec=args.interval)
    run_daemon(cfg)


def cmd_mcp(args):
    from annona.mcp_server import main as run_mcp

    run_mcp()


def cmd_update(args):
    if args.yes and not args.check:
        print(json.dumps(updater.apply_update(), ensure_ascii=False, indent=2))
    else:
        print(json.dumps(updater.check_for_update(), ensure_ascii=False, indent=2))


def main():
    parser = argparse.ArgumentParser(prog="annona")
    parser.add_argument("--version", action="version", version=f"annona {__version__}")
    sub = parser.add_subparsers(dest="cmd", required=True)

    sub.add_parser("doctor", help="verify quota collectors and print summary").set_defaults(fn=cmd_doctor)

    p_stat = sub.add_parser("status", help="print live quota status and pacing modes")
    p_stat.add_argument("--refresh", action="store_true")
    p_stat.add_argument("--prometheus", action="store_true")
    p_stat.set_defaults(fn=cmd_status)

    p_route = sub.add_parser("route", help="recommend best provider pool and concurrency for a task")
    p_route.add_argument("--task-kind", choices=sorted(TASK_POOL_PREFERENCES.keys()), default="general")
    p_route.add_argument("--urgency", choices=("normal", "high"), default="normal")
    p_route.add_argument("--refresh", action="store_true")
    p_route.set_defaults(fn=cmd_route)

    p_hist = sub.add_parser("history", help="print historical quota snapshots")
    p_hist.add_argument("--pool-id", default="")
    p_hist.add_argument("--hours", type=int, default=168)
    p_hist.set_defaults(fn=cmd_history)

    p_anc = sub.add_parser("anchor", help="set manual calibration anchor for a pool")
    p_anc.add_argument("pool_id")
    p_anc.add_argument("--used", type=float, required=True)
    p_anc.add_argument("--resets-at", required=True)
    p_anc.add_argument("--note", default="")
    p_anc.set_defaults(fn=cmd_anchor)

    p_probe = sub.add_parser("probe", help="run cooldown-protected live quota probe")
    p_probe.add_argument("--provider", choices=("all", "claude", "antigravity", "opencode"), default="all")
    p_probe.add_argument("--force", action="store_true")
    p_probe.set_defaults(fn=cmd_probe)

    p_mcp_cfg = sub.add_parser("setup-mcp", help="print MCP config for coding agents")
    p_mcp_cfg.add_argument("--client", choices=("generic", "claude", "codex"), default="generic")
    p_mcp_cfg.add_argument("--json", action="store_true")
    p_mcp_cfg.set_defaults(fn=cmd_setup_mcp)

    p_srv = sub.add_parser("serve", help="run background poller + HTTP/JSON/Prometheus server")
    p_srv.add_argument("--host", default=AnnonaConfig().bind_host)
    p_srv.add_argument("--port", type=int, default=AnnonaConfig().bind_port)
    p_srv.add_argument("--interval", type=int, default=AnnonaConfig().poll_interval_sec)
    p_srv.set_defaults(fn=cmd_serve)

    sub.add_parser("mcp", help="start stdio MCP server").set_defaults(fn=cmd_mcp)

    p_upd = sub.add_parser("update", help="check or apply GitHub Release updates")
    p_upd.add_argument("--check", action="store_true")
    p_upd.add_argument("--yes", action="store_true")
    p_upd.set_defaults(fn=cmd_update)

    args = parser.parse_args()
    args.fn(args)


if __name__ == "__main__":
    main()
