"""Weekly quota pacing governor, 3-tier operating modes, and task-aware provider routing."""

import math
import time

WEEK_SECONDS = 7 * 24 * 3600
FIVE_HOUR_SECONDS = 5 * 3600
FALLBACK_FIVE_HOUR_WAIT_SECONDS = 1800

MODE_PRIORITY = {
    "SURGE": 4,
    "ACCELERATE": 3,
    "ON_PACE": 2,
    "CONSERVE": 1,
    "COOLDOWN": 0,
    "OBSERVE_ONLY": -1,
}

OPERATING_MODE_PRIORITY = {
    "BURN": 2,
    "STANDARD": 1,
    "ECONOMY": 0,
}

TASK_POOL_PREFERENCES: dict[str, tuple[str, ...]] = {
    "code": ("claude", "antigravity-3p", "antigravity-gemini", "cursor-grok"),
    "architecture": ("claude", "antigravity-3p", "antigravity-gemini"),
    "review": ("cursor-grok", "antigravity-gemini", "claude", "antigravity-3p"),
    "research": ("cursor-grok", "antigravity-gemini", "claude"),
    "general": ("claude", "antigravity-gemini", "antigravity-3p", "cursor-grok"),
}


def _finite_float(value: object) -> float | None:
    if value is None or isinstance(value, bool):
        return None
    try:
        num = float(value)
    except (TypeError, ValueError):
        return None
    return num if math.isfinite(num) else None


def format_countdown(seconds: float | None) -> str:
    num = _finite_float(seconds)
    if num is None:
        return "unknown"
    total = max(0, int(round(num)))
    days, rem = divmod(total, 86400)
    hours, rem = divmod(rem, 3600)
    minutes, secs = divmod(rem, 60)
    if days > 0:
        return f"{days}d {hours:02d}h"
    if hours > 0:
        return f"{hours}h {minutes:02d}m"
    if minutes > 0:
        return f"{minutes}m {secs:02d}s"
    return f"{secs}s"


def _build_subagent_policy(mode: str, min_subagents: int | None, max_subagents: int | None) -> tuple[str, dict]:
    if mode in ("SURGE", "ACCELERATE"):
        return (
            "BURN",
            {
                "operating_mode": "BURN",
                "min_subagents": min_subagents,
                "max_subagents": None,
                "work_granularity": "split_parallel",
                "consolidate_tasks": False,
                "offload_recommended": False,
                "offload_to_pool": None,
                "offload_targets": [],
                "guidance": (
                    f"BURN mode: quota surplus accumulated. Keep at least {min_subagents} active parallel subagents "
                    "(no upper cap) on real backlog tasks, deep reviews, and verification suites to burn surplus toward <=10% remaining."
                ),
            },
        )
    if mode == "ON_PACE":
        return (
            "STANDARD",
            {
                "operating_mode": "STANDARD",
                "min_subagents": None,
                "max_subagents": None,
                "work_granularity": "balanced",
                "consolidate_tasks": False,
                "offload_recommended": False,
                "offload_to_pool": None,
                "offload_targets": [],
                "guidance": (
                    "STANDARD mode: quota is on pace. No artificial subagent count limit; size delegation naturally for the task."
                ),
            },
        )
    if mode in ("COOLDOWN", "OBSERVE_ONLY"):
        is_cooldown = mode == "COOLDOWN"
        return (
            "ECONOMY",
            {
                "operating_mode": "ECONOMY",
                "min_subagents": None,
                "max_subagents": 0,
                "work_granularity": "consolidate_single_agent",
                "consolidate_tasks": True,
                "offload_recommended": True,
                "offload_to_pool": None,
                "offload_targets": [],
                "guidance": (
                    "ECONOMY mode (COOLDOWN): quota window is saturated. Pause dispatch on this pool and offload "
                    "to another provider pool with BURN or STANDARD headroom."
                    if is_cooldown
                    else "ECONOMY mode (OBSERVE_ONLY): no percentage quota sample yet. Do not dispatch automated "
                    "subagent bursts until metered or calibrated via annona_anchor; offload to a metered pool."
                ),
            },
        )
    return (
        "ECONOMY",
        {
            "operating_mode": "ECONOMY",
            "min_subagents": None,
            "max_subagents": max_subagents,
            "work_granularity": "consolidate_single_agent",
            "consolidate_tasks": True,
            "offload_recommended": True,
            "offload_to_pool": None,
            "offload_targets": [],
            "guidance": (
                f"ECONOMY mode: quota headroom is tight or unverified. Cap active subagents at {max_subagents}, "
                "consolidate larger units of work into fewer subagents to save context overhead, and offload tasks "
                "to another provider pool that has BURN or STANDARD headroom."
            ),
        },
    )


