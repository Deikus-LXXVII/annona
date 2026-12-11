use annona::pacing::{
    apply_cross_provider_offload, build_subagent_policy, compute_swarm_split, evaluate_pool_pacing, format_countdown,
    recommend_routing, PacingInput, FALLBACK_FIVE_HOUR_WAIT_SECONDS,
};
use serde_json::{json, Value};

const NOW: f64 = 1_800_000_000.0;
const HOUR: f64 = 3600.0;

fn pacing(used: f64, resets_in_hours: f64, five_hour: Option<f64>) -> Value {
    evaluate_pool_pacing(&PacingInput {
        used_pct: Some(used),
        resets_at: Some(NOW + resets_in_hours * HOUR),
        five_hour_used_pct: five_hour,
        now_ts: Some(NOW),
        ..PacingInput::default()
    })
}

fn float(value: &Value) -> f64 {
    value.as_f64().expect("number")
}

#[test]
fn surge_enters_burn_with_twenty_agent_floor() {
    let surge = evaluate_pool_pacing(&PacingInput {
        used_pct: Some(37.0),
        resets_at: Some(NOW + 10.0 * HOUR),
        five_hour_used_pct: Some(5.0),
        five_hour_resets_at: Some(NOW + 4.0 * HOUR),
        observed_pct_per_hour: Some(1.5),
        now_ts: Some(NOW),
        ..PacingInput::default()
    });
    assert_eq!(surge["mode"], "SURGE");
    assert_eq!(surge["operating_mode"], "BURN");
    assert_eq!(surge["subagent_policy"]["consolidate_tasks"], false);
    assert_eq!(surge["subagent_policy"]["work_granularity"], "split_parallel");
    assert_eq!(surge["min_subagents"], 20);
    assert!(surge["max_subagents"].is_null());
    assert_eq!(surge["subagent_policy"]["min_subagents"], 20);
    assert!(surge["subagent_policy"]["max_subagents"].is_null());
    assert!(float(&surge["gap_pct"]) > 40.0);
    assert_eq!(surge["recommended_concurrency"], 20);
    assert!(float(&surge["projected_remaining_at_reset"]) > 40.0);
}

#[test]
fn accelerate_keeps_ten_agent_floor() {
    let accelerate = pacing(35.0, 84.0, Some(15.0));
    assert_eq!(accelerate["mode"], "ACCELERATE");
    assert_eq!(accelerate["operating_mode"], "BURN");
    assert_eq!(accelerate["min_subagents"], 10);
    assert!(accelerate["max_subagents"].is_null());
    assert_eq!(accelerate["recommended_concurrency"], 10);
}

#[test]
fn saturated_five_hour_window_cools_down_with_wait() {
    let throttled = evaluate_pool_pacing(&PacingInput {
        used_pct: Some(40.0),
        resets_at: Some(NOW + 12.0 * HOUR),
        five_hour_used_pct: Some(92.0),
        five_hour_resets_at: Some(NOW + 1800.0),
        now_ts: Some(NOW),
        ..PacingInput::default()
    });
    assert_eq!(throttled["mode"], "COOLDOWN");
    assert_eq!(throttled["operating_mode"], "ECONOMY");
    assert_eq!(throttled["subagent_policy"]["consolidate_tasks"], true);
    assert_eq!(throttled["subagent_policy"]["work_granularity"], "consolidate_single_agent");
    assert!(throttled["min_subagents"].is_null());
    assert_eq!(throttled["max_subagents"], 0);
    assert_eq!(throttled["recommended_concurrency"], 0);
    assert_eq!(throttled["can_dispatch"], false);
    assert_eq!(throttled["wait_seconds"], 1800);

    let without_reset = pacing(40.0, 12.0, Some(95.0));
    assert_eq!(without_reset["mode"], "COOLDOWN");
    assert_eq!(without_reset["wait_seconds"], FALLBACK_FIVE_HOUR_WAIT_SECONDS);
}

