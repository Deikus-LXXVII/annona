use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::assignment::pool_registration;
use crate::util::{
    display_int_option, display_or, display_value, finite, finite_float, now_ts, optional_int,
    optional_number, round_to, truthy_optional,
};

pub const WEEK_SECONDS: f64 = 7.0 * 24.0 * 3600.0;
pub const FALLBACK_FIVE_HOUR_WAIT_SECONDS: i64 = 1800;
pub const FIVE_HOUR_GUARD_FLOOR_PCT: f64 = 55.0;
pub const FIVE_HOUR_CAP_PCT: f64 = 90.0;
pub const FIVE_HOUR_GUARD_HORIZON_MINUTES: f64 = 20.0;
pub const TASK_KINDS: [&str; 5] = ["architecture", "code", "general", "research", "review"];

pub fn mode_priority(mode: &str) -> i64 {
    match mode {
        "SURGE" => 4,
        "ACCELERATE" => 3,
        "ON_PACE" => 2,
        "CONSERVE" => 1,
        "COOLDOWN" => 0,
        _ => -1,
    }
}

pub fn operating_mode_priority(operating_mode: &str) -> i64 {
    match operating_mode {
        "BURN" => 2,
        "STANDARD" => 1,
        _ => 0,
    }
}

pub const PSTACK_ROLES: [&str; 15] = ["feature", "refactoring", "bug-fix", "perf-issue", "hillclimb", "judgment", "strongest-judgment", "thermos", "no-comments", "swarm", "arena", "interrogate", "review", "research", "general"];
pub const IMPORTANCE_LEVELS: [&str; 3] = ["normal", "high", "critical"];

pub struct RoleProfile {
    pub role: &'static str,
    pub task_kind: &'static str,
    pub pstack_tier: &'static str,
    pub pstack_model: &'static str,
    pub recommended_models: &'static [&'static str],
    pub best_fit_pools: &'static [&'static str],
    pub all_pools: &'static [&'static str],
    pub default_importance: &'static str,
    pub pstack_skill: &'static str,
}

pub const ROLE_PROFILES: [RoleProfile; 15] = [
    RoleProfile {
        role: "feature",
        task_kind: "code",
        pstack_tier: "worker",
        pstack_model: "sonnet",
        recommended_models: &["claude-sonnet-5-6", "gemini-helium"],
        best_fit_pools: &["claude", "antigravity-3p", "antigravity-gemini"],
        all_pools: &["claude", "antigravity-3p", "antigravity-gemini", "cursor-grok"],
        default_importance: "normal",
        pstack_skill: "poteto-mode",
    },
    RoleProfile {
        role: "refactoring",
        task_kind: "code",
        pstack_tier: "worker",
        pstack_model: "sonnet",
        recommended_models: &["claude-sonnet-5-6", "gemini-helium"],
        best_fit_pools: &["claude", "antigravity-3p", "antigravity-gemini"],
        all_pools: &["claude", "antigravity-3p", "antigravity-gemini", "cursor-grok"],
        default_importance: "normal",
        pstack_skill: "poteto-mode",
    },
    RoleProfile {
        role: "bug-fix",
        task_kind: "code",
        pstack_tier: "default",
        pstack_model: "opus",
        recommended_models: &["claude-opus-5-6"],
        best_fit_pools: &["claude", "antigravity-3p"],
        all_pools: &["claude", "antigravity-3p", "antigravity-gemini"],
        default_importance: "high",
        pstack_skill: "poteto-mode",
    },
    RoleProfile {
        role: "perf-issue",
        task_kind: "code",
        pstack_tier: "default",
        pstack_model: "opus",
        recommended_models: &["claude-opus-5-6"],
        best_fit_pools: &["claude", "antigravity-3p"],
        all_pools: &["claude", "antigravity-3p", "antigravity-gemini"],
        default_importance: "high",
        pstack_skill: "poteto-mode",
    },
    RoleProfile {
        role: "hillclimb",
        task_kind: "code",
        pstack_tier: "default",
        pstack_model: "opus",
        recommended_models: &["claude-opus-5-6"],
        best_fit_pools: &["claude", "antigravity-3p"],
        all_pools: &["claude", "antigravity-3p", "antigravity-gemini"],
        default_importance: "high",
        pstack_skill: "poteto-mode",
    },
    RoleProfile {
        role: "judgment",
        task_kind: "architecture",
        pstack_tier: "default",
        pstack_model: "opus",
        recommended_models: &["claude-opus-5-6"],
        best_fit_pools: &["claude", "antigravity-3p"],
        all_pools: &["claude", "antigravity-3p", "antigravity-gemini"],
        default_importance: "high",
        pstack_skill: "poteto-mode",
    },
    RoleProfile {
        role: "strongest-judgment",
        task_kind: "architecture",
        pstack_tier: "strongest",
        pstack_model: "fable",
        recommended_models: &["claude-fable-5-2", "claude-opus-5-6"],
        best_fit_pools: &["claude", "antigravity-3p"],
        all_pools: &["claude", "antigravity-3p", "antigravity-gemini"],
        default_importance: "critical",
        pstack_skill: "poteto-mode",
    },
    RoleProfile {
        role: "thermos",
        task_kind: "review",
        pstack_tier: "default",
        pstack_model: "opus",
        recommended_models: &["claude-opus-5-6"],
        best_fit_pools: &["claude", "antigravity-3p"],
        all_pools: &["claude", "antigravity-3p", "cursor-grok", "antigravity-gemini"],
        default_importance: "high",
        pstack_skill: "thermos",
    },
    RoleProfile {
        role: "no-comments",
        task_kind: "code",
        pstack_tier: "worker",
        pstack_model: "sonnet",
        recommended_models: &["claude-sonnet-5-6", "gemini-helium"],
        best_fit_pools: &["claude", "antigravity-3p", "antigravity-gemini"],
        all_pools: &["claude", "antigravity-3p", "antigravity-gemini", "cursor-grok"],
        default_importance: "normal",
        pstack_skill: "no-comments",
    },
    RoleProfile {
        role: "swarm",
        task_kind: "general",
        pstack_tier: "worker",
        pstack_model: "sonnet",
        recommended_models: &["claude-sonnet-5-6", "gemini-helium", "gemini-4-neon"],
        best_fit_pools: &["claude", "antigravity-3p", "antigravity-gemini", "cursor-grok"],
        all_pools: &["claude", "antigravity-3p", "antigravity-gemini", "cursor-grok"],
        default_importance: "normal",
        pstack_skill: "swarm",
    },
    RoleProfile {
        role: "arena",
        task_kind: "general",
        pstack_tier: "panel",
        pstack_model: "panel",
        recommended_models: &["claude-opus-5-6", "claude-fable-5-2", "claude-sonnet-5-6", "gemini-helium", "gemini-4-neon", "grok-4.7"],
        best_fit_pools: &["claude", "antigravity-3p", "antigravity-gemini", "cursor-grok"],
        all_pools: &["claude", "antigravity-3p", "antigravity-gemini", "cursor-grok"],
        default_importance: "high",
        pstack_skill: "arena",
    },
    RoleProfile {
        role: "interrogate",
        task_kind: "review",
        pstack_tier: "panel",
        pstack_model: "panel",
        recommended_models: &["claude-opus-5-6", "claude-fable-5-2", "claude-sonnet-5-6", "gemini-helium", "gemini-4-neon", "grok-4.7"],
        best_fit_pools: &["claude", "antigravity-3p", "antigravity-gemini", "cursor-grok"],
        all_pools: &["claude", "antigravity-3p", "antigravity-gemini", "cursor-grok"],
        default_importance: "high",
        pstack_skill: "interrogate",
    },
    RoleProfile {
        role: "review",
        task_kind: "review",
        pstack_tier: "cross-provider",
        pstack_model: "grok",
        recommended_models: &["grok-4.7", "gemini-4-neon", "gemini-helium", "claude-sonnet-5-6"],
        best_fit_pools: &["cursor-grok", "antigravity-gemini", "claude", "antigravity-3p"],
        all_pools: &["cursor-grok", "antigravity-gemini", "claude", "antigravity-3p"],
        default_importance: "normal",
        pstack_skill: "change-review",
    },
    RoleProfile {
        role: "research",
        task_kind: "research",
        pstack_tier: "cross-provider",
        pstack_model: "grok",
        recommended_models: &["grok-4.7", "gemini-4-neon", "gemini-helium", "claude-sonnet-5-6"],
        best_fit_pools: &["cursor-grok", "antigravity-gemini"],
        all_pools: &["cursor-grok", "antigravity-gemini", "claude", "antigravity-3p"],
        default_importance: "normal",
        pstack_skill: "web-research",
    },
    RoleProfile {
        role: "general",
        task_kind: "general",
        pstack_tier: "balanced",
        pstack_model: "sonnet",
        recommended_models: &["claude-sonnet-5-6", "gemini-helium", "gemini-4-neon"],
        best_fit_pools: &["claude", "antigravity-gemini", "antigravity-3p", "cursor-grok"],
        all_pools: &["claude", "antigravity-gemini", "antigravity-3p", "cursor-grok"],
        default_importance: "normal",
        pstack_skill: "poteto-mode",
    },
];

