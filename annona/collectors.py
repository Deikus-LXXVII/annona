"""ToS-safe, read-only quota collectors using official CLIs and local T3 Code usage caches."""

import datetime as dt
import json
import math
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError

from annona import __version__
from annona.config import AnnonaConfig
from annona.pacing import apply_cross_provider_offload, evaluate_pool_pacing
from annona.store import AnnonaStore

SCRUB_RE = re.compile(
    r"(?i)(Bearer\s+[A-Za-z0-9._~+/=-]{12,}|ya29\.[0-9A-Za-z_-]{16,}|"
    r"sk-(?:ant-|proj-|live-|test-)?[A-Za-z0-9_-]{16,}|"
    r"github_pat_[A-Za-z0-9_]{20,}|gh[pousr]_[A-Za-z0-9]{20,}|hf_[A-Za-z0-9]{20,}|"
    r"(?:AKIA|ASIA)[0-9A-Z]{16}|"
    r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,})"
)

STRIPPED_SUBPROCESS_ENV_KEYS = frozenset(
    {"ANNONA_TOKEN", "FORNAX_TOKEN", "TABULARIUM_TOKEN", "T3_MEMORY_TOKEN"}
)

_T3_SUMMARY_CACHE: dict[str, tuple[int, int, str, dict]] = {}


def scrub_text(text: str) -> str:
    return SCRUB_RE.sub("[REDACTED]", text or "")[:400]


def _finite_float(raw: object, default: float | None = None) -> float | None:
    if raw is None or isinstance(raw, bool):
        return default
    try:
        val = float(raw)
    except (TypeError, ValueError):
        return default
    return val if math.isfinite(val) else default


def _safe_int(raw: object, default: int = 0) -> int:
    num = _finite_float(raw)
    return int(round(num)) if num is not None else default


def _sanitized_subprocess_env() -> dict[str, str]:
    return {k: v for k, v in os.environ.items() if k not in STRIPPED_SUBPROCESS_ENV_KEYS}


def _slugify_group_name(name: str) -> str:
    slug = re.sub(r"[^a-z0-9]+", "-", (name or "").lower()).strip("-")
    return slug[:32] or "other"


def parse_iso_timestamp(raw: str | float | int | None) -> float | None:
    if raw is None or isinstance(raw, bool):
        return None
    if isinstance(raw, (int, float)):
        val = float(raw)
        if not math.isfinite(val) or val <= 0:
            return None
        return val / 1000.0 if val > 1e12 else val
    text = str(raw).strip()
    if not text:
        return None
    try:
        parsed = dt.datetime.fromisoformat(text.replace("Z", "+00:00"))
        ts = parsed.timestamp()
        return ts if math.isfinite(ts) and ts > 86400 else None
    except ValueError:
        return None


def _run_json_command(argv: list[str], timeout: int = 20) -> tuple[bool, dict | None, str | None]:
    try:
        proc = subprocess.run(
            argv,
            capture_output=True,
            text=True,
            errors="replace",
            timeout=timeout,
            env=_sanitized_subprocess_env(),
        )
    except FileNotFoundError:
        return False, None, f"binary not found: {argv[0]}"
    except subprocess.TimeoutExpired:
        return False, None, f"command timed out after {timeout}s"
    except OSError as exc:
        return False, None, scrub_text(str(exc))

    raw = (proc.stdout or "").strip()
    if proc.returncode != 0:
        err = scrub_text((proc.stderr or raw) or f"exit code {proc.returncode}")
        return False, None, err
    if not raw:
        return False, None, "empty output"
    try:
        data = json.loads(raw)
        return (isinstance(data, dict), data if isinstance(data, dict) else None, None if isinstance(data, dict) else "non-object JSON")
    except json.JSONDecodeError:
        for line in reversed(raw.splitlines()):
            s = line.strip()
            if s.startswith("{") and s.endswith("}"):
                try:
                    data = json.loads(s)
                    if isinstance(data, dict):
                        return True, data, None
                except json.JSONDecodeError:
                    continue
        return False, None, "failed to parse JSON output"


def _empty_spend_entry() -> dict:
    return {
        "cost_7d_usd": 0.0,
        "cost_24h_usd": 0.0,
        "cache_savings_7d_usd": 0.0,
        "records_7d": 0,
        "models_7d": {},
    }


