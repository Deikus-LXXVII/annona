"""Background quota poller and HTTP/JSON/Prometheus server for Annona."""

import hmac
import json
import math
import os
import signal
import socket
import subprocess
import sys
import threading
import time
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

from annona import __version__
from annona.collectors import collect_overview, parse_iso_timestamp, scrub_text
from annona.config import AnnonaConfig
from annona.metrics import render_prometheus_metrics
from annona.pacing import recommend_routing
from annona.store import AnnonaStore

LOOPBACK_HOSTS = frozenset({"127.0.0.1", "localhost", "::1"})
WILDCARD_HOSTS = frozenset({"0.0.0.0", "::"})
MAX_POST_BODY_BYTES = 16384


class _IPv6ThreadingHTTPServer(ThreadingHTTPServer):
    address_family = socket.AF_INET6


def _read_annona_keychain_token() -> str:
    if sys.platform != "darwin":
        return ""
    try:
        proc = subprocess.run(
            ["security", "find-generic-password", "-s", "annona-token", "-w"],
            capture_output=True,
            text=True,
            timeout=3,
        )
        if proc.returncode == 0 and proc.stdout.strip():
            return proc.stdout.strip()
    except (OSError, subprocess.SubprocessError):
        pass
    return ""


class PollLoop:
    def __init__(self, cfg: AnnonaConfig, store: AnnonaStore, collector=collect_overview):
        self.cfg = cfg
        self.store = store
        self.collector = collector
        self.interval_sec = max(30, int(cfg.poll_interval_sec))
        self.idle_interval_sec = max(self.interval_sec, int(getattr(cfg, "idle_poll_interval_sec", self.interval_sec * 2)))
        self._stop = threading.Event()
        self._wakeup = threading.Event()
        self._thread: threading.Thread | None = None
        self._poll_lock = threading.Lock()
        self._status_lock = threading.Lock()
        self._last_poll: dict = {"ts": None, "error": None}
        self._last_activity_ts: float = time.time()

    def touch_activity(self) -> None:
        self._last_activity_ts = time.time()

    def _next_sleep_sec(self) -> int:
        if time.time() - self._last_activity_ts > 900.0:
            return self.idle_interval_sec
        return self.interval_sec

    def start(self) -> None:
        self._thread = threading.Thread(target=self._run, name="annona-poller", daemon=True)
        self._thread.start()

    def stop(self) -> None:
        self._stop.set()
        self._wakeup.set()
        if self._thread is not None:
            self._thread.join(timeout=10)

    def poll_now(self, *, probe_claude: bool = False, wait_timeout: float = 0.0) -> dict:
        if wait_timeout > 0.0:
            acquired = self._poll_lock.acquire(timeout=wait_timeout)
        else:
            acquired = self._poll_lock.acquire(blocking=False)
        if not acquired:
            cached = self.store.load_latest_overview()
            return {"status": "poll_in_progress", "overview": cached}
        try:
            overview = self.collector(self.cfg, self.store, probe_claude=probe_claude)
            with self._status_lock:
                self._last_poll = {"ts": time.time(), "error": None}
            return overview
        except Exception as exc:
            err = scrub_text(f"{type(exc).__name__}: {exc}")
            with self._status_lock:
                self._last_poll = {"ts": time.time(), "error": err}
            return {"error": err}
        finally:
            self._poll_lock.release()

    def status(self) -> dict:
        with self._status_lock:
            return dict(self._last_poll)

    def _run(self) -> None:
        while not self._stop.is_set():
            self._wakeup.clear()
            self.poll_now(probe_claude=False)
            self._wakeup.wait(timeout=self._next_sleep_sec())