def evaluate_pool_pacing(
    *,
    used_pct: float | None,
    resets_at: float | None,
    five_hour_used_pct: float | None = None,
    five_hour_resets_at: float | None = None,
    observed_pct_per_hour: float | None = None,
    target_remaining_pct: float = 10.0,
    now_ts: float | None = None,
    weekly_reset_elapsed: bool = False,
) -> dict:
    """Compute weekly pace gap, operating mode (BURN/STANDARD/ECONOMY), and subagent policy."""
    now = time.time() if now_ts is None else now_ts
    target_rem_num = _finite_float(target_remaining_pct)
    if target_rem_num is None:
        target_rem_num = 10.0
    target_used_pct = max(50.0, min(98.0, 100.0 - target_rem_num))
    effective_target_rem = round(100.0 - target_used_pct, 1)

    used_num = _finite_float(used_pct)
    resets_num = _finite_float(resets_at)
    five_h_num = _finite_float(five_hour_used_pct)
    five_h_reset_num = _finite_float(five_hour_resets_at)
    burn_num = _finite_float(observed_pct_per_hour)
    if burn_num is not None and burn_num < 0.0:
        burn_num = None

    if five_h_reset_num is not None and five_h_reset_num <= now:
        five_h_num = 0.0 if five_h_num is not None else None
        five_h_reset_num = None

    if used_num is None:
        five_h_clamped = max(0.0, min(100.0, five_h_num)) if five_h_num is not None else None
        operating_mode, subagent_policy = _build_subagent_policy("OBSERVE_ONLY", None, 0)
        return {
            "target_used_pct": round(target_used_pct, 1),
            "target_remaining_pct": effective_target_rem,
            "used_pct": None,
            "remaining_pct": None,
            "time_elapsed_pct": None,
            "ideal_used_pct": None,
            "gap_pct": None,
            "hours_until_reset": None,
            "countdown": "unknown",
            "five_hour_used_pct": round(five_h_clamped, 2) if five_h_clamped is not None else None,
            "five_hour_countdown": format_countdown(five_h_reset_num - now) if five_h_reset_num and five_h_reset_num > now else None,
            "required_pct_per_hour": None,
            "observed_pct_per_hour": None,
            "projected_used_at_reset": None,
            "projected_remaining_at_reset": None,
            "mode": "OBSERVE_ONLY",
            "operating_mode": operating_mode,
            "can_dispatch": False,
            "min_subagents": None,
            "max_subagents": 0,
            "recommended_concurrency": 0,
            "wait_seconds": 0,
            "subagent_policy": subagent_policy,
            "reason": "No percentage quota reported for this pool; observe-only until metered or anchored.",
        }

    reset_elapsed = bool(weekly_reset_elapsed) or (resets_num is not None and resets_num <= now)
    if reset_elapsed:
        clamped_used = 0.0
        resets_num = None
    else:
        clamped_used = max(0.0, min(100.0, used_num))

    remaining_pct = round(max(0.0, 100.0 - clamped_used), 2)
    five_h = max(0.0, min(100.0, five_h_num)) if five_h_num is not None else None

    seconds_until_reset: float | None = None
    hours_until_reset: float | None = None
    time_elapsed_pct: float | None = None
    ideal_used_pct: float | None = None
    gap_pct: float | None = None
    required_rate: float | None = None

    if resets_num is not None and resets_num > now:
        seconds_until_reset = max(0.0, resets_num - now)
        hours_until_reset = round(seconds_until_reset / 3600.0, 2)
        if seconds_until_reset <= WEEK_SECONDS:
            elapsed_frac = max(0.0, min(1.0, (WEEK_SECONDS - seconds_until_reset) / WEEK_SECONDS))
            time_elapsed_pct = round(elapsed_frac * 100.0, 2)
            ideal_used_pct = round(target_used_pct * elapsed_frac, 2)
            gap_pct = round(ideal_used_pct - clamped_used, 2)
        remaining_to_target = max(0.0, target_used_pct - clamped_used)
        required_rate = round(remaining_to_target / max(1.0, seconds_until_reset / 3600.0), 3)

    projected_used = None
    projected_remaining = None
    if burn_num is not None and hours_until_reset is not None:
        proj = min(100.0, max(clamped_used, clamped_used + burn_num * hours_until_reset))
        projected_used = round(proj, 2)
        projected_remaining = round(max(0.0, 100.0 - proj), 2)

    five_h_wait = 0
    if five_h_reset_num is not None and five_h_reset_num > now:
        five_h_wait = int(round(five_h_reset_num - now))
    week_wait = int(round(seconds_until_reset)) if seconds_until_reset is not None else 0

    min_subagents: int | None = None
    max_subagents: int | None = None
    if remaining_pct <= 5.0:
        mode = "COOLDOWN"
        max_subagents = 0
        wait_seconds = week_wait
        reason = f"Weekly quota nearly exhausted ({remaining_pct:.1f}% left); hold until weekly reset."
    elif five_h is not None and five_h >= 90.0:
        mode = "COOLDOWN"
        max_subagents = 0
        wait_seconds = five_h_wait if five_h_wait > 0 else FALLBACK_FIVE_HOUR_WAIT_SECONDS
        reason = f"5-hour window saturated ({five_h:.1f}% used); pause until 5h window resets."
    elif five_h is not None and five_h >= 75.0:
        mode = "CONSERVE"
        max_subagents = 5
        wait_seconds = 0
        reason = f"5-hour window elevated ({five_h:.1f}% used); switch to ECONOMY (cap 5 subagents, consolidate work, offload if spare pool exists)."
    elif remaining_pct <= effective_target_rem + 2.0:
        mode = "CONSERVE"
        max_subagents = 5
        wait_seconds = 0
        reason = f"Weekly target reached ({remaining_pct:.1f}% left vs {effective_target_rem:.0f}% target); switch to ECONOMY (cap 5 subagents, offload spare load)."
    elif gap_pct is not None and (
        gap_pct >= 15.0
        or (
            gap_pct >= 0.0
            and hours_until_reset is not None
            and hours_until_reset <= 24.0
            and remaining_pct > effective_target_rem + 10.0
        )
    ):
        mode = "SURGE"
        min_subagents = 20
        wait_seconds = 0
        reason = (
            f"Behind weekly pace by {gap_pct:+.1f}% ({remaining_pct:.1f}% left, {format_countdown(seconds_until_reset)} to reset); "
            f"BURN mode (SURGE): keep at least {min_subagents} active subagents (no upper cap) on real backlog tasks."
        )
    elif gap_pct is not None and gap_pct >= 5.0:
        mode = "ACCELERATE"
        min_subagents = 10
        wait_seconds = 0
        reason = f"Slightly behind weekly pace ({gap_pct:+.1f}%); BURN mode (ACCELERATE): keep at least {min_subagents} active subagents (no upper cap)."
    elif gap_pct is not None and gap_pct < -8.0:
        mode = "CONSERVE"
        max_subagents = 5
        wait_seconds = 0
        reason = f"Ahead of weekly pace ({gap_pct:+.1f}%); ECONOMY mode: cap at 5 subagents, consolidate scope, or offload to another pool."
    elif reset_elapsed:
        mode = "CONSERVE"
        max_subagents = 5
        wait_seconds = 0
        reason = "Weekly window reset elapsed; using ECONOMY cap (5 subagents) until fresh quota sample confirms the new cycle."
    else:
        mode = "ON_PACE"
        wait_seconds = 0
        reason = f"Tracking weekly pace toward {target_used_pct:.0f}% target ({remaining_pct:.1f}% left); STANDARD mode (no subagent limit)."

    operating_mode, subagent_policy = _build_subagent_policy(mode, min_subagents, max_subagents)
    can_dispatch = mode != "COOLDOWN"
    recommended_concurrency = min_subagents if operating_mode == "BURN" else max_subagents

    return {
        "target_used_pct": round(target_used_pct, 1),
        "target_remaining_pct": effective_target_rem,
        "used_pct": round(clamped_used, 2),
        "remaining_pct": remaining_pct,
        "time_elapsed_pct": time_elapsed_pct,
        "ideal_used_pct": ideal_used_pct,
        "gap_pct": gap_pct,
        "hours_until_reset": hours_until_reset,
        "countdown": format_countdown(seconds_until_reset),
        "five_hour_used_pct": round(five_h, 2) if five_h is not None else None,
        "five_hour_countdown": format_countdown(five_h_wait) if five_h_wait > 0 else None,
        "required_pct_per_hour": required_rate,
        "observed_pct_per_hour": round(burn_num, 3) if burn_num is not None else None,
        "projected_used_at_reset": projected_used,
        "projected_remaining_at_reset": projected_remaining,
        "mode": mode,
        "operating_mode": operating_mode,
        "can_dispatch": can_dispatch,
        "min_subagents": min_subagents,
        "max_subagents": max_subagents,
        "recommended_concurrency": recommended_concurrency,
        "wait_seconds": wait_seconds,
        "subagent_policy": subagent_policy,
        "reason": reason,
    }