pub fn role_profile(role: &str) -> Option<&'static RoleProfile> {
    ROLE_PROFILES.iter().find(|profile| profile.role == role)
}

pub fn default_role_for_task_kind(task_kind: &str) -> &'static str {
    match task_kind {
        "code" => "feature",
        "architecture" => "strongest-judgment",
        "review" => "review",
        "research" => "research",
        _ => "general",
    }
}

pub fn format_countdown(seconds: Option<f64>) -> String {
    let Some(number) = seconds.and_then(finite) else {
        return "unknown".to_string();
    };
    let total = (number.round_ties_even() as i64).max(0);
    let days = total / 86400;
    let hours = (total % 86400) / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if days > 0 {
        format!("{days}d {hours:02}h")
    } else if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m {secs:02}s")
    } else {
        format!("{secs}s")
    }
}

fn policy_value(
    operating_mode: &str,
    min_subagents: Option<i64>,
    max_subagents: Option<i64>,
    work_granularity: &str,
    consolidate_tasks: bool,
    offload_recommended: bool,
    guidance: String,
) -> Value {
    json!({
        "operating_mode": operating_mode,
        "min_subagents": optional_int(min_subagents),
        "max_subagents": optional_int(max_subagents),
        "work_granularity": work_granularity,
        "consolidate_tasks": consolidate_tasks,
        "offload_recommended": offload_recommended,
        "offload_to_pool": Value::Null,
        "offload_targets": [],
        "guidance": guidance,
    })
}

pub fn build_subagent_policy(
    mode: &str,
    min_subagents: Option<i64>,
    max_subagents: Option<i64>,
) -> (&'static str, Value) {
    match mode {
        "SURGE" | "ACCELERATE" => (
            "BURN",
            policy_value(
                "BURN",
                min_subagents,
                None,
                "split_parallel",
                false,
                false,
                format!(
                    "BURN mode: quota surplus accumulated. Keep at least {} active parallel subagents (no upper cap) on real backlog tasks, deep reviews, and verification suites to burn surplus toward <=10% remaining.",
                    display_int_option(min_subagents)
                ),
            ),
        ),
        "ON_PACE" => (
            "STANDARD",
            policy_value(
                "STANDARD",
                None,
                None,
                "balanced",
                false,
                false,
                "STANDARD mode: quota is on pace. No artificial subagent count limit; size delegation naturally for the task.".to_string(),
            ),
        ),
        "COOLDOWN" | "OBSERVE_ONLY" => {
            let guidance = if mode == "COOLDOWN" {
                "ECONOMY mode (COOLDOWN): quota window is saturated. Pause dispatch on this pool and offload to another provider pool with BURN or STANDARD headroom. Offload only routine (importance=normal) work; keep high/critical tasks (critical code, bug-fix, architecture) on the best-fit model/pool even if another pool has surplus."
            } else {
                "ECONOMY mode (OBSERVE_ONLY): no percentage quota sample yet. Do not dispatch automated subagent bursts until metered or calibrated via annona_anchor; offload to a metered pool."
            };
            (
                "ECONOMY",
                policy_value(
                    "ECONOMY",
                    None,
                    Some(0),
                    "consolidate_single_agent",
                    true,
                    true,
                    guidance.to_string(),
                ),
            )
        }
        _ => (
            "ECONOMY",
            policy_value(
                "ECONOMY",
                None,
                max_subagents,
                "consolidate_single_agent",
                true,
                true,
                format!(
                    "ECONOMY mode: quota headroom is tight or unverified. Cap active subagents at {}, consolidate larger units of work into fewer subagents to save context overhead, and offload tasks to another provider pool that has BURN or STANDARD headroom. Offload only routine (importance=normal) work; keep high/critical tasks (critical code, bug-fix, architecture) on the best-fit model/pool even if another pool has surplus.",
                    display_int_option(max_subagents)
                ),
            ),
        ),
    }
}