#[test]
fn near_target_conserves_with_five_agent_cap() {
    let near_target = pacing(89.0, 20.0, Some(20.0));
    assert_eq!(near_target["mode"], "CONSERVE");
    assert_eq!(near_target["operating_mode"], "ECONOMY");
    assert_eq!(near_target["subagent_policy"]["consolidate_tasks"], true);
    assert!(near_target["min_subagents"].is_null());
    assert_eq!(near_target["max_subagents"], 5);
    assert_eq!(near_target["recommended_concurrency"], 5);
}

#[test]
fn on_pace_is_standard_without_limits() {
    let on_pace = pacing(45.0, 84.0, Some(15.0));
    assert_eq!(on_pace["mode"], "ON_PACE");
    assert_eq!(on_pace["operating_mode"], "STANDARD");
    assert_eq!(on_pace["can_dispatch"], true);
    assert_eq!(on_pace["subagent_policy"]["consolidate_tasks"], false);
    assert!(on_pace["subagent_policy"]["min_subagents"].is_null());
    assert!(on_pace["subagent_policy"]["max_subagents"].is_null());
    assert!(on_pace["recommended_concurrency"].is_null());
}

#[test]
fn expired_weekly_reset_is_always_economy_never_standard() {
    let expired = evaluate_pool_pacing(&PacingInput {
        used_pct: Some(100.0),
        resets_at: Some(NOW - HOUR),
        five_hour_used_pct: Some(95.0),
        five_hour_resets_at: Some(NOW - 600.0),
        now_ts: Some(NOW),
        ..PacingInput::default()
    });
    assert_eq!(expired["mode"], "CONSERVE");
    assert_eq!(expired["operating_mode"], "ECONOMY");
    assert_eq!(expired["can_dispatch"], true);
    assert_eq!(expired["max_subagents"], 5);
    assert_eq!(expired["used_pct"], 0.0);
    assert_eq!(expired["five_hour_used_pct"], 0.0);

    let flagged = evaluate_pool_pacing(&PacingInput {
        used_pct: Some(0.0),
        resets_at: None,
        weekly_reset_elapsed: true,
        now_ts: Some(NOW),
        ..PacingInput::default()
    });
    assert_eq!(flagged["mode"], "CONSERVE");
    assert_eq!(flagged["operating_mode"], "ECONOMY");
    assert_eq!(flagged["max_subagents"], 5);
    assert_eq!(flagged["can_dispatch"], true);
}

#[test]
fn target_remaining_is_clamped_consistently() {
    let clamped = evaluate_pool_pacing(&PacingInput {
        used_pct: Some(10.0),
        resets_at: Some(NOW + 72.0 * HOUR),
        five_hour_used_pct: Some(5.0),
        target_remaining_pct: 100.0,
        now_ts: Some(NOW),
        ..PacingInput::default()
    });
    assert_eq!(clamped["target_remaining_pct"], 50.0);
    assert_eq!(clamped["target_used_pct"], 50.0);
    assert_eq!(clamped["mode"], "SURGE");
}

#[test]
fn reset_beyond_one_week_keeps_hours_and_drops_gap() {
    let far_reset = pacing(30.0, 200.0, Some(5.0));
    assert!(float(&far_reset["hours_until_reset"]) > 168.0);
    assert!(far_reset["gap_pct"].is_null());
    assert_eq!(far_reset["mode"], "ON_PACE");
}

#[test]
fn last_day_ahead_of_pace_is_not_surge() {
    let ahead = pacing(79.0, 24.0, Some(10.0));
    assert_ne!(ahead["mode"], "SURGE");
    assert!(float(&ahead["gap_pct"]) < 0.0);
}

#[test]
fn last_day_surplus_with_headroom_is_surge() {
    let surplus = pacing(60.0, 20.0, Some(5.0));
    assert_eq!(surplus["mode"], "SURGE");
}