def apply_cross_provider_offload(pools: list[dict]) -> list[dict]:
    """Attach cross-provider offload targets to ECONOMY pools when other pools have extra headroom."""
    donors = []
    for pool in pools:
        pacing = pool.get("pacing") or {}
        op_mode = pacing.get("operating_mode")
        if op_mode in ("BURN", "STANDARD") and pacing.get("can_dispatch"):
            gap = _finite_float(pacing.get("gap_pct")) or 0.0
            donors.append(
                {
                    "pool_id": pool["pool_id"],
                    "label": pool.get("label") or pool["pool_id"],
                    "provider": pool.get("provider"),
                    "operating_mode": op_mode,
                    "mode": pacing.get("mode"),
                    "gap_pct": pacing.get("gap_pct"),
                    "remaining_pct": pacing.get("remaining_pct"),
                    "min_subagents": pacing.get("min_subagents"),
                    "max_subagents": pacing.get("max_subagents"),
                    "models": pool.get("models") or [],
                    "_sort": (OPERATING_MODE_PRIORITY.get(op_mode, 0), gap),
                }
            )
    donors.sort(key=lambda d: d["_sort"], reverse=True)
    clean_donors = [{k: v for k, v in d.items() if k != "_sort"} for d in donors]

    for pool in pools:
        pacing = pool.get("pacing") or {}
        policy = pacing.get("subagent_policy")
        if not isinstance(policy, dict):
            continue
        if pacing.get("operating_mode") == "ECONOMY":
            targets = [d for d in clean_donors if d["pool_id"] != pool["pool_id"]]
            policy["offload_targets"] = targets
            policy["offload_to_pool"] = targets[0]["pool_id"] if targets else None
        else:
            policy["offload_targets"] = []
            policy["offload_to_pool"] = None
    return pools