def make_handler(
    cfg: AnnonaConfig,
    store: AnnonaStore,
    poller: PollLoop,
    started_at: float,
    auth_token: str = "",
    allowed_hosts: set[str] | None = None,
):
    valid_hosts = {h.lower() for h in (allowed_hosts or LOOPBACK_HOSTS)}
    wildcard_bound = bool(valid_hosts & WILDCARD_HOSTS)
    valid_hosts.update(LOOPBACK_HOSTS)

    class AnnonaHandler(BaseHTTPRequestHandler):
        timeout = 30

        def log_message(self, fmt, *args):
            ts = time.strftime("%Y-%m-%d %H:%M:%S")
            print(f"{ts} {self.address_string()} {fmt % args}", flush=True)

        def _send_json(self, code: int, payload: dict) -> None:
            body = json.dumps(payload, ensure_ascii=False, allow_nan=False).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(body)

        def _send_text(self, code: int, text: str, content_type: str) -> None:
            body = text.encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(body)

        def _read_json_body(self) -> dict:
            raw_len = self.headers.get("Content-Length")
            if not raw_len:
                return {}
            try:
                length = int(raw_len)
            except ValueError:
                raise ValueError("invalid Content-Length")
            if length < 0 or length > MAX_POST_BODY_BYTES:
                raise ValueError("request body too large")
            if length == 0:
                return {}
            raw = self.rfile.read(length)
            data = json.loads(raw.decode("utf-8"))
            if not isinstance(data, dict):
                raise ValueError("JSON body must be an object")
            return data

        def _check_host(self) -> bool:
            host_hdr = (self.headers.get("Host") or "").strip().lower()
            if wildcard_bound:
                return True
            if not host_hdr:
                self._send_json(HTTPStatus.BAD_REQUEST, {"error": "missing Host header"})
                return False
            if host_hdr.startswith("["):
                hostname = host_hdr.split("]", 1)[0].lstrip("[")
            else:
                hostname = host_hdr.split(":", 1)[0]
            if hostname not in valid_hosts:
                self._send_json(HTTPStatus.FORBIDDEN, {"error": "forbidden host"})
                return False
            return True

        def _check_auth(self) -> bool:
            if not self._check_host():
                return False
            if not auth_token:
                return True
            header = (self.headers.get("Authorization") or "").encode("utf-8", errors="ignore")
            expected = f"Bearer {auth_token}".encode("utf-8")
            if hmac.compare_digest(header, expected):
                return True
            self._send_json(HTTPStatus.UNAUTHORIZED, {"error": "unauthorized"})
            return False

        def do_GET(self):
            try:
                parsed = urlparse(self.path)
                if parsed.path == "/health":
                    payload = {
                        "status": "ok",
                        "version": __version__,
                        "uptime_sec": round(time.time() - started_at, 1),
                    }
                    if not auth_token:
                        payload["poller"] = poller.status()
                    self._send_json(HTTPStatus.OK, payload)
                    return
                if not self._check_auth():
                    return
                poller.touch_activity()
                if parsed.path == "/metrics":
                    overview = store.load_latest_overview() or poller.poll_now(probe_claude=False)
                    if isinstance(overview, dict) and "error" in overview:
                        self._send_json(HTTPStatus.SERVICE_UNAVAILABLE, overview)
                        return
                    actual = overview.get("overview") if isinstance(overview, dict) and overview.get("status") == "poll_in_progress" else overview
                    if not isinstance(actual, dict):
                        self._send_json(HTTPStatus.SERVICE_UNAVAILABLE, {"error": "poll_in_progress"})
                        return
                    self._send_text(
                        HTTPStatus.OK,
                        render_prometheus_metrics(actual),
                        "text/plain; version=0.0.4; charset=utf-8",
                    )
                    return
                if parsed.path == "/api/status":
                    qs = parse_qs(parsed.query)
                    refresh = qs.get("refresh", ["0"])[0].lower() in ("1", "true", "yes")
                    if refresh:
                        sec_site = (self.headers.get("Sec-Fetch-Site") or "").strip().lower()
                        sec_dest = (self.headers.get("Sec-Fetch-Dest") or "").strip().lower()
                        if self.headers.get("Origin") or sec_site == "cross-site" or sec_dest in ("image", "document", "script", "iframe"):
                            self._send_json(HTTPStatus.FORBIDDEN, {"error": "browser/cross-origin refresh blocked"})
                            return
                    overview = poller.poll_now(probe_claude=False) if refresh else (store.load_latest_overview() or poller.poll_now(probe_claude=False))
                    if isinstance(overview, dict) and "error" in overview:
                        self._send_json(HTTPStatus.SERVICE_UNAVAILABLE, overview)
                        return
                    if isinstance(overview, dict) and overview.get("status") == "poll_in_progress":
                        cached = overview.get("overview")
                        if isinstance(cached, dict):
                            self._send_json(HTTPStatus.OK, {**cached, "poll_in_progress": True})
                        else:
                            self._send_json(HTTPStatus.SERVICE_UNAVAILABLE, {"error": "poll_in_progress"})
                        return
                    self._send_json(HTTPStatus.OK, overview)
                    return
                if parsed.path == "/api/route":
                    qs = parse_qs(parsed.query)
                    task_kind = qs.get("task_kind", ["general"])[0].strip().lower()
                    urgency = qs.get("urgency", ["normal"])[0].strip().lower()
                    overview = store.load_latest_overview() or poller.poll_now(probe_claude=False)
                    if isinstance(overview, dict) and "error" in overview:
                        self._send_json(HTTPStatus.SERVICE_UNAVAILABLE, overview)
                        return
                    actual = overview.get("overview") if isinstance(overview, dict) and overview.get("status") == "poll_in_progress" else overview
                    if not isinstance(actual, dict):
                        self._send_json(HTTPStatus.SERVICE_UNAVAILABLE, {"error": "poll_in_progress"})
                        return
                    pools = actual.get("pools") or []
                    self._send_json(HTTPStatus.OK, recommend_routing(pools, task_kind=task_kind, urgency=urgency))
                    return
                if parsed.path == "/api/history":
                    qs = parse_qs(parsed.query)
                    pool_id = qs.get("pool_id", [""])[0].strip()
                    try:
                        hours = max(1, min(int(qs.get("hours", ["168"])[0]), 24 * 35))
                    except ValueError:
                        self._send_json(HTTPStatus.BAD_REQUEST, {"error": "hours must be an integer"})
                        return
                    items = store.history(pool_id=pool_id, hours=hours)
                    self._send_json(HTTPStatus.OK, {"pool_id": pool_id or None, "hours": hours, "count": len(items), "points": items})
                    return
                self._send_json(HTTPStatus.NOT_FOUND, {"error": "not found"})
            except Exception as exc:
                self._send_json(HTTPStatus.INTERNAL_SERVER_ERROR, {"error": scrub_text(f"{type(exc).__name__}: {exc}")})

        def do_POST(self):
            try:
                if not self._check_auth():
                    return
                poller.touch_activity()
                if self.headers.get("Origin"):
                    self._send_json(HTTPStatus.FORBIDDEN, {"error": "cross-origin POST blocked"})
                    return
                parsed = urlparse(self.path)
                try:
                    body = self._read_json_body()
                except (ValueError, json.JSONDecodeError) as exc:
                    self._send_json(HTTPStatus.BAD_REQUEST, {"error": str(exc)})
                    return

                if parsed.path == "/api/probe":
                    provider = str(body.get("provider") or "all").strip().lower()
                    if provider not in ("all", "claude", "antigravity", "opencode"):
                        self._send_json(HTTPStatus.BAD_REQUEST, {"error": f"unsupported provider: {provider}"})
                        return
                    want_claude_probe = provider in ("all", "claude")
                    prev_ts: float | None = None
                    claimed_ts: float | None = None
                    claimed_claude = False
                    if want_claude_probe:
                        allowed, wait_sec, prev_ts, claimed_ts = store.claim_probe("claude", cfg.probe_cooldown_sec)
                        if not allowed:
                            overview = store.load_latest_overview() or poller.poll_now(probe_claude=False)
                            self._send_json(
                                HTTPStatus.OK,
                                {
                                    "status": "cooldown",
                                    "cooldown_remaining_sec": wait_sec,
                                    "overview": overview,
                                },
                            )
                            return
                        claimed_claude = True

                    result = poller.poll_now(probe_claude=want_claude_probe)
                    if isinstance(result, dict) and result.get("status") == "poll_in_progress":
                        if claimed_claude:
                            store.restore_probe("claude", prev_ts, claimed_ts)
                        self._send_json(HTTPStatus.OK, result)
                        return
                    if isinstance(result, dict) and "error" in result:
                        if claimed_claude:
                            store.restore_probe("claude", prev_ts, claimed_ts)
                        self._send_json(HTTPStatus.SERVICE_UNAVAILABLE, result)
                        return
                    self._send_json(HTTPStatus.OK, {"status": "ok", "overview": result})
                    return

                if parsed.path == "/api/anchor":
                    pool_id = str(body.get("pool_id") or "").strip()
                    used_pct = body.get("used_pct")
                    resets_at = parse_iso_timestamp(body.get("resets_at"))
                    note = str(body.get("note") or "")[:200]
                    if (
                        not pool_id
                        or isinstance(used_pct, bool)
                        or not isinstance(used_pct, (int, float))
                        or not math.isfinite(float(used_pct))
                        or not (0.0 <= float(used_pct) <= 100.0)
                    ):
                        self._send_json(HTTPStatus.BAD_REQUEST, {"error": "pool_id and finite numeric used_pct (0..100) are required"})
                        return
                    if resets_at is None or resets_at <= time.time():
                        self._send_json(HTTPStatus.BAD_REQUEST, {"error": "resets_at must be a future ISO timestamp or epoch"})
                        return
                    anchor = store.set_anchor(pool_id, float(used_pct), resets_at, note=note)
                    result = poller.poll_now(probe_claude=False)
                    if isinstance(result, dict) and "error" in result:
                        self._send_json(HTTPStatus.SERVICE_UNAVAILABLE, {"anchor": anchor, **result})
                        return
                    status = "poll_in_progress" if isinstance(result, dict) and result.get("status") == "poll_in_progress" else "ok"
                    overview = result.get("overview") if status == "poll_in_progress" else result
                    self._send_json(HTTPStatus.OK, {"status": status, "anchor": anchor, "overview": overview})
                    return

                self._send_json(HTTPStatus.NOT_FOUND, {"error": "not found"})
            except Exception as exc:
                self._send_json(HTTPStatus.INTERNAL_SERVER_ERROR, {"error": scrub_text(f"{type(exc).__name__}: {exc}")})

    return AnnonaHandler