#[test]
fn non_finite_inputs_and_negative_burn_are_ignored() {
    let guarded = evaluate_pool_pacing(&PacingInput {
        used_pct: Some(f64::NAN),
        resets_at: Some(f64::INFINITY),
        five_hour_used_pct: Some(f64::NAN),
        observed_pct_per_hour: Some(-2.0),
        now_ts: Some(NOW),
        ..PacingInput::default()
    });
    assert_eq!(guarded["mode"], "OBSERVE_ONLY");
    assert_eq!(guarded["can_dispatch"], false);
    assert_eq!(guarded["max_subagents"], 0);
    assert_eq!(guarded["recommended_concurrency"], 0);
    assert!(guarded["observed_pct_per_hour"].is_null());

    let negative_burn = evaluate_pool_pacing(&PacingInput {
        used_pct: Some(40.0),
        resets_at: Some(NOW + 50.0 * HOUR),
        observed_pct_per_hour: Some(-1.0),
        now_ts: Some(NOW),
        ..PacingInput::default()
    });
    assert!(negative_burn["observed_pct_per_hour"].is_null());
    assert!(negative_burn["projected_used_at_reset"].is_null());

    let unmetered = evaluate_pool_pacing(&PacingInput {
        now_ts: Some(NOW),
        ..PacingInput::default()
    });
    assert_eq!(unmetered["can_dispatch"], false);
    assert_eq!(unmetered["recommended_concurrency"], 0);
}

#[test]
fn weekly_exhaustion_waits_until_reset() {
    let exhausted = pacing(97.0, 30.0, Some(10.0));
    assert_eq!(exhausted["mode"], "COOLDOWN");
    assert_eq!(exhausted["wait_seconds"], 30 * 3600);
    assert_eq!(exhausted["can_dispatch"], false);
}

#[test]
fn countdown_formatting_matches_reference() {
    assert_eq!(format_countdown(None), "unknown");
    assert_eq!(format_countdown(Some(f64::NAN)), "unknown");
    assert_eq!(format_countdown(Some(-5.0)), "0s");
    assert_eq!(format_countdown(Some(59.4)), "59s");
    assert_eq!(format_countdown(Some(125.0)), "2m 05s");
    assert_eq!(format_countdown(Some(3.0 * 3600.0 + 120.0)), "3h 02m");
    assert_eq!(format_countdown(Some(2.0 * 86400.0 + 5.0 * 3600.0)), "2d 05h");
    assert_eq!(format_countdown(Some(0.5)), "0s");
    assert_eq!(format_countdown(Some(1.5)), "2s");
}

fn pool(pool_id: &str, label: &str, provider: &str, model: &str, pacing: &Value) -> Value {
    json!({
        "pool_id": pool_id,
        "label": label,
        "provider": provider,
        "models": [model],
        "pacing": pacing,
    })
}

fn routed_pools() -> Vec<Value> {
    let throttled = pacing(40.0, 12.0, Some(92.0));
    let surge = pacing(37.0, 10.0, Some(5.0));
    let near_target = pacing(89.0, 20.0, Some(20.0));
    let observe = evaluate_pool_pacing(&PacingInput {
        now_ts: Some(NOW),
        ..PacingInput::default()
    });
    vec![
        pool("claude", "Claude Code", "claude", "claude-sonnet-5-5", &throttled),
        pool("antigravity-3p", "Antigravity · Claude/GPT", "antigravity", "claude-opus-5-5", &surge),
        pool("antigravity-gemini", "Antigravity · Gemini", "antigravity", "gemini-4-neon", &near_target),
        pool("cursor-grok", "Grok Build / Cursor", "cursor", "grok-4.7", &observe),
    ]
}

#[test]
fn offload_targets_point_economy_pools_at_headroom() {
    let mut pools = routed_pools();
    apply_cross_provider_offload(&mut pools);
    assert_eq!(pools[0]["pacing"]["subagent_policy"]["offload_to_pool"], "antigravity-3p");
    assert!(pools[1]["pacing"]["subagent_policy"]["offload_to_pool"].is_null());
    let targets = pools[0]["pacing"]["subagent_policy"]["offload_targets"].as_array().unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0]["pool_id"], "antigravity-3p");
    assert_eq!(targets[0]["operating_mode"], "BURN");
    assert!(pools[1]["pacing"]["subagent_policy"]["offload_targets"].as_array().unwrap().is_empty());
}