def recommend_routing(pools: list[dict], task_kind: str = "general", urgency: str = "normal") -> dict:
    """Rank eligible subscription pools, expose BURN/STANDARD/ECONOMY mode, and signal cross-provider offload."""
    kind = task_kind if task_kind in TASK_POOL_PREFERENCES else "general"
    preferred_order = TASK_POOL_PREFERENCES[kind]
    by_id = {p["pool_id"]: p for p in pools}

    candidates = []
    for rank_idx, pid in enumerate(preferred_order):
        pool = by_id.get(pid)
        if not pool:
            continue
        pacing = pool.get("pacing") or {}
        mode = pacing.get("mode") or "OBSERVE_ONLY"
        op_mode = pacing.get("operating_mode") or (
            "BURN" if mode in ("SURGE", "ACCELERATE") else ("STANDARD" if mode == "ON_PACE" else "ECONOMY")
        )
        can_dispatch = bool(pacing.get("can_dispatch", False))
        gap = _finite_float(pacing.get("gap_pct"))
        if mode == "COOLDOWN" and urgency != "high":
            continue
        if mode == "OBSERVE_ONLY" and urgency != "high":
            continue
        score = MODE_PRIORITY.get(mode, -1) * 100.0 + (gap if gap is not None else 0.0) - rank_idx * 8.0
        if urgency == "high":
            score += (len(preferred_order) - rank_idx) * 20.0
        policy = pacing.get("subagent_policy") or _build_subagent_policy(
            mode,
            pacing.get("min_subagents"),
            pacing.get("max_subagents"),
        )[1]
        candidates.append(
            {
                "pool_id": pid,
                "label": pool.get("label") or pid,
                "provider": pool.get("provider"),
                "models": pool.get("models") or [],
                "mode": mode,
                "operating_mode": op_mode,
                "can_dispatch": can_dispatch,
                "remaining_pct": pacing.get("remaining_pct"),
                "gap_pct": gap,
                "min_subagents": pacing.get("min_subagents"),
                "max_subagents": pacing.get("max_subagents"),
                "recommended_concurrency": pacing.get("recommended_concurrency"),
                "wait_seconds": pacing.get("wait_seconds", 0),
                "subagent_policy": policy,
                "score": round(score, 2),
                "reason": pacing.get("reason") or "",
            }
        )

    candidates.sort(key=lambda item: (item["can_dispatch"], item["score"]), reverse=True)
    primary = candidates[0] if candidates else None

    preferred_pool = next((by_id[pid] for pid in preferred_order if pid in by_id), None)
    offloaded_from = None
    offload_reason = None
    if primary and preferred_pool and primary["pool_id"] != preferred_pool["pool_id"]:
        pref_pacing = preferred_pool.get("pacing") or {}
        pref_op = pref_pacing.get("operating_mode") or "ECONOMY"
        if pref_op == "ECONOMY" and primary["operating_mode"] in ("BURN", "STANDARD"):
            offloaded_from = preferred_pool["pool_id"]
            offload_reason = (
                f"Primary pool '{offloaded_from}' is in ECONOMY ({pref_pacing.get('mode')}); "
                f"offloading '{kind}' workload to '{primary['pool_id']}' ({primary['operating_mode']} mode)."
            )

    return {
        "task_kind": kind,
        "urgency": urgency,
        "operating_mode": primary["operating_mode"] if primary else "ECONOMY",
        "subagent_policy": primary["subagent_policy"] if primary else _build_subagent_policy("COOLDOWN", None, 0)[1],
        "offloaded_from": offloaded_from,
        "offload_reason": offload_reason,
        "recommended": primary,
        "candidates": candidates,
    }