#[derive(Debug, Clone)]
pub struct PacingInput {
    pub used_pct: Option<f64>,
    pub resets_at: Option<f64>,
    pub five_hour_used_pct: Option<f64>,
    pub five_hour_resets_at: Option<f64>,
    pub observed_pct_per_hour: Option<f64>,
    pub five_hour_burn_pct_per_hour: Option<f64>,
    pub target_remaining_pct: f64,
    pub now_ts: Option<f64>,
    pub weekly_reset_elapsed: bool,
}

impl Default for PacingInput {
    fn default() -> Self {
        Self {
            used_pct: None,
            resets_at: None,
            five_hour_used_pct: None,
            five_hour_resets_at: None,
            observed_pct_per_hour: None,
            five_hour_burn_pct_per_hour: None,
            target_remaining_pct: 10.0,
            now_ts: None,
            weekly_reset_elapsed: false,
        }
    }
}

struct ModeDecision {
    mode: &'static str,
    min_subagents: Option<i64>,
    max_subagents: Option<i64>,
    wait_seconds: i64,
    reason: String,
}

fn decision(
    mode: &'static str,
    min_subagents: Option<i64>,
    max_subagents: Option<i64>,
    wait_seconds: i64,
    reason: String,
) -> ModeDecision {
    ModeDecision {
        mode,
        min_subagents,
        max_subagents,
        wait_seconds,
        reason,
    }
}

struct PaceMetrics {
    remaining_pct: f64,
    five_hour: Option<f64>,
    minutes_to_five_hour_cap: Option<f64>,
    gap_pct: Option<f64>,
    hours_until_reset: Option<f64>,
    seconds_until_reset: Option<f64>,
    effective_target_rem: f64,
    target_used_pct: f64,
    week_wait: i64,
    five_hour_wait: i64,
    reset_elapsed: bool,
}

fn decide_mode(metrics: &PaceMetrics) -> ModeDecision {
    let remaining_pct = metrics.remaining_pct;
    let target = metrics.effective_target_rem;
    if remaining_pct <= 5.0 {
        return decision(
            "COOLDOWN",
            None,
            Some(0),
            metrics.week_wait,
            format!("Weekly quota nearly exhausted ({remaining_pct:.1}% left); hold until weekly reset."),
        );
    }
    if let Some(five_h) = metrics.five_hour {
        if five_h >= 90.0 {
            let wait = if metrics.five_hour_wait > 0 {
                metrics.five_hour_wait
            } else {
                FALLBACK_FIVE_HOUR_WAIT_SECONDS
            };
            return decision(
                "COOLDOWN",
                None,
                Some(0),
                wait,
                format!("5-hour window saturated ({five_h:.1}% used); pause until 5h window resets."),
            );
        }
        if five_h >= 75.0 {
            return decision(
                "CONSERVE",
                None,
                Some(5),
                0,
                format!("5-hour window elevated ({five_h:.1}% used); switch to ECONOMY (cap 5 subagents, consolidate work, offload if spare pool exists)."),
            );
        }
        if let Some(minutes) = metrics
            .minutes_to_five_hour_cap
            .filter(|minutes| five_h >= FIVE_HOUR_GUARD_FLOOR_PCT && *minutes <= FIVE_HOUR_GUARD_HORIZON_MINUTES)
        {
            return decision(
                "CONSERVE",
                None,
                Some(5),
                0,
                format!("5-hour burn projects {FIVE_HOUR_CAP_PCT:.0}% in {minutes:.0} min ({five_h:.1}% used now); switch to ECONOMY (cap 5 subagents) before a swarm hits a hard rate-limit cooldown."),
            );
        }
    }
    if remaining_pct <= target + 2.0 {
        return decision(
            "CONSERVE",
            None,
            Some(5),
            0,
            format!("Weekly target reached ({remaining_pct:.1}% left vs {target:.0}% target); switch to ECONOMY (cap 5 subagents, offload spare load)."),
        );
    }
    if let Some(gap) = metrics.gap_pct {
        let last_day_surplus = gap >= 0.0
            && metrics.hours_until_reset.is_some_and(|hours| hours <= 24.0)
            && remaining_pct > target + 10.0;
        if gap >= 15.0 || last_day_surplus {
            return decision(
                "SURGE",
                Some(20),
                None,
                0,
                format!(
                    "Behind weekly pace by {gap:+.1}% ({remaining_pct:.1}% left, {} to reset); BURN mode (SURGE): keep at least 20 active subagents (no upper cap) on real backlog tasks.",
                    format_countdown(metrics.seconds_until_reset)
                ),
            );
        }
        if gap >= 5.0 {
            return decision(
                "ACCELERATE",
                Some(10),
                None,
                0,
                format!("Slightly behind weekly pace ({gap:+.1}%); BURN mode (ACCELERATE): keep at least 10 active subagents (no upper cap)."),
            );
        }
        if gap < -8.0 {
            return decision(
                "CONSERVE",
                None,
                Some(5),
                0,
                format!("Ahead of weekly pace ({gap:+.1}%); ECONOMY mode: cap at 5 subagents, consolidate scope, or offload to another pool."),
            );
        }
    }
    if metrics.reset_elapsed {
        return decision(
            "CONSERVE",
            None,
            Some(5),
            0,
            "Weekly window reset elapsed; using ECONOMY cap (5 subagents) until fresh quota sample confirms the new cycle.".to_string(),
        );
    }
    decision(
        "ON_PACE",
        None,
        None,
        0,
        format!(
            "Tracking weekly pace toward {:.0}% target ({remaining_pct:.1}% left); STANDARD mode (no subagent limit).",
            metrics.target_used_pct
        ),
    )
}

fn minutes_to_five_hour_cap(five_hour: Option<f64>, burn_pct_per_hour: Option<f64>) -> Option<f64> {
    let used = five_hour?;
    let burn = burn_pct_per_hour?;
    if used >= FIVE_HOUR_CAP_PCT {
        return Some(0.0);
    }
    (burn > 0.0).then(|| round_to((FIVE_HOUR_CAP_PCT - used) / burn * 60.0, 1))
}