def _add_spend_bucket(entry: dict, *, cost: float, savings: float, recs: int, model: str, is_today: bool) -> None:
    entry["cost_7d_usd"] += cost
    entry["cache_savings_7d_usd"] += savings
    entry["records_7d"] += recs
    entry["models_7d"][model] = round(entry["models_7d"].get(model, 0.0) + cost, 2)
    if is_today:
        entry["cost_24h_usd"] += cost


def _finalize_spend_map(spend_map: dict[str, dict]) -> None:
    for entry in spend_map.values():
        entry["cost_7d_usd"] = round(entry["cost_7d_usd"], 2)
        entry["cost_24h_usd"] = round(entry["cost_24h_usd"], 2)
        entry["cache_savings_7d_usd"] = round(entry["cache_savings_7d_usd"], 2)
        top_models = sorted(entry["models_7d"].items(), key=lambda kv: kv[1], reverse=True)[:5]
        entry["models_7d"] = dict(top_models)


def collect_t3_usage_summary(userdata_dir: Path) -> dict:
    """Read T3 Code's local usage-summary-cache-v1.json for today and rolling 7-day spend context."""
    cache_path = userdata_dir / "usage-summary-cache-v1.json"
    if not cache_path.is_file():
        return {"ok": False, "by_provider": {}, "by_pool": {}, "error": "usage-summary-cache-v1.json not found"}
    cache_key = str(cache_path)
    try:
        st = cache_path.stat()
    except OSError as exc:
        return {"ok": False, "by_provider": {}, "by_pool": {}, "error": scrub_text(str(exc))}
    cached = _T3_SUMMARY_CACHE.get(cache_key)
    utc_day = dt.datetime.now(dt.timezone.utc).date().isoformat()
    if cached and cached[0] == st.st_mtime_ns and cached[1] == st.st_size and cached[2] == utc_day:
        return cached[3]
    try:
        raw = json.loads(cache_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        return {"ok": False, "by_provider": {}, "by_pool": {}, "error": scrub_text(str(exc))}

    entries = raw.get("entries") if isinstance(raw, dict) else None
    if not isinstance(entries, list) or not entries:
        return {"ok": False, "by_provider": {}, "by_pool": {}, "error": "empty summary entries"}
    summary = entries[0].get("summary") if isinstance(entries[0], dict) else None
    if not isinstance(summary, dict):
        return {"ok": False, "by_provider": {}, "by_pool": {}, "error": "missing summary object"}

    tz_name = str(summary.get("timeZone") or "").strip()
    tz: dt.tzinfo = dt.timezone.utc
    if tz_name:
        try:
            tz = ZoneInfo(tz_name)
        except (ZoneInfoNotFoundError, ValueError):
            tz = dt.timezone.utc
    today = dt.datetime.now(tz).date()
    cutoff_7d = (today - dt.timedelta(days=6)).isoformat()
    today_iso = today.isoformat()

    by_provider: dict[str, dict] = {}
    by_pool: dict[str, dict] = {}
    for bucket in summary.get("buckets") or []:
        if not isinstance(bucket, dict):
            continue
        day = str(bucket.get("day") or "")
        prov = str(bucket.get("provider") or "").lower().strip()
        if not prov or day < cutoff_7d:
            continue
        cost = max(0.0, _finite_float(bucket.get("costUsd"), 0.0) or 0.0)
        savings = max(0.0, _finite_float(bucket.get("cacheSavingsUsd"), 0.0) or 0.0)
        recs = max(0, _safe_int(bucket.get("records"), 0))
        model = str(bucket.get("model") or "unknown")
        is_today = day >= today_iso

        prov_entry = by_provider.setdefault(prov, _empty_spend_entry())
        _add_spend_bucket(prov_entry, cost=cost, savings=savings, recs=recs, model=model, is_today=is_today)

        if prov == "antigravity":
            low_model = model.lower()
            pool_key = "antigravity-3p" if ("claude" in low_model or "gpt" in low_model) else "antigravity-gemini"
        elif prov in ("cursor", "grok"):
            pool_key = "cursor-grok"
        else:
            pool_key = prov
        pool_entry = by_pool.setdefault(pool_key, _empty_spend_entry())
        _add_spend_bucket(pool_entry, cost=cost, savings=savings, recs=recs, model=model, is_today=is_today)

    _finalize_spend_map(by_provider)
    _finalize_spend_map(by_pool)

    result = {
        "ok": True,
        "read_at": summary.get("readAt"),
        "by_provider": by_provider,
        "by_pool": by_pool,
    }
    _T3_SUMMARY_CACHE[cache_key] = (st.st_mtime_ns, st.st_size, utc_day, result)
    return result


def collect_claude(cfg: AnnonaConfig, *, live_probe: bool = False) -> dict:
    """Collect exact Claude Code 5h and 7d subscription quotas via claude-quota CLI."""
    subcmd = "probe" if live_probe else "status"
    ok, data, err = _run_json_command([cfg.claude_quota_bin, subcmd, "--json"], timeout=35 if live_probe else 15)
    if not ok or not data:
        return {
            "pool_id": "claude",
            "label": "Claude Code",
            "provider": "claude",
            "models": ["claude-opus-5-5", "claude-sonnet-5-5", "claude-fable-5-2", "claude-haiku-5-5"],
            "ok": False,
            "source": "claude-quota",
            "confidence": "unavailable",
            "error": err,
            "used_pct": None,
            "resets_at": None,
            "five_hour_used_pct": None,
            "five_hour_resets_at": None,
        }
    now = time.time()
    seven = data.get("seven_day") if isinstance(data.get("seven_day"), dict) else {}
    five = data.get("five_hour") if isinstance(data.get("five_hour"), dict) else {}
    used_7d = _finite_float(seven.get("used_percentage"))
    resets_7d = parse_iso_timestamp(seven.get("resets_at"))
    weekly_reset_elapsed = bool(seven.get("reset_elapsed")) or (resets_7d is not None and resets_7d <= now)
    if weekly_reset_elapsed:
        used_7d = 0.0
        resets_7d = None
    used_5h = _finite_float(five.get("used_percentage"))
    resets_5h = parse_iso_timestamp(five.get("resets_at"))
    if five.get("reset_elapsed") or (resets_5h is not None and resets_5h <= now):
        used_5h = 0.0
        resets_5h = None
    return {
        "pool_id": "claude",
        "label": "Claude Code",
        "provider": "claude",
        "models": ["claude-opus-5-5", "claude-sonnet-5-5", "claude-fable-5-2", "claude-haiku-5-5"],
        "ok": True,
        "source": f"claude-quota:{seven.get('source') or subcmd}",
        "confidence": "exact_cli" if used_7d is not None else "unavailable",
        "error": None,
        "used_pct": used_7d,
        "resets_at": resets_7d,
        "weekly_reset_elapsed": weekly_reset_elapsed,
        "five_hour_used_pct": used_5h,
        "five_hour_resets_at": resets_5h,
        "observed_at": parse_iso_timestamp(seven.get("observed_at")),
        "local_usage_24h": data.get("local_usage_24h") if isinstance(data.get("local_usage_24h"), dict) else {},
    }


def parse_agy_usage_payload(data: dict, *, now_ts: float | None = None) -> list[dict]:
    """Parse official `agy usage --json` output into Gemini and 3P Claude/GPT quota pools."""
    cmd = data.get("command") if isinstance(data, dict) else None
    cmd_data = cmd.get("data") if isinstance(cmd, dict) else None
    groups = cmd_data.get("groups") if isinstance(cmd_data, dict) else None
    if not isinstance(groups, list):
        return []

    now = time.time() if now_ts is None else now_ts
    seen_ids: set[str] = set()
    pools: list[dict] = []
    for grp in groups:
        if not isinstance(grp, dict):
            continue
        gname = str(grp.get("name") or "")
        low = gname.lower()
        buckets = grp.get("buckets") or []
        weekly = next((b for b in buckets if isinstance(b, dict) and b.get("window") == "weekly"), None)
        five_h = next((b for b in buckets if isinstance(b, dict) and b.get("window") == "5h"), None)

        if "gemini" in low:
            base_id = "antigravity-gemini"
            label = "Antigravity · Gemini"
            models = ["gemini-4-neon", "gemini-4-carbon", "gemini-4-hydrogen", "gemini-pro-orchestrator-neon"]
        elif "claude" in low or "gpt" in low:
            base_id = "antigravity-3p"
            label = "Antigravity · Claude/GPT"
            models = ["claude-opus-5-5", "claude-sonnet-5-5"]
        else:
            base_id = f"antigravity-{_slugify_group_name(gname)}"
            label = f"Antigravity · {gname}" if gname else "Antigravity · Other"
            models = []

        pool_id = base_id
        suffix = 2
        while pool_id in seen_ids:
            pool_id = f"{base_id}-{suffix}"
            suffix += 1
        seen_ids.add(pool_id)

        used_7d = None
        resets_7d = None
        weekly_reset_elapsed = False
        rem_raw = _finite_float(weekly.get("remaining_fraction")) if weekly else None
        if rem_raw is not None:
            rem = max(0.0, min(1.0, rem_raw))
            used_7d = round((1.0 - rem) * 100.0, 2)
            resets_7d = parse_iso_timestamp(weekly.get("reset_time"))
            if resets_7d is not None and resets_7d <= now:
                used_7d = 0.0
                resets_7d = None
                weekly_reset_elapsed = True

        used_5h = None
        resets_5h = None
        rem5_raw = _finite_float(five_h.get("remaining_fraction")) if five_h else None
        if rem5_raw is not None:
            rem5 = max(0.0, min(1.0, rem5_raw))
            used_5h = round((1.0 - rem5) * 100.0, 2)
            resets_5h = parse_iso_timestamp(five_h.get("reset_time"))
            if resets_5h is not None and resets_5h <= now:
                used_5h = 0.0
                resets_5h = None

        pools.append(
            {
                "pool_id": pool_id,
                "label": label,
                "provider": "antigravity",
                "models": models,
                "ok": used_7d is not None,
                "source": "agy-usage-json",
                "confidence": "exact_cli" if used_7d is not None else "unavailable",
                "error": None if used_7d is not None else "missing weekly bucket",
                "used_pct": used_7d,
                "resets_at": resets_7d,
                "weekly_reset_elapsed": weekly_reset_elapsed,
                "five_hour_used_pct": used_5h,
                "five_hour_resets_at": resets_5h,
            }
        )
    return pools


def collect_antigravity(cfg: AnnonaConfig, *, now_ts: float | None = None) -> list[dict]:
    """Collect official Antigravity weekly and 5-hour quotas via `agy usage --json`."""
    ok, data, err = _run_json_command([cfg.agy_bin, "usage", "--json"], timeout=20)
    if not ok or not data:
        return [
            {
                "pool_id": "antigravity-gemini",
                "label": "Antigravity · Gemini",
                "provider": "antigravity",
                "models": ["gemini-4-neon", "gemini-4-carbon", "gemini-4-hydrogen"],
                "ok": False,
                "source": "agy-usage-json",
                "confidence": "unavailable",
                "error": err,
                "used_pct": None,
                "resets_at": None,
                "five_hour_used_pct": None,
                "five_hour_resets_at": None,
            }
        ]
    parsed = parse_agy_usage_payload(data, now_ts=now_ts)
    if parsed:
        return parsed
    return [
        {
            "pool_id": "antigravity-gemini",
            "label": "Antigravity · Gemini",
            "provider": "antigravity",
            "models": ["gemini-4-neon"],
            "ok": False,
            "source": "agy-usage-json",
            "confidence": "unavailable",
            "error": "unexpected agy usage JSON shape",
            "used_pct": None,
            "resets_at": None,
            "five_hour_used_pct": None,
            "five_hour_resets_at": None,
        }
    ]


def collect_cursor_grok(cfg: AnnonaConfig, t3_summary: dict, anchor: dict | None = None, *, now_ts: float | None = None) -> dict:
    """Collect Cursor/Grok Build local usage telemetry and optional manual calibration anchor."""
    pool_spend = (t3_summary.get("by_pool") or {}).get("cursor-grok") or {}
    cost_7d = round(_finite_float(pool_spend.get("cost_7d_usd"), 0.0) or 0.0, 2)
    cost_24h = round(_finite_float(pool_spend.get("cost_24h_usd"), 0.0) or 0.0, 2)

    used_pct = None
    resets_at = None
    source = "t3-local-cache"
    confidence = "tokens_only"

    now = time.time() if now_ts is None else now_ts
    anchor_reset = _finite_float((anchor or {}).get("resets_at"))
    anchor_used = _finite_float((anchor or {}).get("used_pct"))
    if anchor and anchor_reset is not None and anchor_reset > now and anchor_used is not None:
        used_pct = anchor_used
        resets_at = anchor_reset
        source = "anchored"
        confidence = "anchored_manual"

    return {
        "pool_id": "cursor-grok",
        "label": "Grok Build / Cursor",
        "provider": "cursor",
        "models": ["grok-4.7", "grok-4.6", "composer-2.5"],
        "ok": True,
        "source": source,
        "confidence": confidence,
        "error": None,
        "used_pct": used_pct,
        "resets_at": resets_at,
        "five_hour_used_pct": None,
        "five_hour_resets_at": None,
        "spend": {
            "cost_7d_usd": cost_7d,
            "cost_24h_usd": cost_24h,
            "cache_savings_7d_usd": round(_finite_float(pool_spend.get("cache_savings_7d_usd"), 0.0) or 0.0, 2),
            "records_7d": _safe_int(pool_spend.get("records_7d"), 0),
        },
    }


def collect_opencode(cfg: AnnonaConfig) -> dict:
    """Collect OpenCode 7-day local stats via `opencode stats --days 7 --json`."""
    ok, data, err = _run_json_command([cfg.opencode_bin, "stats", "--days", "7", "--json"], timeout=15)
    tokens = (data or {}).get("tokens") if isinstance((data or {}).get("tokens"), dict) else {}
    return {
        "pool_id": "opencode",
        "label": "OpenCode",
        "provider": "opencode",
        "models": ["opencode-go"],
        "ok": ok,
        "source": "opencode-stats-json",
        "confidence": "tokens_only" if ok else "unavailable",
        "error": err if not ok else None,
        "used_pct": None,
        "resets_at": None,
        "five_hour_used_pct": None,
        "five_hour_resets_at": None,
        "activity_7d": {
            "sessions": _safe_int((data or {}).get("sessions"), 0),
            "prompts": _safe_int((data or {}).get("prompts"), 0),
            "input_tokens": _safe_int(tokens.get("input"), 0),
            "output_tokens": _safe_int(tokens.get("output"), 0),
            "reasoning_tokens": _safe_int(tokens.get("reasoning"), 0),
        }
        if ok
        else None,
    }


def _read_fornax_token() -> str:
    env_tok = os.environ.get("FORNAX_TOKEN", "").strip()
    if env_tok:
        return env_tok
    if sys.platform == "darwin":
        try:
            proc = subprocess.run(
                ["security", "find-generic-password", "-s", "fornax-token", "-w"],
                capture_output=True,
                text=True,
                timeout=3,
                env=_sanitized_subprocess_env(),
            )
            if proc.returncode == 0 and proc.stdout.strip():
                return proc.stdout.strip()
        except (OSError, subprocess.SubprocessError):
            pass
    return ""


class _NoAuthCrossOriginRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        redirected = super().redirect_request(req, fp, code, msg, headers, newurl)
        if redirected is None:
            return None
        old_p = urllib.parse.urlparse(req.full_url)
        new_p = urllib.parse.urlparse(redirected.full_url)
        if (old_p.scheme, old_p.hostname, old_p.port) != (new_p.scheme, new_p.hostname, new_p.port):
            redirected.remove_header("Authorization")
            redirected.remove_header("authorization")
        return redirected


def collect_fornax_companion(cfg: AnnonaConfig) -> dict | None:
    """Optionally read local Fornax Colab CU telemetry as a companion compute card."""
    if not cfg.fornax_url:
        return None
    url = cfg.fornax_url.rstrip("/") + "/api/overview"
    headers = {"Accept": "application/json"}
    token = _read_fornax_token()
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, headers=headers)
    opener = urllib.request.build_opener(_NoAuthCrossOriginRedirectHandler)
    try:
        with opener.open(req, timeout=3) as resp:
            data = json.loads(resp.read().decode("utf-8"))
        if not isinstance(data, dict):
            return None
        usage = data.get("usage") if isinstance(data.get("usage"), dict) else {}
        return {
            "ok": True,
            "balance_cu": _finite_float(usage.get("balance_cu")),
            "active_sessions": _safe_int(data.get("active_sessions_count"), 0),
            "active_jobs": _safe_int(data.get("active_jobs_count"), 0),
            "usage_rate_cu_per_hour": _finite_float(usage.get("usage_rate_cu_per_hour")),
        }
    except (urllib.error.URLError, TimeoutError, json.JSONDecodeError, OSError, ValueError):
        return None