def run_daemon(config: AnnonaConfig | None = None) -> None:
    cfg = config or AnnonaConfig()
    auth_token = os.environ.get("ANNONA_TOKEN", "").strip()
    if not auth_token and os.environ.get("ANNONA_USE_KEYCHAIN", "").strip().lower() in ("1", "true", "yes"):
        auth_token = _read_annona_keychain_token()
    allow_unauth_remote = os.environ.get("ANNONA_ALLOW_UNAUTH_REMOTE", "").strip().lower() in ("1", "true", "yes")
    hosts = [h.strip() for h in cfg.bind_host.split(",") if h.strip()] or ["127.0.0.1"]
    if not auth_token and any(h not in LOOPBACK_HOSTS for h in hosts) and not allow_unauth_remote:
        raise SystemExit(
            "Refusing to bind non-loopback address without ANNONA_TOKEN. "
            "Set ANNONA_TOKEN (or ANNONA_USE_KEYCHAIN=1 on macOS) or pass ANNONA_ALLOW_UNAUTH_REMOTE=1."
        )

    started_at = time.time()
    store = AnnonaStore(cfg.db_path)
    poller = PollLoop(cfg, store)
    handler = make_handler(cfg, store, poller, started_at, auth_token=auth_token, allowed_hosts={h.lower() for h in hosts})
    servers: list[ThreadingHTTPServer] = []
    try:
        for host in hosts:
            cls = _IPv6ThreadingHTTPServer if ":" in host else ThreadingHTTPServer
            servers.append(cls((host, cfg.bind_port), handler))
    except Exception:
        for srv in servers:
            srv.server_close()
        store.close()
        raise

    started_servers: list[ThreadingHTTPServer] = []
    started_lock = threading.Lock()
    stop_requested = threading.Event()

    def shutdown_handler(_signum, _frame):
        stop_requested.set()
        with started_lock:
            targets = list(started_servers)
        for srv in targets:
            threading.Thread(target=srv.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, shutdown_handler)
    signal.signal(signal.SIGINT, shutdown_handler)

    poller.start()
    bound = ", ".join(f"http://[{h}]:{cfg.bind_port}" if ":" in h else f"http://{h}:{cfg.bind_port}" for h in hosts)
    print(f"annona-daemon listening on {bound} poll={cfg.poll_interval_sec}s db={cfg.db_path}", flush=True)

    def serve_one(srv: ThreadingHTTPServer) -> None:
        with started_lock:
            if stop_requested.is_set():
                return
            started_servers.append(srv)
        srv.serve_forever()

    extra = [threading.Thread(target=serve_one, args=(srv,), daemon=True) for srv in servers[1:]]
    for th in extra:
        th.start()
    try:
        serve_one(servers[0])
    finally:
        with started_lock:
            targets = [s for s in started_servers if s is not servers[0]]
        for srv in targets:
            srv.shutdown()
        for th in extra:
            th.join(timeout=5)
        poller.stop()
        store.close()
        for srv in servers:
            srv.server_close()


if __name__ == "__main__":
    run_daemon()
