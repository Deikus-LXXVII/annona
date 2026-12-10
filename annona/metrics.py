"""Prometheus text-format exposition exporter for Annona."""

import math

from annona.pacing import MODE_PRIORITY, OPERATING_MODE_PRIORITY


def _esc(val: str) -> str:
    return str(val).replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")


def _finite(val: object) -> float | None:
    if val is None or isinstance(val, bool):
        return None
    try:
        num = float(val)
    except (TypeError, ValueError):
        return None
    return num if math.isfinite(num) else None


def render_prometheus_metrics(overview: dict | None) -> str:
    """Render latest Annona quota pools and pacing metrics in Prometheus text exposition format."""
    if not overview:
        return ""
    pools = overview.get("pools") or []
    lines: list[str] = []

    def emit(metric: str, help_text: str, samples: list[tuple[str, float | int]]) -> None:
        if not samples:
            return
        lines.append(f"# HELP {metric} {help_text}")
        lines.append(f"# TYPE {metric} gauge")
        for labels, val in samples:
            lines.append(f"{metric}{{{labels}}} {val}")

    used_s, rem_s, ideal_s, gap_s, five_s, hrs_s, proj_s, conc_s, min_s, max_s, mode_s, op_mode_s, cost_s = (
        [], [], [], [], [], [], [], [], [], [], [], [], []
    )

    for p in pools:
        pid = _esc(p.get("pool_id") or "unknown")
        prov = _esc(p.get("provider") or "unknown")
        lbl = f'pool="{pid}",provider="{prov}"'
        pacing = p.get("pacing") or {}
        spend = p.get("spend") or {}

        for raw_val, target in (
            (pacing.get("used_pct"), used_s),
            (pacing.get("remaining_pct"), rem_s),
            (pacing.get("ideal_used_pct"), ideal_s),
            (pacing.get("gap_pct"), gap_s),
            (pacing.get("five_hour_used_pct"), five_s),
            (pacing.get("hours_until_reset"), hrs_s),
            (pacing.get("projected_remaining_at_reset"), proj_s),
            (pacing.get("recommended_concurrency"), conc_s),
            (pacing.get("min_subagents"), min_s),
            (pacing.get("max_subagents"), max_s),
            (spend.get("cost_7d_usd"), cost_s),
        ):
            num = _finite(raw_val)
            if num is not None:
                target.append((lbl, num))

        mode = pacing.get("mode") or "OBSERVE_ONLY"
        mode_s.append((f'{lbl},mode="{_esc(mode)}"', MODE_PRIORITY.get(mode, -1)))
        op_mode = pacing.get("operating_mode") or "ECONOMY"
        op_mode_s.append((f'{lbl},operating_mode="{_esc(op_mode)}"', OPERATING_MODE_PRIORITY.get(op_mode, 0)))

    emit("annona_pool_used_pct", "Weekly subscription quota used percentage.", used_s)
    emit("annona_pool_remaining_pct", "Weekly subscription quota remaining percentage.", rem_s)
    emit("annona_pool_ideal_used_pct", "Ideal weekly quota used percentage to reach target at reset.", ideal_s)
    emit("annona_pool_gap_pct", "Pacing gap (ideal_used_pct - used_pct); positive means spare headroom.", gap_s)
    emit("annona_pool_five_hour_used_pct", "Five-hour rolling window quota used percentage.", five_s)
    emit("annona_pool_hours_until_reset", "Hours remaining until weekly quota reset.", hrs_s)
    emit("annona_pool_projected_remaining_pct", "Projected remaining weekly quota percentage at reset.", proj_s)
    emit("annona_pool_recommended_concurrency", "Recommended agent concurrency for this pool.", conc_s)
    emit("annona_pool_min_subagents", "Minimum active subagents floor in BURN mode.", min_s)
    emit("annona_pool_max_subagents", "Maximum active subagents cap in ECONOMY mode.", max_s)
    emit("annona_pool_mode_priority", "Current pacing mode priority (4=SURGE..0=COOLDOWN).", mode_s)
    emit("annona_pool_operating_mode", "Current 3-tier operating mode (2=BURN, 1=STANDARD, 0=ECONOMY).", op_mode_s)
    emit("annona_pool_cost_7d_usd", "Local API-equivalent 7-day spend in USD.", cost_s)

    colab = overview.get("colab")
    if isinstance(colab, dict):
        cu = _finite(colab.get("balance_cu"))
        if cu is not None:
            lines.append("# HELP annona_colab_balance_cu Remaining Google Colab compute units from Fornax.")
            lines.append("# TYPE annona_colab_balance_cu gauge")
            lines.append(f"annona_colab_balance_cu {cu}")

    return "\n".join(lines) + ("\n" if lines else "")