fn observe_only_pacing(
    target_used_pct: f64,
    effective_target_rem: f64,
    five_hour_used: Option<f64>,
    five_hour_reset: Option<f64>,
    five_hour_burn: Option<f64>,
    now: f64,
) -> Value {
    let five_h_clamped = five_hour_used.map(|value| round_to(value.clamp(0.0, 100.0), 2));
    let (operating_mode, policy) = build_subagent_policy("OBSERVE_ONLY", None, Some(0));
    let five_hour_countdown = five_hour_reset
        .filter(|reset| *reset != 0.0 && *reset > now)
        .map(|reset| format_countdown(Some(reset - now)));
    json!({
        "target_used_pct": round_to(target_used_pct, 1),
        "target_remaining_pct": effective_target_rem,
        "used_pct": Value::Null,
        "remaining_pct": Value::Null,
        "time_elapsed_pct": Value::Null,
        "ideal_used_pct": Value::Null,
        "gap_pct": Value::Null,
        "hours_until_reset": Value::Null,
        "countdown": "unknown",
        "five_hour_used_pct": optional_number(five_h_clamped),
        "five_hour_countdown": five_hour_countdown,
        "five_hour_burn_pct_per_hour": optional_number(five_hour_burn.map(|value| round_to(value, 3))),
        "minutes_to_5h_cap": optional_number(minutes_to_five_hour_cap(five_h_clamped, five_hour_burn)),
        "required_pct_per_hour": Value::Null,
        "observed_pct_per_hour": Value::Null,
        "projected_used_at_reset": Value::Null,
        "projected_remaining_at_reset": Value::Null,
        "mode": "OBSERVE_ONLY",
        "operating_mode": operating_mode,
        "can_dispatch": false,
        "min_subagents": Value::Null,
        "max_subagents": 0,
        "recommended_concurrency": 0,
        "wait_seconds": 0,
        "subagent_policy": policy,
        "reason": "No percentage quota reported for this pool; observe-only until metered or anchored.",
    })
}

pub fn evaluate_pool_pacing(input: &PacingInput) -> Value {
    let now = input.now_ts.unwrap_or_else(now_ts);
    let target_rem = finite(input.target_remaining_pct).unwrap_or(10.0);
    let target_used_pct = (100.0 - target_rem).clamp(50.0, 98.0);
    let effective_target_rem = round_to(100.0 - target_used_pct, 1);

    let used_num = input.used_pct.and_then(finite);
    let mut resets_num = input.resets_at.and_then(finite);
    let mut five_h_num = input.five_hour_used_pct.and_then(finite);
    let mut five_h_reset_num = input.five_hour_resets_at.and_then(finite);
    let burn_num = input
        .observed_pct_per_hour
        .and_then(finite)
        .filter(|burn| *burn >= 0.0);

    let mut five_hour_burn = input
        .five_hour_burn_pct_per_hour
        .and_then(finite)
        .filter(|burn| *burn >= 0.0);

    if five_h_reset_num.is_some_and(|reset| reset <= now) {
        five_h_num = five_h_num.map(|_| 0.0);
        five_h_reset_num = None;
        five_hour_burn = None;
    }

    let Some(used_value) = used_num else {
        return observe_only_pacing(
            target_used_pct,
            effective_target_rem,
            five_h_num,
            five_h_reset_num,
            five_hour_burn,
            now,
        );
    };

    let reset_elapsed = input.weekly_reset_elapsed || resets_num.is_some_and(|reset| reset <= now);
    let clamped_used = if reset_elapsed {
        resets_num = None;
        0.0
    } else {
        used_value.clamp(0.0, 100.0)
    };

    let remaining_pct = round_to((100.0 - clamped_used).max(0.0), 2);
    let five_h = five_h_num.map(|value| round_to(value.clamp(0.0, 100.0), 2));

    let mut seconds_until_reset = None;
    let mut hours_until_reset = None;
    let mut time_elapsed_pct = None;
    let mut ideal_used_pct = None;
    let mut gap_pct = None;
    let mut required_rate = None;

    if let Some(reset) = resets_num.filter(|reset| *reset > now) {
        let seconds = (reset - now).max(0.0);
        seconds_until_reset = Some(seconds);
        hours_until_reset = Some(round_to(seconds / 3600.0, 2));
        if seconds <= WEEK_SECONDS {
            let elapsed_fraction = ((WEEK_SECONDS - seconds) / WEEK_SECONDS).clamp(0.0, 1.0);
            time_elapsed_pct = Some(round_to(elapsed_fraction * 100.0, 2));
            let ideal = round_to(target_used_pct * elapsed_fraction, 2);
            ideal_used_pct = Some(ideal);
            gap_pct = Some(round_to(ideal - clamped_used, 2));
        }
        let remaining_to_target = (target_used_pct - clamped_used).max(0.0);
        required_rate = Some(round_to(remaining_to_target / (seconds / 3600.0).max(1.0), 3));
    }

    let (projected_used, projected_remaining) = match (burn_num, hours_until_reset) {
        (Some(burn), Some(hours)) => {
            let projection = (clamped_used + burn * hours).max(clamped_used).min(100.0);
            (
                Some(round_to(projection, 2)),
                Some(round_to((100.0 - projection).max(0.0), 2)),
            )
        }
        _ => (None, None),
    };

    let five_hour_wait = five_h_reset_num
        .filter(|reset| *reset > now)
        .map_or(0, |reset| (reset - now).round_ties_even() as i64);
    let week_wait = seconds_until_reset.map_or(0, |seconds| seconds.round_ties_even() as i64);

    let chosen = decide_mode(&PaceMetrics {
        remaining_pct,
        five_hour: five_h,
        minutes_to_five_hour_cap: minutes_to_five_hour_cap(five_h, five_hour_burn),
        gap_pct,
        hours_until_reset,
        seconds_until_reset,
        effective_target_rem,
        target_used_pct,
        week_wait,
        five_hour_wait,
        reset_elapsed,
    });

    let (operating_mode, policy) =
        build_subagent_policy(chosen.mode, chosen.min_subagents, chosen.max_subagents);
    let can_dispatch = chosen.mode != "COOLDOWN";
    let recommended_concurrency = if operating_mode == "BURN" {
        chosen.min_subagents
    } else {
        chosen.max_subagents
    };

    json!({
        "target_used_pct": round_to(target_used_pct, 1),
        "target_remaining_pct": effective_target_rem,
        "used_pct": round_to(clamped_used, 2),
        "remaining_pct": remaining_pct,
        "time_elapsed_pct": optional_number(time_elapsed_pct),
        "ideal_used_pct": optional_number(ideal_used_pct),
        "gap_pct": optional_number(gap_pct),
        "hours_until_reset": optional_number(hours_until_reset),
        "countdown": format_countdown(seconds_until_reset),
        "five_hour_used_pct": optional_number(five_h),
        "five_hour_countdown": (five_hour_wait > 0).then(|| format_countdown(Some(five_hour_wait as f64))),
        "five_hour_burn_pct_per_hour": optional_number(five_hour_burn.map(|value| round_to(value, 3))),
        "minutes_to_5h_cap": optional_number(minutes_to_five_hour_cap(five_h, five_hour_burn)),
        "required_pct_per_hour": optional_number(required_rate),
        "observed_pct_per_hour": optional_number(burn_num.map(|value| round_to(value, 3))),
        "projected_used_at_reset": optional_number(projected_used),
        "projected_remaining_at_reset": optional_number(projected_remaining),
        "mode": chosen.mode,
        "operating_mode": operating_mode,
        "can_dispatch": can_dispatch,
        "min_subagents": optional_int(chosen.min_subagents),
        "max_subagents": optional_int(chosen.max_subagents),
        "recommended_concurrency": optional_int(recommended_concurrency),
        "wait_seconds": chosen.wait_seconds,
        "subagent_policy": policy,
        "reason": chosen.reason,
    })
}