#[test]
fn routing_offloads_from_economy_primary_and_hides_blocked_pools() {
    let mut pools = routed_pools();
    apply_cross_provider_offload(&mut pools);
    let route = recommend_routing(&pools, "code", "normal");
    assert_eq!(route["recommended"]["pool_id"], "antigravity-3p");
    assert_eq!(route["operating_mode"], "BURN");
    assert_eq!(route["offloaded_from"], "claude");
    assert!(route["offload_reason"].as_str().unwrap().contains("ECONOMY"));
    assert_eq!(route["recommended"]["can_dispatch"], true);
    let ids: Vec<&str> = route["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|candidate| candidate["pool_id"].as_str().unwrap())
        .collect();
    assert!(!ids.contains(&"claude"));
    assert!(!ids.contains(&"cursor-grok"));
}

#[test]
fn urgent_routing_keeps_blocked_pools_but_not_dispatchable() {
    let pools = routed_pools();
    let route = recommend_routing(&pools[3..], "review", "high");
    assert_eq!(route["recommended"]["can_dispatch"], false);
    assert_eq!(route["recommended"]["recommended_concurrency"], 0);
    assert_eq!(route["recommended"]["max_subagents"], 0);
}

#[test]
fn unknown_task_kind_falls_back_to_general() {
    let pools = routed_pools();
    let route = recommend_routing(&pools, "banana", "normal");
    assert_eq!(route["task_kind"], "general");
    assert_eq!(route["urgency"], "normal");
}

#[test]
fn empty_routing_defaults_to_economy_cooldown_policy() {
    let route = recommend_routing(&[], "code", "normal");
    assert_eq!(route["operating_mode"], "ECONOMY");
    assert!(route["recommended"].is_null());
    assert_eq!(route["subagent_policy"]["max_subagents"], 0);
    assert!(route["candidates"].as_array().unwrap().is_empty());
}

#[test]
fn subagent_policy_guidance_names_bounds() {
    let (mode, burn) = build_subagent_policy("SURGE", Some(20), None);
    assert_eq!(mode, "BURN");
    assert!(burn["guidance"].as_str().unwrap().contains("at least 20"));
    let (mode, economy) = build_subagent_policy("CONSERVE", None, Some(5));
    assert_eq!(mode, "ECONOMY");
    assert!(economy["guidance"].as_str().unwrap().contains("at 5"));
    let (mode, standard) = build_subagent_policy("ON_PACE", None, None);
    assert_eq!(mode, "STANDARD");
    assert_eq!(standard["work_granularity"], "balanced");
}

fn guarded(five_hour_used: f64, burn: Option<f64>) -> Value {
    evaluate_pool_pacing(&PacingInput {
        used_pct: Some(37.0),
        resets_at: Some(NOW + 10.0 * HOUR),
        five_hour_used_pct: Some(five_hour_used),
        five_hour_resets_at: Some(NOW + 3.0 * HOUR),
        five_hour_burn_pct_per_hour: burn,
        now_ts: Some(NOW),
        ..PacingInput::default()
    })
}

#[test]
fn five_hour_burn_guard_switches_to_economy_before_the_cap() {
    let fast = guarded(60.0, Some(100.0));
    assert_eq!(fast["mode"], "CONSERVE");
    assert_eq!(fast["operating_mode"], "ECONOMY");
    assert_eq!(fast["max_subagents"], 5);
    assert_eq!(fast["can_dispatch"], true);
    assert_eq!(float(&fast["minutes_to_5h_cap"]), 18.0);
    assert_eq!(float(&fast["five_hour_burn_pct_per_hour"]), 100.0);
    assert!(fast["reason"].as_str().unwrap().contains("5-hour burn"));
}

#[test]
fn five_hour_burn_guard_stays_quiet_for_slow_or_low_usage() {
    let slow = guarded(60.0, Some(30.0));
    assert_eq!(slow["operating_mode"], "BURN");
    assert_eq!(float(&slow["minutes_to_5h_cap"]), 60.0);
    let low = guarded(40.0, Some(500.0));
    assert_eq!(low["operating_mode"], "BURN");
    let unknown = guarded(60.0, None);
    assert_eq!(unknown["operating_mode"], "BURN");
    assert!(unknown["minutes_to_5h_cap"].is_null());
    let idle = guarded(60.0, Some(0.0));
    assert_eq!(idle["operating_mode"], "BURN");
    assert!(idle["minutes_to_5h_cap"].is_null());
}

#[test]
fn five_hour_burn_is_ignored_after_the_window_reset_and_when_negative() {
    let expired = evaluate_pool_pacing(&PacingInput {
        used_pct: Some(37.0),
        resets_at: Some(NOW + 10.0 * HOUR),
        five_hour_used_pct: Some(60.0),
        five_hour_resets_at: Some(NOW - 10.0),
        five_hour_burn_pct_per_hour: Some(100.0),
        now_ts: Some(NOW),
        ..PacingInput::default()
    });
    assert_eq!(expired["operating_mode"], "BURN");
    assert!(expired["five_hour_burn_pct_per_hour"].is_null());
    let negative = guarded(60.0, Some(-5.0));
    assert!(negative["five_hour_burn_pct_per_hour"].is_null());
}

#[test]
fn swarm_split_is_proportional_to_headroom_and_gap() {
    let pool = |pool_id: &str, five_hour: f64, gap: f64, operating_mode: &str, can_dispatch: bool| {
        json!({
            "pool_id": pool_id,
            "pacing": {
                "operating_mode": operating_mode,
                "can_dispatch": can_dispatch,
                "five_hour_used_pct": five_hour,
                "gap_pct": gap,
            },
        })
    };
    let split = compute_swarm_split(&[
        pool("claude", 20.0, 40.0, "BURN", true),
        pool("antigravity-gemini", 60.0, 40.0, "BURN", true),
        pool("antigravity-3p", 0.0, 0.0, "STANDARD", true),
        pool("opencode", 0.0, 50.0, "BURN", false),
    ]);
    let object = split.as_object().unwrap();
    assert_eq!(object.len(), 2);
    assert_eq!(float(&split["claude"]), 66.7);
    assert_eq!(float(&split["antigravity-gemini"]), 33.3);
    let total: f64 = object.values().map(float).sum();
    assert!((total - 100.0).abs() < 1e-9);
}

#[test]
fn swarm_split_is_empty_without_two_burning_pools() {
    let single = compute_swarm_split(&[json!({
        "pool_id": "claude",
        "pacing": {"operating_mode": "BURN", "can_dispatch": true, "five_hour_used_pct": null, "gap_pct": null},
    })]);
    assert!(single.as_object().unwrap().is_empty());
    assert!(compute_swarm_split(&[]).as_object().unwrap().is_empty());
}

#[test]
fn five_hour_thresholds_match_rounded_published_percentage() {
    let near_75 = guarded(74.996, Some(30.0));
    assert_eq!(float(&near_75["five_hour_used_pct"]), 75.0);
    assert_eq!(near_75["mode"], "CONSERVE");
    assert_eq!(near_75["max_subagents"], 5);

    let near_55 = guarded(54.996, Some(200.0));
    assert_eq!(float(&near_55["five_hour_used_pct"]), 55.0);
    assert_eq!(near_55["mode"], "CONSERVE");
    assert_eq!(near_55["max_subagents"], 5);

    let near_90 = guarded(89.996, Some(100.0));
    assert_eq!(float(&near_90["five_hour_used_pct"]), 90.0);
    assert_eq!(near_90["mode"], "COOLDOWN");
    assert_eq!(near_90["can_dispatch"], false);
}

#[test]
fn swarm_split_clamps_extreme_out_of_range_inputs() {
    let split = compute_swarm_split(&[
        json!({
            "pool_id": "a",
            "pacing": {"operating_mode": "BURN", "can_dispatch": true, "five_hour_used_pct": -1e308, "gap_pct": 1e308},
        }),
        json!({
            "pool_id": "b",
            "pacing": {"operating_mode": "BURN", "can_dispatch": true, "five_hour_used_pct": 0.0, "gap_pct": 100.0},
        }),
    ]);
    let object = split.as_object().unwrap();
    assert_eq!(float(&object["a"]), 50.0);
    assert_eq!(float(&object["b"]), 50.0);
}
