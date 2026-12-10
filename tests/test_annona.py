import datetime as dt
import http.client
import json
import os
import stat
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
from http.server import ThreadingHTTPServer
from pathlib import Path

from annona.collectors import collect_t3_usage_summary, parse_agy_usage_payload, scrub_text
from annona.config import AnnonaConfig
from annona.daemon import PollLoop, make_handler
from annona.mcp_server import handle_request
from annona.metrics import render_prometheus_metrics
from annona.pacing import (
    FALLBACK_FIVE_HOUR_WAIT_SECONDS,
    apply_cross_provider_offload,
    evaluate_pool_pacing,
    recommend_routing,
)
from annona.store import AnnonaStore
from annona.updater import parse_version


class AnnonaTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.db_path = Path(self.tmp.name) / "state.sqlite"
        self.store = AnnonaStore(self.db_path)
        self.cfg = AnnonaConfig(data_dir=Path(self.tmp.name), fornax_url="")

    def tearDown(self):
        self.store.close()
        self.tmp.cleanup()

    def test_pacing_governor_modes_and_routing(self):
        now = 1_800_000_000.0
        surge = evaluate_pool_pacing(
            used_pct=37.0,
            resets_at=now + 10 * 3600,
            five_hour_used_pct=5.0,
            five_hour_resets_at=now + 4 * 3600,
            observed_pct_per_hour=1.5,
            target_remaining_pct=10.0,
            now_ts=now,
        )
        self.assertEqual(surge["mode"], "SURGE")
        self.assertEqual(surge["operating_mode"], "BURN")
        self.assertFalse(surge["subagent_policy"]["consolidate_tasks"])
        self.assertEqual(surge["subagent_policy"]["work_granularity"], "split_parallel")
        self.assertEqual(surge["min_subagents"], 20)
        self.assertIsNone(surge["max_subagents"])
        self.assertEqual(surge["subagent_policy"]["min_subagents"], 20)
        self.assertIsNone(surge["subagent_policy"]["max_subagents"])
        self.assertGreater(surge["gap_pct"], 40.0)
        self.assertEqual(surge["recommended_concurrency"], 20)
        self.assertGreater(surge["projected_remaining_at_reset"], 40.0)

        accelerate = evaluate_pool_pacing(
            used_pct=35.0,
            resets_at=now + 84 * 3600,
            five_hour_used_pct=15.0,
            target_remaining_pct=10.0,
            now_ts=now,
        )
        self.assertEqual(accelerate["mode"], "ACCELERATE")
        self.assertEqual(accelerate["operating_mode"], "BURN")
        self.assertEqual(accelerate["min_subagents"], 10)
        self.assertIsNone(accelerate["max_subagents"])
        self.assertEqual(accelerate["recommended_concurrency"], 10)

        throttled = evaluate_pool_pacing(
            used_pct=40.0,
            resets_at=now + 12 * 3600,
            five_hour_used_pct=92.0,
            five_hour_resets_at=now + 1800,
            target_remaining_pct=10.0,
            now_ts=now,
        )
        self.assertEqual(throttled["mode"], "COOLDOWN")
        self.assertEqual(throttled["operating_mode"], "ECONOMY")
        self.assertTrue(throttled["subagent_policy"]["consolidate_tasks"])
        self.assertEqual(throttled["subagent_policy"]["work_granularity"], "consolidate_single_agent")
        self.assertIsNone(throttled["min_subagents"])
        self.assertEqual(throttled["max_subagents"], 0)
        self.assertEqual(throttled["recommended_concurrency"], 0)
        self.assertFalse(throttled["can_dispatch"])
        self.assertEqual(throttled["wait_seconds"], 1800)

        throttled_no_ts = evaluate_pool_pacing(
            used_pct=40.0,
            resets_at=now + 12 * 3600,
            five_hour_used_pct=95.0,
            five_hour_resets_at=None,
            target_remaining_pct=10.0,
            now_ts=now,
        )
        self.assertEqual(throttled_no_ts["mode"], "COOLDOWN")
        self.assertEqual(throttled_no_ts["wait_seconds"], FALLBACK_FIVE_HOUR_WAIT_SECONDS)

        near_target = evaluate_pool_pacing(
            used_pct=89.0,
            resets_at=now + 20 * 3600,
            five_hour_used_pct=20.0,
            target_remaining_pct=10.0,
            now_ts=now,
        )
        self.assertEqual(near_target["mode"], "CONSERVE")
        self.assertEqual(near_target["operating_mode"], "ECONOMY")
        self.assertTrue(near_target["subagent_policy"]["consolidate_tasks"])
        self.assertIsNone(near_target["min_subagents"])
        self.assertEqual(near_target["max_subagents"], 5)
        self.assertEqual(near_target["recommended_concurrency"], 5)

        on_pace = evaluate_pool_pacing(
            used_pct=45.0,
            resets_at=now + 84 * 3600,
            five_hour_used_pct=15.0,
            target_remaining_pct=10.0,
            now_ts=now,
        )
        self.assertEqual(on_pace["mode"], "ON_PACE")
        self.assertEqual(on_pace["operating_mode"], "STANDARD")
        self.assertTrue(on_pace["can_dispatch"])
        self.assertFalse(on_pace["subagent_policy"]["consolidate_tasks"])
        self.assertIsNone(on_pace["subagent_policy"]["min_subagents"])
        self.assertIsNone(on_pace["subagent_policy"]["max_subagents"])
        self.assertIsNone(on_pace["recommended_concurrency"])

        expired_week = evaluate_pool_pacing(
            used_pct=100.0,
            resets_at=now - 3600,
            five_hour_used_pct=95.0,
            five_hour_resets_at=now - 600,
            now_ts=now,
        )
        self.assertEqual(expired_week["mode"], "CONSERVE")
        self.assertEqual(expired_week["operating_mode"], "ECONOMY")
        self.assertTrue(expired_week["can_dispatch"])
        self.assertEqual(expired_week["max_subagents"], 5)
        self.assertEqual(expired_week["used_pct"], 0.0)
        self.assertEqual(expired_week["five_hour_used_pct"], 0.0)

        clamped_target = evaluate_pool_pacing(
            used_pct=10.0,
            resets_at=now + 72 * 3600,
            five_hour_used_pct=5.0,
            target_remaining_pct=100.0,
            now_ts=now,
        )
        self.assertEqual(clamped_target["target_remaining_pct"], 50.0)
        self.assertEqual(clamped_target["mode"], "SURGE")

        far_reset = evaluate_pool_pacing(
            used_pct=30.0,
            resets_at=now + 200 * 3600,
            five_hour_used_pct=5.0,
            now_ts=now,
        )
        self.assertGreater(far_reset["hours_until_reset"], 168.0)
        self.assertIsNone(far_reset["gap_pct"])
        self.assertEqual(far_reset["mode"], "ON_PACE")

        ahead_last_day = evaluate_pool_pacing(
            used_pct=79.0,
            resets_at=now + 24 * 3600,
            five_hour_used_pct=10.0,
            target_remaining_pct=10.0,
            now_ts=now,
        )
        self.assertNotEqual(ahead_last_day["mode"], "SURGE")
        self.assertLess(ahead_last_day["gap_pct"], 0.0)

        nan_guard = evaluate_pool_pacing(
            used_pct=float("nan"),
            resets_at=float("inf"),
            five_hour_used_pct=float("nan"),
            observed_pct_per_hour=-2.0,
            now_ts=now,
        )
        self.assertEqual(nan_guard["mode"], "OBSERVE_ONLY")
        self.assertFalse(nan_guard["can_dispatch"])
        self.assertEqual(nan_guard["max_subagents"], 0)
        self.assertEqual(nan_guard["recommended_concurrency"], 0)
        self.assertIsNone(nan_guard["observed_pct_per_hour"])

        observe_pool = evaluate_pool_pacing(used_pct=None, resets_at=None, now_ts=now)
        self.assertFalse(observe_pool["can_dispatch"])
        self.assertEqual(observe_pool["recommended_concurrency"], 0)

        pools = [
            {"pool_id": "claude", "label": "Claude Code", "provider": "claude", "models": ["claude-sonnet-5-5"], "pacing": throttled},
            {"pool_id": "antigravity-3p", "label": "Antigravity · Claude/GPT", "provider": "antigravity", "models": ["claude-opus-5-5"], "pacing": surge},
            {"pool_id": "antigravity-gemini", "label": "Antigravity · Gemini", "provider": "antigravity", "models": ["gemini-4-neon"], "pacing": near_target},
            {"pool_id": "cursor-grok", "label": "Grok Build / Cursor", "provider": "cursor", "models": ["grok-4.7"], "pacing": observe_pool},
        ]
        apply_cross_provider_offload(pools)
        self.assertEqual(pools[0]["pacing"]["subagent_policy"]["offload_to_pool"], "antigravity-3p")
        self.assertIsNone(pools[1]["pacing"]["subagent_policy"]["offload_to_pool"])

        route_code = recommend_routing(pools, task_kind="code", urgency="normal")
        self.assertEqual(route_code["recommended"]["pool_id"], "antigravity-3p")
        self.assertEqual(route_code["operating_mode"], "BURN")
        self.assertEqual(route_code["offloaded_from"], "claude")
        self.assertIn("ECONOMY", route_code["offload_reason"])
        self.assertTrue(route_code["recommended"]["can_dispatch"])
        self.assertNotIn("claude", [c["pool_id"] for c in route_code["candidates"]])
        self.assertNotIn("cursor-grok", [c["pool_id"] for c in route_code["candidates"]])

        route_high_only_observe = recommend_routing([pools[3]], task_kind="review", urgency="high")
        self.assertFalse(route_high_only_observe["recommended"]["can_dispatch"])
        self.assertEqual(route_high_only_observe["recommended"]["recommended_concurrency"], 0)
        self.assertEqual(route_high_only_observe["recommended"]["max_subagents"], 0)

    def test_agy_parser_t3_summary_and_scrubbing(self):
        now = 1_797_000_000.0
        future_iso = dt.datetime.fromtimestamp(now + 48 * 3600, tz=dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        past_iso = dt.datetime.fromtimestamp(now - 3600, tz=dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        agy_payload = {
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {"id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.7, "reset_time": future_iso},
                                {"id": "gemini-5h", "window": "5h", "remaining_fraction": 0.95, "reset_time": future_iso},
                            ],
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                {"id": "3p-weekly", "window": "weekly", "remaining_fraction": 0.0, "reset_time": past_iso},
                                {"id": "3p-5h", "window": "5h", "remaining_fraction": "not-a-number", "reset_time": "1970-01-01T00:00:00Z"},
                            ],
                        },
                        {
                            "name": "Experimental Models",
                            "buckets": [
                                {"id": "exp-weekly", "window": "weekly", "remaining_fraction": 0.8, "reset_time": future_iso},
                            ],
                        },
                    ]
                },
            }
        }
        parsed = parse_agy_usage_payload(agy_payload, now_ts=now)
        self.assertEqual([p["pool_id"] for p in parsed], ["antigravity-gemini", "antigravity-3p", "antigravity-experimental-models"])
        self.assertEqual(parsed[0]["used_pct"], 30.0)
        self.assertEqual(parsed[1]["used_pct"], 0.0)
        self.assertIsNone(parsed[1]["resets_at"])
        self.assertTrue(parsed[1]["weekly_reset_elapsed"])
        self.assertIsNone(parsed[1]["five_hour_used_pct"])
        self.assertEqual(parsed[2]["used_pct"], 20.0)

        paced_expired_agy = evaluate_pool_pacing(
            used_pct=parsed[1]["used_pct"],
            resets_at=parsed[1]["resets_at"],
            five_hour_used_pct=parsed[1]["five_hour_used_pct"],
            five_hour_resets_at=parsed[1]["five_hour_resets_at"],
            now_ts=now,
            weekly_reset_elapsed=parsed[1]["weekly_reset_elapsed"],
        )
        self.assertEqual(paced_expired_agy["mode"], "CONSERVE")
        self.assertEqual(paced_expired_agy["operating_mode"], "ECONOMY")
        self.assertEqual(paced_expired_agy["max_subagents"], 5)
        self.assertTrue(paced_expired_agy["can_dispatch"])

        dirty = "Bearer secret_token_1234567890 user@example.com ya29.abcdefghijklmnopqrstuv github_pat_1234567890abcdefghij AKIAIOSFODNN7EXAMPLE"
        clean = scrub_text(dirty)
        for leak in ("secret_token_1234567890", "user@example.com", "ya29.abcdef", "github_pat_", "AKIAIOSFODNN7EXAMPLE"):
            self.assertNotIn(leak, clean)

        t3_dir = Path(self.tmp.name) / "t3"
        t3_dir.mkdir()
        today_date = dt.datetime.now(dt.timezone.utc).date()
        today = today_date.isoformat()
        day_6 = (today_date - dt.timedelta(days=6)).isoformat()
        day_7 = (today_date - dt.timedelta(days=7)).isoformat()
        (t3_dir / "usage-summary-cache-v1.json").write_text(
            json.dumps(
                {
                    "entries": [
                        {
                            "summary": {
                                "readAt": f"{today}T12:00:00Z",
                                "buckets": [
                                    {"day": today, "provider": "claude", "model": "claude-opus-5-5", "costUsd": 42.5, "cacheSavingsUsd": 15.0, "records": 100},
                                    {"day": day_6, "provider": "antigravity", "model": "gemini-4-neon", "costUsd": 10.0, "cacheSavingsUsd": 2.0, "records": 50},
                                    {"day": today, "provider": "antigravity", "model": "antigravity-model-1535", "costUsd": 5.0, "cacheSavingsUsd": 1.0, "records": 10},
                                    {"day": today, "provider": "antigravity", "model": "claude-sonnet-5-5", "costUsd": 25.0, "cacheSavingsUsd": 3.0, "records": 40},
                                    {"day": day_7, "provider": "claude", "model": "claude-opus-5-5", "costUsd": 999.0, "cacheSavingsUsd": 0.0, "records": 1},
                                    {"day": today, "provider": "claude", "model": "bad", "costUsd": "sk-ant-api03-badvalue", "cacheSavingsUsd": "nan", "records": "oops"},
                                ],
                            }
                        }
                    ]
                }
            ),
            encoding="utf-8",
        )
        summary = collect_t3_usage_summary(t3_dir)
        self.assertTrue(summary["ok"])
        self.assertEqual(summary["by_provider"]["claude"]["cost_7d_usd"], 42.5)
        self.assertEqual(summary["by_pool"]["antigravity-gemini"]["cost_7d_usd"], 15.0)
        self.assertEqual(summary["by_pool"]["antigravity-gemini"]["cost_24h_usd"], 5.0)
        self.assertEqual(summary["by_pool"]["antigravity-3p"]["cost_7d_usd"], 25.0)
        self.assertEqual(summary["by_pool"]["antigravity-3p"]["cost_24h_usd"], 25.0)

    def test_atomic_claim_probe_permissions_and_daemon_security(self):
        mode = stat.S_IMODE(os.stat(self.db_path).st_mode)
        self.assertEqual(mode, 0o600)

        results: list[bool] = []
        barrier = threading.Barrier(2)

        def claim_worker():
            barrier.wait()
            allowed, _, _, _ = self.store.claim_probe("claude", 300)
            results.append(allowed)

        t1 = threading.Thread(target=claim_worker)
        t2 = threading.Thread(target=claim_worker)
        t1.start()
        t2.start()
        t1.join()
        t2.join()
        self.assertEqual(sorted(results), [False, True])
        self.store.restore_probe("claude", None, claimed_ts=1.0)
        allowed_after_mismatch, _ = self.store.can_probe("claude", 300)
        self.assertFalse(allowed_after_mismatch)
        self.store.restore_probe("claude", None)

        now = time.time()
        resets_at = now + 48 * 3600

        def fake_collector(cfg, store, probe_claude=False):
            anchor = store.get_anchor("cursor-grok")
            pools = [
                {
                    "pool_id": "claude",
                    "label": "Claude Code",
                    "provider": "claude",
                    "models": ["claude-opus-5-5"],
                    "ok": True,
                    "source": "claude-quota:probe" if probe_claude else "claude-quota:status",
                    "confidence": "exact_cli",
                    "resets_at": resets_at,
                    "five_hour_resets_at": now + 3 * 3600,
                    "spend": {"cost_7d_usd": 120.5, "cost_24h_usd": 20.0},
                    "pacing": evaluate_pool_pacing(used_pct=40.0, resets_at=resets_at, five_hour_used_pct=10.0, now_ts=now),
                },
                {
                    "pool_id": "cursor-grok",
                    "label": "Grok Build / Cursor",
                    "provider": "cursor",
                    "models": ["grok-4.7"],
                    "ok": True,
                    "source": "anchored" if anchor else "t3-local-cache",
                    "confidence": "anchored_manual" if anchor else "tokens_only",
                    "resets_at": anchor["resets_at"] if anchor else None,
                    "five_hour_resets_at": None,
                    "spend": {"cost_7d_usd": 15.0, "cost_24h_usd": 3.0},
                    "pacing": evaluate_pool_pacing(
                        used_pct=anchor["used_pct"] if anchor else None,
                        resets_at=anchor["resets_at"] if anchor else None,
                        now_ts=now,
                    ),
                },
            ]
            ov = {
                "version": "0.1.0",
                "ts": time.time(),
                "target_remaining_pct": 10.0,
                "summary": {"total_pools": 2, "tracked_pct_pools": 2 if anchor else 1, "surge_pools": ["claude"], "cooldown_pools": []},
                "pools": pools,
                "colab": {"ok": True, "balance_cu": 1500.0, "active_sessions": 0, "active_jobs": 0},
            }
            store.record_snapshot(ov)
            return ov

        self.assertEqual(parse_version("v0.1.0"), (0, 1, 0))
        self.assertIsNone(parse_version("v0.1.0-bad"))
        self.assertEqual(handle_request([])["error"]["code"], -32600)
        self.assertEqual(handle_request({"jsonrpc": "2.0", "id": 9, "method": "initialize", "params": ["bad"]})["error"]["code"], -32602)
        self.assertEqual(handle_request({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": "bad"})["error"]["code"], -32602)

        listed = handle_request({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
        self.assertEqual(len(listed["result"]["tools"]), 5)
        for tool in listed["result"]["tools"]:
            self.assertFalse(tool["inputSchema"].get("additionalProperties", True), tool["name"])

        probe1 = handle_request(
            {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "annona_probe", "arguments": {"provider": "claude"}}},
            cfg=self.cfg,
            store=self.store,
            collector=fake_collector,
        )
        self.assertEqual(json.loads(probe1["result"]["content"][0]["text"])["status"], "ok")
        probe2 = handle_request(
            {"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "annona_probe", "arguments": {"provider": "claude"}}},
            cfg=self.cfg,
            store=self.store,
            collector=fake_collector,
        )
        self.assertEqual(json.loads(probe2["result"]["content"][0]["text"])["status"], "cooldown")
        self.store.restore_probe("claude", None)

        status_compact = handle_request(
            {"jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": {"name": "annona_status", "arguments": {}}},
            cfg=self.cfg,
            store=self.store,
            collector=fake_collector,
        )
        st_txt = status_compact["result"]["content"][0]["text"]
        self.assertNotIn("\n  ", st_txt)
        st_obj = json.loads(st_txt)
        self.assertEqual(len(st_obj["pools"]), 2)
        self.assertNotIn("guidance", st_txt)

        route_compact = handle_request(
            {"jsonrpc": "2.0", "id": 12, "method": "tools/call", "params": {"name": "annona_route", "arguments": {"task_kind": "code"}}},
            cfg=self.cfg,
            store=self.store,
            collector=fake_collector,
        )
        rt_obj = json.loads(route_compact["result"]["content"][0]["text"])
        self.assertEqual(rt_obj["recommended"]["pool_id"], "claude")

        poller = PollLoop(self.cfg, self.store, collector=fake_collector)
        handler = make_handler(self.cfg, self.store, poller, now, auth_token="secret-tok")
        httpd = ThreadingHTTPServer(("127.0.0.1", 0), handler)
        port = httpd.server_address[1]
        th = threading.Thread(target=httpd.serve_forever, daemon=True)
        th.start()
        try:
            base = f"http://127.0.0.1:{port}"
            with urllib.request.urlopen(f"{base}/health", timeout=5) as r:
                h = json.loads(r.read().decode())
                self.assertEqual(r.status, 200)
                self.assertNotIn("poller", h)

            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            conn.putrequest("GET", "/api/status", skip_host=True)
            conn.putheader("Authorization", "Bearer secret-tok")
            conn.endheaders()
            resp_no_host = conn.getresponse()
            self.assertEqual(resp_no_host.status, 400)
            conn.close()

            with self.assertRaises(urllib.error.HTTPError) as ctx_origin:
                req_org = urllib.request.Request(
                    f"{base}/api/status?refresh=1",
                    headers={"Authorization": "Bearer secret-tok", "Origin": "https://evil.example"},
                )
                urllib.request.urlopen(req_org, timeout=5)
            self.assertEqual(ctx_origin.exception.code, 403)
            ctx_origin.exception.close()

            with self.assertRaises(urllib.error.HTTPError) as ctx_img:
                req_img = urllib.request.Request(
                    f"{base}/api/status?refresh=1",
                    headers={"Authorization": "Bearer secret-tok", "Sec-Fetch-Dest": "image"},
                )
                urllib.request.urlopen(req_img, timeout=5)
            self.assertEqual(ctx_img.exception.code, 403)
            ctx_img.exception.close()

            hdrs = {"Authorization": "Bearer secret-tok", "Content-Type": "application/json"}
            with poller._poll_lock:
                req_st_busy = urllib.request.Request(f"{base}/api/status?refresh=1", headers=hdrs)
                with urllib.request.urlopen(req_st_busy, timeout=5) as r:
                    busy_data = json.loads(r.read().decode())
                    self.assertIn("pools", busy_data)
                    self.assertTrue(busy_data["poll_in_progress"])
                req_prb = urllib.request.Request(
                    f"{base}/api/probe",
                    data=json.dumps({"provider": "claude"}).encode(),
                    headers=hdrs,
                    method="POST",
                )
                with urllib.request.urlopen(req_prb, timeout=5) as r:
                    prb_data = json.loads(r.read().decode())
                    self.assertEqual(prb_data["status"], "poll_in_progress")
            allowed_after, _ = self.store.can_probe("claude", 300)
            self.assertTrue(allowed_after)

            req_m = urllib.request.Request(f"{base}/metrics", headers=hdrs)
            with urllib.request.urlopen(req_m, timeout=5) as r:
                prom = r.read().decode()
                self.assertIn('annona_pool_used_pct{pool="claude",provider="claude"} 40.0', prom)
                self.assertIn("annona_colab_balance_cu 1500.0", prom)

            future_iso = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now + 72 * 3600))
            req_anc = urllib.request.Request(
                f"{base}/api/anchor",
                data=json.dumps({"pool_id": "cursor-grok", "used_pct": 25.0, "resets_at": future_iso}).encode(),
                headers=hdrs,
                method="POST",
            )
            with urllib.request.urlopen(req_anc, timeout=5) as r:
                anc_resp = json.loads(r.read().decode())
                self.assertEqual(anc_resp["status"], "ok")
                grok_pool = next(p for p in anc_resp["overview"]["pools"] if p["pool_id"] == "cursor-grok")
                self.assertEqual(grok_pool["pacing"]["used_pct"], 25.0)
        finally:
            httpd.shutdown()
            httpd.server_close()

        def failing_collector(cfg, store, probe_claude=False):
            raise RuntimeError("Bearer sk-ant-api03-verysecretvalue12345")

        fail_poller = PollLoop(self.cfg, self.store, collector=failing_collector)
        wild_handler = make_handler(self.cfg, self.store, fail_poller, now, auth_token="tok", allowed_hosts={"0.0.0.0"})
        httpd2 = ThreadingHTTPServer(("127.0.0.1", 0), wild_handler)
        port2 = httpd2.server_address[1]
        th2 = threading.Thread(target=httpd2.serve_forever, daemon=True)
        th2.start()
        try:
            conn2 = http.client.HTTPConnection("127.0.0.1", port2, timeout=5)
            conn2.request("GET", "/api/status?refresh=1", headers={"Host": "192.168.1.20:8766", "Authorization": "Bearer tok"})
            resp2 = conn2.getresponse()
            body2 = resp2.read().decode()
            self.assertEqual(resp2.status, 503)
            self.assertNotIn("sk-ant-api03-verysecretvalue12345", body2)
            self.assertIn("[REDACTED]", body2)
            conn2.close()
        finally:
            httpd2.shutdown()
            httpd2.server_close()


if __name__ == "__main__":
    unittest.main()