struct Donor {
    entry: Value,
    priority: i64,
    gap: f64,
}

fn collect_donors(pools: &[Value]) -> Vec<Value> {
    let mut donors: Vec<Donor> = Vec::new();
    for pool in pools {
        let pacing = pool.get("pacing").unwrap_or(&Value::Null);
        let operating_mode = pacing.get("operating_mode").and_then(Value::as_str);
        let dispatchable = truthy_optional(pacing.get("can_dispatch"));
        let Some(operating_mode) = operating_mode.filter(|mode| matches!(*mode, "BURN" | "STANDARD")) else {
            continue;
        };
        if !dispatchable {
            continue;
        }
        let pool_id = pool.get("pool_id").cloned().unwrap_or(Value::Null);
        let label = if truthy_optional(pool.get("label")) {
            pool["label"].clone()
        } else {
            pool_id.clone()
        };
        let models = if truthy_optional(pool.get("models")) {
            pool["models"].clone()
        } else {
            json!([])
        };
        let gap = finite_float(pacing.get("gap_pct")).unwrap_or(0.0);
        donors.push(Donor {
            entry: json!({
                "pool_id": pool_id,
                "label": label,
                "provider": pool.get("provider").cloned().unwrap_or(Value::Null),
                "operating_mode": operating_mode,
                "mode": pacing.get("mode").cloned().unwrap_or(Value::Null),
                "gap_pct": pacing.get("gap_pct").cloned().unwrap_or(Value::Null),
                "remaining_pct": pacing.get("remaining_pct").cloned().unwrap_or(Value::Null),
                "min_subagents": pacing.get("min_subagents").cloned().unwrap_or(Value::Null),
                "max_subagents": pacing.get("max_subagents").cloned().unwrap_or(Value::Null),
                "models": models,
            }),
            priority: operating_mode_priority(operating_mode),
            gap,
        });
    }
    donors.sort_by(|left, right| {
        right
            .priority
            .cmp(&left.priority)
            .then(right.gap.total_cmp(&left.gap))
    });
    donors.into_iter().map(|donor| donor.entry).collect()
}