def collect_overview(
    cfg: AnnonaConfig,
    store: AnnonaStore,
    *,
    probe_claude: bool = False,
) -> dict:
    """Gather all quota pools, enrich with T3 spend and pacing targets, and persist snapshot."""
    now = time.time()
    t3_summary = collect_t3_usage_summary(cfg.t3_userdata_dir)
    anchors = store.list_anchors()

    claude_pool = collect_claude(cfg, live_probe=probe_claude)
    agy_pools = collect_antigravity(cfg, now_ts=now)
    cursor_pool = collect_cursor_grok(cfg, t3_summary, anchor=anchors.get("cursor-grok"), now_ts=now)
    opencode_pool = collect_opencode(cfg)

    raw_pools = [claude_pool, *agy_pools, cursor_pool, opencode_pool]
    by_pool = t3_summary.get("by_pool") or {}
    by_prov = t3_summary.get("by_provider") or {}

    enriched_pools: list[dict] = []
    for pool in raw_pools:
        pid = pool["pool_id"]
        prov = pool["provider"]
        if "spend" not in pool:
            if pid in by_pool:
                pool_spend = by_pool[pid]
            elif prov != "antigravity":
                pool_spend = by_prov.get(prov) or {}
            else:
                pool_spend = {}
            pool["spend"] = {
                "cost_7d_usd": pool_spend.get("cost_7d_usd", 0.0),
                "cost_24h_usd": pool_spend.get("cost_24h_usd", 0.0),
                "cache_savings_7d_usd": pool_spend.get("cache_savings_7d_usd", 0.0),
                "records_7d": pool_spend.get("records_7d", 0),
            }

        anchor = anchors.get(pid)
        anchor_reset = _finite_float((anchor or {}).get("resets_at"))
        anchor_used = _finite_float((anchor or {}).get("used_pct"))
        if pool.get("used_pct") is None and anchor and anchor_reset is not None and anchor_reset > now and anchor_used is not None:
            pool["used_pct"] = anchor_used
            pool["resets_at"] = anchor_reset
            pool["source"] = "anchored"
            pool["confidence"] = "anchored_manual"

        burn_rate = store.observed_burn_rate_pct_per_hour(pid, lookback_hours=24.0)
        pool["pacing"] = evaluate_pool_pacing(
            used_pct=pool.get("used_pct"),
            resets_at=pool.get("resets_at"),
            five_hour_used_pct=pool.get("five_hour_used_pct"),
            five_hour_resets_at=pool.get("five_hour_resets_at"),
            observed_pct_per_hour=burn_rate,
            target_remaining_pct=cfg.target_remaining_pct,
            now_ts=now,
            weekly_reset_elapsed=bool(pool.get("weekly_reset_elapsed")),
        )
        enriched_pools.append(pool)

    apply_cross_provider_offload(enriched_pools)
    surge_pools = [p["pool_id"] for p in enriched_pools if p["pacing"]["mode"] in ("SURGE", "ACCELERATE")]
    cooldown_pools = [p["pool_id"] for p in enriched_pools if p["pacing"]["mode"] == "COOLDOWN"]
    op_buckets = {
        "BURN": [p["pool_id"] for p in enriched_pools if p["pacing"]["operating_mode"] == "BURN"],
        "STANDARD": [p["pool_id"] for p in enriched_pools if p["pacing"]["operating_mode"] == "STANDARD"],
        "ECONOMY": [p["pool_id"] for p in enriched_pools if p["pacing"]["operating_mode"] == "ECONOMY"],
    }
    if cooldown_pools:
        global_op_mode = "ECONOMY"
    elif op_buckets["BURN"]:
        global_op_mode = "BURN"
    elif op_buckets["STANDARD"]:
        global_op_mode = "STANDARD"
    else:
        global_op_mode = "ECONOMY"
    overview = {
        "version": __version__,
        "ts": now,
        "target_remaining_pct": cfg.target_remaining_pct,
        "summary": {
            "total_pools": len(enriched_pools),
            "tracked_pct_pools": sum(1 for p in enriched_pools if p["pacing"]["used_pct"] is not None),
            "global_operating_mode": global_op_mode,
            "operating_modes": op_buckets,
            "surge_pools": surge_pools,
            "cooldown_pools": cooldown_pools,
            "t3_summary_read_at": t3_summary.get("read_at"),
        },
        "pools": enriched_pools,
        "colab": collect_fornax_companion(cfg),
    }
    store.record_snapshot(overview)
    return overview