pub fn apply_cross_provider_offload(pools: &mut [Value]) {
    let donors = collect_donors(pools);
    for pool in pools.iter_mut() {
        let own_id = pool.get("pool_id").cloned().unwrap_or(Value::Null);
        let Some(pacing) = pool.get_mut("pacing") else {
            continue;
        };
        let is_economy = pacing.get("operating_mode").and_then(Value::as_str) == Some("ECONOMY");
        let Some(policy) = pacing
            .get_mut("subagent_policy")
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        if is_economy {
            let targets: Vec<Value> = donors
                .iter()
                .filter(|donor| donor.get("pool_id") != Some(&own_id))
                .cloned()
                .collect();
            let first = targets
                .first()
                .and_then(|target| target.get("pool_id"))
                .cloned()
                .unwrap_or(Value::Null);
            policy.insert("offload_targets".to_string(), Value::Array(targets));
            policy.insert("offload_to_pool".to_string(), first);
        } else {
            policy.insert("offload_targets".to_string(), json!([]));
            policy.insert("offload_to_pool".to_string(), Value::Null);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RecoveryWait {
    Known(i64),
    Unknown,
}

impl RecoveryWait {
    fn from_reported_seconds(seconds: i64) -> Self {
        if seconds > 0 {
            Self::Known(seconds)
        } else {
            Self::Unknown
        }
    }

    fn seconds(self) -> i64 {
        match self {
            Self::Known(seconds) => seconds,
            Self::Unknown => 0,
        }
    }
}

struct Candidate {
    pool_id: String,
    can_dispatch: bool,
    best_fit: bool,
    serves_previous_release: bool,
    pool_order: usize,
    score: f64,
    recovery_wait: RecoveryWait,
    mode: String,
    operating_mode: String,
    entry: Value,
}

fn serves_previous_release(profile: &RoleProfile, pool_id: &str) -> bool {
    pool_registration(pool_id).is_some_and(|registration| {
        profile
            .recommended_models
            .iter()
            .find_map(|recommended| registration.model_serving(recommended).map(|served| served != *recommended))
            .unwrap_or(false)
    })
}

fn build_candidate(
    pool: &Value,
    pool_id: &str,
    rank_index: usize,
    profile: &RoleProfile,
    urgency: &str,
    include_blocked: bool,
) -> Option<Candidate> {
    let best_fit = profile.best_fit_pools.contains(&pool_id);
    let pacing = pool.get("pacing").unwrap_or(&Value::Null);
    let mode = pacing
        .get("mode")
        .and_then(Value::as_str)
        .filter(|mode| !mode.is_empty())
        .unwrap_or("OBSERVE_ONLY");
    let operating_mode = match pacing
        .get("operating_mode")
        .and_then(Value::as_str)
        .filter(|mode| !mode.is_empty())
    {
        Some(existing) => existing,
        None if matches!(mode, "SURGE" | "ACCELERATE") => "BURN",
        None if mode == "ON_PACE" => "STANDARD",
        None => "ECONOMY",
    };
    let can_dispatch = truthy_optional(pacing.get("can_dispatch"));
    let gap = finite_float(pacing.get("gap_pct"));
    if matches!(mode, "COOLDOWN" | "OBSERVE_ONLY") && !include_blocked {
        return None;
    }
    let mut score = mode_priority(mode) as f64 * 100.0 + gap.unwrap_or(0.0) - rank_index as f64 * 8.0;
    if urgency == "high" {
        score += (profile.all_pools.len() - rank_index) as f64 * 20.0;
    }
    let policy = if truthy_optional(pacing.get("subagent_policy")) {
        pacing["subagent_policy"].clone()
    } else {
        build_subagent_policy(
            mode,
            pacing.get("min_subagents").and_then(Value::as_i64),
            pacing.get("max_subagents").and_then(Value::as_i64),
        )
        .1
    };
    let label = if truthy_optional(pool.get("label")) {
        pool["label"].clone()
    } else {
        Value::from(pool_id)
    };
    let models = if truthy_optional(pool.get("models")) {
        pool["models"].clone()
    } else {
        json!([])
    };
    let reason = if truthy_optional(pacing.get("reason")) {
        pacing["reason"].clone()
    } else {
        Value::from("")
    };
    let score = round_to(score, 2);
    let recovery_wait = RecoveryWait::from_reported_seconds(
        pacing.get("wait_seconds").and_then(Value::as_i64).unwrap_or(0),
    );
    Some(Candidate {
        pool_id: pool_id.to_string(),
        can_dispatch,
        best_fit,
        serves_previous_release: serves_previous_release(profile, pool_id),
        pool_order: rank_index,
        score,
        recovery_wait,
        mode: mode.to_string(),
        operating_mode: operating_mode.to_string(),
        entry: json!({
            "pool_id": pool_id,
            "label": label,
            "provider": pool.get("provider").cloned().unwrap_or(Value::Null),
            "models": models,
            "mode": mode,
            "operating_mode": operating_mode,
            "can_dispatch": can_dispatch,
            "model_fit": if best_fit { "best_fit" } else { "fallback" },
            "remaining_pct": pacing.get("remaining_pct").cloned().unwrap_or(Value::Null),
            "gap_pct": optional_number(gap),
            "min_subagents": pacing.get("min_subagents").cloned().unwrap_or(Value::Null),
            "max_subagents": pacing.get("max_subagents").cloned().unwrap_or(Value::Null),
            "recommended_concurrency": pacing.get("recommended_concurrency").cloned().unwrap_or(Value::Null),
            "wait_seconds": recovery_wait.seconds(),
            "subagent_policy": policy,
            "score": score,
            "reason": reason,
        }),
    })
}

fn offload_details(
    kind: &str,
    primary: &Value,
    preferred_pool: Option<&Value>,
) -> (Value, Value) {
    let Some(preferred) = preferred_pool else {
        return (Value::Null, Value::Null);
    };
    if primary.get("pool_id") == preferred.get("pool_id") {
        return (Value::Null, Value::Null);
    }
    let preferred_pacing = preferred.get("pacing").unwrap_or(&Value::Null);
    let preferred_operating = display_or(preferred_pacing.get("operating_mode"), "ECONOMY");
    let primary_operating = primary.get("operating_mode").and_then(Value::as_str).unwrap_or("");
    if preferred_operating != "ECONOMY" || !matches!(primary_operating, "BURN" | "STANDARD") {
        return (Value::Null, Value::Null);
    }
    let preferred_id = preferred.get("pool_id").cloned().unwrap_or(Value::Null);
    let preferred_mode = preferred_pacing
        .get("mode")
        .map_or_else(|| "None".to_string(), display_value);
    let reason = format!(
        "Primary pool '{}' is in ECONOMY ({preferred_mode}); offloading '{kind}' workload to '{}' ({primary_operating} mode).",
        display_value(&preferred_id),
        primary.get("pool_id").map_or_else(String::new, display_value),
    );
    (preferred_id, Value::from(reason))
}

#[derive(Debug, Clone, Copy)]
pub struct RouteRequest<'a> {
    pub task_kind: &'a str,
    pub role: Option<&'a str>,
    pub urgency: &'a str,
    pub importance: Option<&'a str>,
}

fn resolve_profile(request: &RouteRequest) -> &'static RoleProfile {
    request
        .role
        .map(str::trim)
        .and_then(role_profile)
        .unwrap_or_else(|| {
            role_profile(default_role_for_task_kind(request.task_kind.trim()))
                .unwrap_or(&ROLE_PROFILES[ROLE_PROFILES.len() - 1])
        })
}

fn effective_importance(profile: &RoleProfile, request: &RouteRequest) -> &'static str {
    let explicit = request
        .importance
        .map(str::trim)
        .and_then(|given| IMPORTANCE_LEVELS.iter().copied().find(|level| *level == given));
    match explicit {
        Some(level) => level,
        None if profile.default_importance == "normal" && request.urgency == "high" => "high",
        None => profile.default_importance,
    }
}

fn dispatchable_surplus(candidates: &[Candidate]) -> Option<&Candidate> {
    candidates
        .iter()
        .filter(|candidate| {
            !candidate.best_fit
                && candidate.can_dispatch
                && matches!(candidate.operating_mode.as_str(), "BURN" | "STANDARD")
        })
        .max_by(|left, right| left.score.total_cmp(&right.score))
}

fn order_by_score(candidates: &mut [Candidate]) {
    candidates.sort_by(|left, right| {
        right
            .can_dispatch
            .cmp(&left.can_dispatch)
            .then(right.score.total_cmp(&left.score))
    });
}

struct QualityOutcome {
    hold: bool,
    fell_back: bool,
}

fn apply_quality_order(candidates: &mut Vec<Candidate>) -> QualityOutcome {
    let any_best_dispatchable = candidates.iter().any(|candidate| candidate.best_fit && candidate.can_dispatch);
    if any_best_dispatchable {
        candidates.sort_by(|left, right| {
            let tier = |candidate: &Candidate| match (candidate.can_dispatch, candidate.best_fit) {
                (true, true) if !candidate.serves_previous_release => 0,
                (true, true) => 1,
                (true, false) => 2,
                (false, _) => 3,
            };
            tier(left)
                .cmp(&tier(right))
                .then(right.score.total_cmp(&left.score))
        });
        return QualityOutcome { hold: false, fell_back: false };
    }
    let held_index = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| candidate.best_fit && candidate.mode == "COOLDOWN")
        .min_by(|(_, left), (_, right)| {
            left.recovery_wait
                .cmp(&right.recovery_wait)
                .then(left.pool_order.cmp(&right.pool_order))
        })
        .map(|(index, _)| index);
    match held_index {
        Some(index) => {
            let held = candidates.remove(index);
            order_by_score(candidates);
            candidates.insert(0, held);
            QualityOutcome { hold: true, fell_back: false }
        }
        None => {
            let any_dispatchable = candidates.iter().any(|candidate| candidate.can_dispatch);
            if any_dispatchable {
                order_by_score(candidates);
                QualityOutcome { hold: false, fell_back: true }
            } else {
                candidates.sort_by(|left, right| {
                    right
                        .best_fit
                        .cmp(&left.best_fit)
                        .then(right.score.total_cmp(&left.score))
                });
                QualityOutcome { hold: false, fell_back: false }
            }
        }
    }
}

fn restrict_policy_targets(mut policy: Value, allowed: impl Fn(&str) -> bool) -> Value {
    if let Some(object) = policy.as_object_mut() {
        let filtered: Vec<Value> = object
            .get("offload_targets")
            .and_then(Value::as_array)
            .map(|targets| {
                targets
                    .iter()
                    .filter(|target| {
                        target
                            .get("pool_id")
                            .and_then(Value::as_str)
                            .is_some_and(&allowed)
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let next_target = filtered
            .first()
            .and_then(|target| target.get("pool_id"))
            .cloned()
            .unwrap_or(Value::Null);
        let has_target = !next_target.is_null();
        object.insert("offload_targets".to_string(), Value::Array(filtered));
        object.insert("offload_to_pool".to_string(), next_target);
        if !has_target {
            object.insert("offload_recommended".to_string(), Value::Bool(false));
        }
    }
    policy
}

fn routing_guidance(
    importance: &str,
    profile: &RoleProfile,
    quality_priority: bool,
    outcome: &QualityOutcome,
    primary: Option<&Candidate>,
    surplus: Option<&Candidate>,
) -> String {
    let reminder = "High and critical tasks stay on the best-fit model even when limits are tight; offload only routine (importance=normal) work.";
    if !quality_priority {
        return format!(
            "importance=normal: routine '{}' work may offload to any pool with BURN or STANDARD headroom. Set importance=high or critical to keep it on the best-fit pools ({}).",
            profile.role,
            profile.best_fit_pools.join(", ")
        );
    }
    let Some(primary) = primary else {
        return format!("importance={importance}: no pool is available for role '{}'. {reminder}", profile.role);
    };
    if outcome.hold {
        let skipped = surplus.map_or_else(
            || "no lower-fit pool is dispatchable".to_string(),
            |pool| format!("lower-fit pool '{}' stays a fallback only", pool.pool_id),
        );
        let recovery = match primary.recovery_wait {
            RecoveryWait::Known(seconds) => format!("{seconds}s until recovery"),
            RecoveryWait::Unknown => "recovery time unknown".to_string(),
        };
        return format!(
            "Quality hold: best-fit pool '{}' (pstack model '{}') is in COOLDOWN ({recovery}); {skipped}. Wait for it instead of downgrading. {reminder}",
            primary.pool_id, profile.pstack_model
        );
    }
    if outcome.fell_back {
        return format!(
            "importance={importance}: no best-fit pool ({}) is dispatchable or recovering; fell back to '{}'. {reminder}",
            profile.best_fit_pools.join(", "),
            primary.pool_id
        );
    }
    if !primary.can_dispatch {
        let pool_kind = if primary.best_fit { "best-fit pool" } else { "pool" };
        return format!(
            "importance={importance}: no pool is currently dispatchable for role '{}' ({pool_kind} '{}' is {}). {reminder}",
            profile.role, primary.pool_id, primary.mode
        );
    }
    if primary.operating_mode == "ECONOMY" {
        if let Some(pool) = surplus {
            return format!(
                "Keep importance={importance} '{}' work on best-fit pool '{}' (pstack model '{}') in ECONOMY; surplus pool '{}' is not used. {reminder}",
                profile.role, primary.pool_id, profile.pstack_model, pool.pool_id
            );
        }
    }
    format!(
        "importance={importance}: routed within best-fit pools ({}) for pstack model '{}'. {reminder}",
        profile.best_fit_pools.join(", "),
        profile.pstack_model
    )
}

pub fn recommend_route(pools: &[Value], request: &RouteRequest) -> Value {
    recommend_route_restricted(pools, request, None)
}

pub fn resolve_route_profile(request: &RouteRequest) -> &'static RoleProfile {
    resolve_profile(request)
}

pub fn resolve_route_importance(request: &RouteRequest) -> &'static str {
    effective_importance(resolve_profile(request), request)
}

pub fn recommend_route_restricted(
    pools: &[Value],
    request: &RouteRequest,
    eligible_pools: Option<&HashSet<String>>,
) -> Value {
    build_route(pools, request, eligible_pools, false, None)
}

pub fn recommend_route_with_blocked_pools(
    pools: &[Value],
    request: &RouteRequest,
    eligible_pools: Option<&HashSet<String>>,
) -> Value {
    build_route(pools, request, eligible_pools, true, None)
}

pub fn recommend_route_promoting(
    pools: &[Value],
    request: &RouteRequest,
    eligible_pools: Option<&HashSet<String>>,
    keep_blocked_pools: bool,
    promoted_pool: &str,
) -> Value {
    build_route(pools, request, eligible_pools, keep_blocked_pools, Some(promoted_pool))
}

fn build_route(
    pools: &[Value],
    request: &RouteRequest,
    eligible_pools: Option<&HashSet<String>>,
    keep_blocked_pools: bool,
    promoted_pool: Option<&str>,
) -> Value {
    let profile = resolve_profile(request);
    let importance = effective_importance(profile, request);
    let quality_priority = matches!(importance, "high" | "critical");
    let urgency = request.urgency;
    let mut by_id: HashMap<&str, &Value> = HashMap::new();
    for pool in pools {
        if let Some(pool_id) = pool
            .get("pool_id")
            .and_then(Value::as_str)
            .filter(|pool_id| eligible_pools.is_none_or(|eligible| eligible.contains(*pool_id)))
        {
            by_id.insert(pool_id, pool);
        }
    }

    let include_blocked = keep_blocked_pools || urgency == "high" || quality_priority;
    let mut candidates: Vec<Candidate> = Vec::new();
    for (rank_index, pool_id) in profile.all_pools.iter().enumerate() {
        let Some(pool) = by_id.get(pool_id) else {
            continue;
        };
        if let Some(candidate) = build_candidate(
            pool,
            pool_id,
            rank_index,
            profile,
            urgency,
            include_blocked,
        ) {
            candidates.push(candidate);
        }
    }
    let outcome = if quality_priority {
        apply_quality_order(&mut candidates)
    } else {
        order_by_score(&mut candidates);
        QualityOutcome { hold: false, fell_back: false }
    };
    if let Some(promoted_index) = promoted_pool
        .and_then(|promoted| candidates.iter().position(|candidate| candidate.pool_id == promoted))
    {
        let promoted = candidates.remove(promoted_index);
        candidates.insert(0, promoted);
    }

    let primary = candidates.first();
    let surplus = dispatchable_surplus(&candidates);
    let suppressed = quality_priority
        && primary.is_some_and(|candidate| {
            candidate.best_fit
                && (outcome.hold || candidate.operating_mode == "ECONOMY")
                && (outcome.hold || surplus.is_some())
        });
    let suppressed_reason = match (suppressed, primary) {
        (true, Some(primary)) => {
            let skipped = surplus.map_or_else(
                || "no surplus pool is dispatchable".to_string(),
                |pool| format!("skipping surplus pool '{}'", pool.pool_id),
            );
            Value::from(format!(
                "Best-fit pool '{}' (pstack model '{}') is in ECONOMY ({}); {skipped} because importance={} work stays on the best-fit model.",
                primary.pool_id, profile.pstack_model, primary.mode, importance
            ))
        }
        _ => Value::Null,
    };
    let guidance = routing_guidance(importance, profile, quality_priority, &outcome, primary, surplus);

    let preferred_pool = profile
        .all_pools
        .iter()
        .find_map(|pool_id| by_id.get(pool_id).copied());
    let (offloaded_from, offload_reason) = match primary {
        Some(primary_candidate) => offload_details(profile.task_kind, &primary_candidate.entry, preferred_pool),
        None => (Value::Null, Value::Null),
    };

    if quality_priority || eligible_pools.is_some() {
        for candidate in &mut candidates {
            if let Some(object) = candidate.entry.as_object_mut() {
                if let Some(policy) = object.get("subagent_policy").cloned() {
                    let allowed = |pool_id: &str| {
                        (!quality_priority
                            || (profile.best_fit_pools.contains(&pool_id) && !serves_previous_release(profile, pool_id)))
                            && eligible_pools.is_none_or(|eligible| eligible.contains(pool_id))
                    };
                    object.insert(
                        "subagent_policy".to_string(),
                        restrict_policy_targets(policy, allowed),
                    );
                }
            }
        }
    }

    let operating_mode = candidates
        .first()
        .map(|candidate| Value::from(candidate.operating_mode.as_str()))
        .unwrap_or_else(|| Value::from("ECONOMY"));
    let subagent_policy = candidates
        .first()
        .and_then(|candidate| candidate.entry.get("subagent_policy").cloned())
        .unwrap_or_else(|| build_subagent_policy("COOLDOWN", None, Some(0)).1);
    let recommended = candidates.first().map(|candidate| candidate.entry.clone());
    let entries: Vec<Value> = candidates.into_iter().map(|candidate| candidate.entry).collect();

    let mut route = Map::new();
    route.insert("role".to_string(), Value::from(profile.role));
    route.insert("task_kind".to_string(), Value::from(profile.task_kind));
    route.insert("urgency".to_string(), Value::from(urgency));
    route.insert("importance".to_string(), Value::from(importance));
    route.insert("quality_priority".to_string(), Value::from(quality_priority));
    route.insert("pstack_tier".to_string(), Value::from(profile.pstack_tier));
    route.insert("pstack_model".to_string(), Value::from(profile.pstack_model));
    route.insert("pstack_skill".to_string(), Value::from(profile.pstack_skill));
    route.insert("recommended_models".to_string(), json!(profile.recommended_models));
    route.insert("best_fit_pools".to_string(), json!(profile.best_fit_pools));
    route.insert("operating_mode".to_string(), operating_mode);
    route.insert("subagent_policy".to_string(), subagent_policy);
    route.insert("offloaded_from".to_string(), offloaded_from);
    route.insert("offload_reason".to_string(), offload_reason);
    route.insert("quality_hold".to_string(), Value::from(outcome.hold));
    route.insert("offload_suppressed".to_string(), Value::from(suppressed));
    route.insert("offload_suppressed_reason".to_string(), suppressed_reason);
    route.insert("routing_guidance".to_string(), Value::from(guidance));
    route.insert("recommended".to_string(), recommended.unwrap_or(Value::Null));
    route.insert("candidates".to_string(), Value::Array(entries));
    Value::Object(route)
}

pub fn recommend_routing(pools: &[Value], task_kind: &str, urgency: &str) -> Value {
    recommend_route(
        pools,
        &RouteRequest {
            task_kind,
            role: None,
            urgency,
            importance: None,
        },
    )
}

pub fn compute_swarm_split(pools: &[Value]) -> Value {
    compute_swarm_split_for(pools, None)
}

pub fn compute_swarm_split_for(pools: &[Value], eligible_pools: Option<&HashSet<String>>) -> Value {
    let weighted: Vec<(String, f64)> = pools
        .iter()
        .filter_map(|pool| {
            let pacing = pool.get("pacing")?;
            let burning = pacing.get("operating_mode").and_then(Value::as_str) == Some("BURN");
            if !burning || !truthy_optional(pacing.get("can_dispatch")) {
                return None;
            }
            let pool_id = pool
                .get("pool_id")
                .and_then(Value::as_str)
                .filter(|pool_id| eligible_pools.is_none_or(|eligible| eligible.contains(*pool_id)))?;
            let five_h = finite_float(pacing.get("five_hour_used_pct"))
                .unwrap_or(0.0)
                .clamp(0.0, 100.0);
            let headroom = (100.0 - five_h).max(0.0);
            let gap = finite_float(pacing.get("gap_pct"))
                .unwrap_or(0.0)
                .clamp(1.0, 100.0);
            Some((pool_id.to_string(), headroom * gap))
        })
        .collect();
    let total: f64 = weighted.iter().map(|(_, weight)| weight).sum();
    let mut split = Map::new();
    if weighted.len() < 2 || total <= 0.0 {
        return Value::Object(split);
    }
    let mut shares: Vec<(String, f64)> = weighted
        .into_iter()
        .map(|(pool_id, weight)| (pool_id, round_to(weight / total * 100.0, 1)))
        .collect();
    let assigned: f64 = shares.iter().map(|(_, share)| share).sum();
    if let Some(largest) = shares.iter_mut().max_by(|left, right| left.1.total_cmp(&right.1)) {
        largest.1 = round_to(largest.1 + (100.0 - assigned), 1);
    }
    for (pool_id, share) in shares {
        split.insert(pool_id, Value::from(share));
    }
    Value::Object(split)
}

pub fn recommend_route_with_split(pools: &[Value], request: &RouteRequest) -> Value {
    let mut route = recommend_route(pools, request);
    if let Some(object) = route.as_object_mut() {
        object.insert("swarm_split".to_string(), compute_swarm_split(pools));
    }
    route
}

pub fn recommend_routing_with_split(pools: &[Value], task_kind: &str, urgency: &str) -> Value {
    recommend_route_with_split(
        pools,
        &RouteRequest {
            task_kind,
            role: None,
            urgency,
            importance: None,
        },
    )
}
