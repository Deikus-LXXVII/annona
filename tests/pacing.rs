use annona::pacing::{
    apply_cross_provider_offload, build_subagent_policy, compute_swarm_split, evaluate_pool_pacing, format_countdown,
    default_role_for_task_kind, recommend_route, recommend_route_with_split, recommend_routing, role_profile,
    PacingInput, RouteRequest, FALLBACK_FIVE_HOUR_WAIT_SECONDS, IMPORTANCE_LEVELS, PSTACK_ROLES, ROLE_PROFILES,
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
        pool("claude", "Claude Code", "claude", "claude-sonnet-5-6", &throttled),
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

fn conserve() -> Value {
    pacing(89.0, 20.0, Some(20.0))
}

fn surge() -> Value {
    pacing(37.0, 10.0, Some(5.0))
}

fn burn() -> Value {
    pacing(35.0, 84.0, Some(15.0))
}

fn standard() -> Value {
    pacing(43.0, 84.0, Some(10.0))
}

fn observe_only() -> Value {
    evaluate_pool_pacing(&PacingInput {
        now_ts: Some(NOW),
        ..PacingInput::default()
    })
}

fn cooldown(wait_seconds: f64) -> Value {
    evaluate_pool_pacing(&PacingInput {
        used_pct: Some(40.0),
        resets_at: Some(NOW + 12.0 * HOUR),
        five_hour_used_pct: Some(95.0),
        five_hour_resets_at: Some(NOW + wait_seconds),
        now_ts: Some(NOW),
        ..PacingInput::default()
    })
}

fn four_pools(claude: &Value, third_party: &Value, gemini: &Value, grok: &Value) -> Vec<Value> {
    let mut pools = vec![
        pool("claude", "Claude Code", "claude", "claude-sonnet-5-6", claude),
        pool("antigravity-3p", "Antigravity · Claude/GPT", "antigravity", "claude-opus-5-5", third_party),
        pool("antigravity-gemini", "Antigravity · Gemini", "antigravity", "gemini-4-neon", gemini),
        pool("cursor-grok", "Grok Build / Cursor", "cursor", "grok-4.7", grok),
    ];
    apply_cross_provider_offload(&mut pools);
    pools
}

fn request<'a>(task_kind: &'a str, role: Option<&'a str>, importance: Option<&'a str>) -> RouteRequest<'a> {
    RouteRequest {
        task_kind,
        role,
        urgency: "normal",
        importance,
    }
}

fn candidate_ids(route: &Value) -> Vec<&str> {
    route["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|candidate| candidate["pool_id"].as_str().unwrap())
        .collect()
}

#[test]
fn every_pstack_role_resolves_its_profile() {
    let expected = [
        ("feature", "code", "worker", "sonnet", "normal", vec!["claude", "antigravity-3p", "antigravity-gemini"]),
        ("refactoring", "code", "worker", "sonnet", "normal", vec!["claude", "antigravity-3p", "antigravity-gemini"]),
        ("bug-fix", "code", "default", "opus", "high", vec!["claude", "antigravity-3p"]),
        ("perf-issue", "code", "default", "opus", "high", vec!["claude", "antigravity-3p"]),
        ("hillclimb", "code", "default", "opus", "high", vec!["claude", "antigravity-3p"]),
        ("judgment", "architecture", "default", "opus", "high", vec!["claude", "antigravity-3p"]),
        ("strongest-judgment", "architecture", "strongest", "fable", "critical", vec!["claude", "antigravity-3p"]),
        ("thermos", "review", "default", "opus", "high", vec!["claude", "antigravity-3p"]),
        ("no-comments", "code", "worker", "sonnet", "normal", vec!["claude", "antigravity-3p", "antigravity-gemini"]),
        ("swarm", "general", "worker", "sonnet", "normal", vec!["claude", "antigravity-3p", "antigravity-gemini", "cursor-grok"]),
        ("arena", "general", "panel", "panel", "high", vec!["claude", "antigravity-3p", "antigravity-gemini", "cursor-grok"]),
        ("interrogate", "review", "panel", "panel", "high", vec!["claude", "antigravity-3p", "antigravity-gemini", "cursor-grok"]),
        ("review", "review", "cross-provider", "grok", "normal", vec!["cursor-grok", "antigravity-gemini", "claude", "antigravity-3p"]),
        ("research", "research", "cross-provider", "grok", "normal", vec!["cursor-grok", "antigravity-gemini"]),
        ("general", "general", "balanced", "sonnet", "normal", vec!["claude", "antigravity-gemini", "antigravity-3p", "cursor-grok"]),
    ];
    assert_eq!(PSTACK_ROLES.len(), expected.len());
    assert_eq!(ROLE_PROFILES.len(), expected.len());
    assert_eq!(IMPORTANCE_LEVELS, ["normal", "high", "critical"]);
    let pools = four_pools(&standard(), &standard(), &standard(), &standard());
    for (role, task_kind, tier, model, importance, best_fit) in expected {
        assert!(PSTACK_ROLES.contains(&role), "{role}");
        let profile = role_profile(role).unwrap_or_else(|| panic!("profile for {role}"));
        assert_eq!(profile.task_kind, task_kind, "{role}");
        assert_eq!(profile.pstack_tier, tier, "{role}");
        assert_eq!(profile.pstack_model, model, "{role}");
        assert_eq!(profile.default_importance, importance, "{role}");
        assert_eq!(profile.best_fit_pools, best_fit.as_slice(), "{role}");
        assert!(profile.best_fit_pools.iter().all(|pool_id| profile.all_pools.contains(pool_id)), "{role}");
        assert_eq!(&profile.all_pools[..profile.best_fit_pools.len()], profile.best_fit_pools, "{role} best_fit prefix");
        let route = recommend_route(&pools, &request("general", Some(role), None));
        assert_eq!(route["role"], role);
        assert_eq!(route["task_kind"], task_kind, "{role}");
        assert_eq!(route["pstack_tier"], tier, "{role}");
        assert_eq!(route["pstack_model"], model, "{role}");
        assert_eq!(route["importance"], importance, "{role}");
        assert_eq!(route["quality_priority"], importance != "normal", "{role}");
        assert_eq!(route["best_fit_pools"], json!(best_fit), "{role}");
        assert_eq!(route["recommended"]["model_fit"], "best_fit", "{role}");
    }
}

#[test]
fn role_recommended_models_and_skills_follow_pstack_release() {
    let feature = role_profile("feature").unwrap();
    assert_eq!(feature.recommended_models, ["claude-sonnet-5-6", "gemini-helium"]);
    let swarm = role_profile("swarm").unwrap();
    assert_eq!(swarm.recommended_models, ["claude-sonnet-5-6", "gemini-helium", "gemini-4-neon"]);
    assert_eq!(swarm.pstack_skill, "swarm");
    assert_eq!(role_profile("strongest-judgment").unwrap().recommended_models, ["claude-fable-5-2", "claude-opus-5-6"]);
    assert_eq!(role_profile("thermos").unwrap().pstack_skill, "thermos");
    assert_eq!(role_profile("no-comments").unwrap().pstack_skill, "no-comments");
    assert_eq!(role_profile("review").unwrap().pstack_skill, "change-review");
    assert_eq!(role_profile("research").unwrap().pstack_skill, "web-research");
    assert_eq!(role_profile("arena").unwrap().recommended_models.len(), 6);
    assert!(role_profile("banana").is_none());
}

#[test]
fn omitted_role_maps_task_kind_to_default_role() {
    assert_eq!(default_role_for_task_kind("code"), "feature");
    assert_eq!(default_role_for_task_kind("architecture"), "strongest-judgment");
    assert_eq!(default_role_for_task_kind("review"), "review");
    assert_eq!(default_role_for_task_kind("research"), "research");
    assert_eq!(default_role_for_task_kind("general"), "general");
    assert_eq!(default_role_for_task_kind("banana"), "general");
    let pools = four_pools(&standard(), &standard(), &standard(), &standard());
    let route = recommend_route(&pools, &request("architecture", None, None));
    assert_eq!(route["role"], "strongest-judgment");
    assert_eq!(route["importance"], "critical");
    let code = recommend_route(&pools, &request("code", None, None));
    assert_eq!(code["role"], "feature");
    assert_eq!(code["importance"], "normal");
    assert_eq!(code["quality_priority"], false);
}

#[test]
fn role_overrides_task_kind() {
    let pools = four_pools(&standard(), &standard(), &standard(), &standard());
    let route = recommend_route(&pools, &request("research", Some("bug-fix"), None));
    assert_eq!(route["task_kind"], "code");
    assert_eq!(route["role"], "bug-fix");
}

#[test]
fn importance_resolution_prefers_explicit_then_role_default_then_urgency() {
    let pools = four_pools(&standard(), &standard(), &standard(), &standard());
    let explicit_normal = recommend_route(&pools, &request("code", Some("bug-fix"), Some("normal")));
    assert_eq!(explicit_normal["importance"], "normal");
    assert_eq!(explicit_normal["quality_priority"], false);
    let explicit_critical = recommend_route(&pools, &request("code", Some("feature"), Some("critical")));
    assert_eq!(explicit_critical["importance"], "critical");
    let urgent = recommend_route(
        &pools,
        &RouteRequest { task_kind: "code", role: Some("feature"), urgency: "high", importance: None },
    );
    assert_eq!(urgent["importance"], "high");
    assert_eq!(urgent["quality_priority"], true);
    let urgent_critical_default = recommend_route(
        &pools,
        &RouteRequest { task_kind: "architecture", role: None, urgency: "high", importance: None },
    );
    assert_eq!(urgent_critical_default["importance"], "critical");
    let invalid = recommend_route(&pools, &request("code", Some("feature"), Some("urgent!")));
    assert_eq!(invalid["importance"], "normal");
}

#[test]
fn critical_work_stays_on_claude_in_conserve_even_when_gemini_surges() {
    let pools = four_pools(&conserve(), &conserve(), &surge(), &observe_only());
    let cases = [
        ("code", Some("bug-fix"), None),
        ("code", Some("perf-issue"), None),
        ("code", Some("hillclimb"), None),
        ("architecture", None, None),
        ("architecture", Some("judgment"), None),
        ("architecture", Some("strongest-judgment"), None),
    ];
    for (task_kind, role, importance) in cases {
        let route = recommend_route(&pools, &request(task_kind, role, importance));
        let label = format!("{task_kind} {role:?} {importance:?}");
        assert_eq!(route["recommended"]["pool_id"], "claude", "{label}");
        assert_eq!(route["recommended"]["model_fit"], "best_fit", "{label}");
        assert_eq!(route["recommended"]["can_dispatch"], true, "{label}");
        assert_eq!(route["quality_priority"], true, "{label}");
        assert_eq!(route["operating_mode"], "ECONOMY", "{label}");
        assert_eq!(route["offload_suppressed"], true, "{label}");
        assert_eq!(route["quality_hold"], false, "{label}");
        assert!(route["offloaded_from"].is_null(), "{label}");
        let reason = route["offload_suppressed_reason"].as_str().unwrap();
        assert!(reason.contains("'claude'") && reason.contains("antigravity-gemini"), "{label}: {reason}");
        assert!(reason.contains(route["pstack_model"].as_str().unwrap()), "{label}: {reason}");
        let guidance = route["routing_guidance"].as_str().unwrap();
        assert!(guidance.contains("best-fit") && guidance.contains("limits are tight"), "{label}: {guidance}");
        let gemini = route["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|candidate| candidate["pool_id"] == "antigravity-gemini")
            .unwrap();
        assert_eq!(gemini["model_fit"], "fallback", "{label}");
    }

    for importance in ["high", "critical"] {
        let sonnet_route = recommend_route(&pools, &request("code", None, Some(importance)));
        assert_eq!(sonnet_route["recommended"]["pool_id"], "antigravity-gemini", "{importance}");
        assert_eq!(sonnet_route["recommended"]["model_fit"], "best_fit", "{importance}");
        assert_eq!(sonnet_route["offload_suppressed"], false, "{importance}");
        assert_eq!(sonnet_route["offloaded_from"], "claude", "{importance}");
    }

    let grok_surging = four_pools(&conserve(), &conserve(), &conserve(), &surge());
    for importance in ["high", "critical"] {
        let held_sonnet = recommend_route(&grok_surging, &request("code", None, Some(importance)));
        assert_eq!(held_sonnet["recommended"]["pool_id"], "claude", "{importance}");
        assert_eq!(held_sonnet["recommended"]["model_fit"], "best_fit", "{importance}");
        assert_eq!(held_sonnet["offload_suppressed"], true, "{importance}");
        assert!(held_sonnet["offload_suppressed_reason"].as_str().unwrap().contains("cursor-grok"));
    }
}

#[test]
fn critical_work_ignores_gemini_burn_and_standard_surplus() {
    for surplus in [burn(), standard()] {
        let pools = four_pools(&conserve(), &conserve(), &surplus, &surplus);
        let route = recommend_route(&pools, &request("code", Some("bug-fix"), Some("critical")));
        assert_eq!(route["recommended"]["pool_id"], "claude");
        assert_eq!(route["offload_suppressed"], true);
        let feature_all_conserve = four_pools(&conserve(), &conserve(), &conserve(), &surplus);
        let feature = recommend_route(&feature_all_conserve, &request("code", None, Some("critical")));
        assert_eq!(feature["recommended"]["pool_id"], "claude");
        assert_eq!(feature["offload_suppressed"], true);
    }
}

#[test]
fn third_party_relief_never_displaces_the_current_claude_release_on_critical_code() {
    for relief in [burn(), surge(), standard()] {
        let pools = four_pools(&conserve(), &relief, &surge(), &observe_only());
        let route = recommend_route(&pools, &request("code", Some("bug-fix"), Some("critical")));
        assert_eq!(route["recommended"]["pool_id"], "claude");
        assert_eq!(route["recommended"]["model_fit"], "best_fit");
        assert_eq!(route["quality_hold"], false);
        assert_eq!(route["quality_priority"], true);
        assert!(route["offloaded_from"].is_null());
        assert_eq!(candidate_ids(&route)[1], "antigravity-3p");

        let claude_cooling = four_pools(&cooldown(900.0), &relief, &surge(), &observe_only());
        let route = recommend_route(&claude_cooling, &request("code", Some("bug-fix"), Some("critical")));
        assert_eq!(route["recommended"]["pool_id"], "antigravity-3p");
        assert_eq!(route["recommended"]["model_fit"], "best_fit");
        assert_eq!(route["quality_hold"], false);
        assert_eq!(route["offload_suppressed"], false);
        assert!(route["offload_suppressed_reason"].is_null());
        assert_eq!(route["offloaded_from"], "claude");
    }
    let feature_pools = four_pools(&conserve(), &conserve(), &surge(), &observe_only());
    let feature_route = recommend_route(&feature_pools, &request("code", None, Some("critical")));
    assert_eq!(feature_route["recommended"]["pool_id"], "antigravity-gemini");
    assert_eq!(feature_route["recommended"]["model_fit"], "best_fit");
    assert_eq!(feature_route["offload_suppressed"], false);
    assert_eq!(feature_route["offloaded_from"], "claude");
}

#[test]
fn both_claude_pools_in_cooldown_hold_instead_of_downgrading() {
    let pools = four_pools(&cooldown(3000.0), &cooldown(1200.0), &surge(), &observe_only());
    for importance in ["critical", "high"] {
        let route = recommend_route(&pools, &request("code", Some("bug-fix"), Some(importance)));
        assert_eq!(route["recommended"]["pool_id"], "antigravity-3p", "{importance}");
        assert_eq!(route["recommended"]["can_dispatch"], false);
        assert_eq!(route["recommended"]["model_fit"], "best_fit");
        assert_eq!(route["recommended"]["wait_seconds"], 1200);
        assert_eq!(route["quality_hold"], true);
        assert_eq!(route["offload_suppressed"], true);
        assert!(route["offload_suppressed_reason"].as_str().unwrap().contains("antigravity-gemini"));
        let guidance = route["routing_guidance"].as_str().unwrap();
        assert!(guidance.contains("Quality hold") && guidance.contains("antigravity-3p"), "{guidance}");
        let ids = candidate_ids(&route);
        assert_eq!(ids[0], "antigravity-3p");
        let gemini = route["candidates"].as_array().unwrap().iter().find(|c| c["pool_id"] == "antigravity-gemini").unwrap();
        assert_eq!(gemini["model_fit"], "fallback");
        assert_eq!(gemini["can_dispatch"], true);
        assert!(ids.iter().position(|id| *id == "antigravity-gemini").unwrap() > 0);
    }

    let all_best_fit_cooling = four_pools(&cooldown(3000.0), &cooldown(1200.0), &cooldown(900.0), &surge());
    let held_feature = recommend_route(&all_best_fit_cooling, &request("code", None, Some("critical")));
    assert_eq!(held_feature["recommended"]["pool_id"], "antigravity-gemini");
    assert_eq!(held_feature["recommended"]["wait_seconds"], 900);
    assert_eq!(held_feature["quality_hold"], true);
    assert_eq!(held_feature["offload_suppressed"], true);
    assert!(held_feature["offload_suppressed_reason"].as_str().unwrap().contains("cursor-grok"));
}

#[test]
fn quality_hold_guidance_says_recovery_is_unknown_instead_of_zero_seconds() {
    let unknown_reset = json!({"mode": "COOLDOWN", "operating_mode": "ECONOMY", "can_dispatch": false, "wait_seconds": 0});
    let pools = four_pools(&unknown_reset, &unknown_reset, &surge(), &surge());
    let route = recommend_route(&pools, &request("code", Some("bug-fix"), Some("critical")));
    assert_eq!(route["quality_hold"], true);
    let guidance = route["routing_guidance"].as_str().unwrap();
    assert!(guidance.contains("recovery time unknown"), "{guidance}");
    assert!(!guidance.contains("0s"), "{guidance}");

    let known = four_pools(&cooldown(900.0), &cooldown(1200.0), &surge(), &surge());
    let route = recommend_route(&known, &request("code", Some("bug-fix"), Some("critical")));
    assert!(route["routing_guidance"].as_str().unwrap().contains("900s until recovery"));
}

#[test]
fn hold_breaks_wait_ties_by_preference_order() {
    let pools = four_pools(&cooldown(1500.0), &cooldown(1500.0), &surge(), &surge());
    let route = recommend_route(&pools, &request("code", Some("bug-fix"), None));
    assert_eq!(route["recommended"]["pool_id"], "claude");
    assert_eq!(route["quality_hold"], true);
    let faster_first = four_pools(&cooldown(2500.0), &cooldown(1500.0), &surge(), &surge());
    let route = recommend_route(&faster_first, &request("code", Some("bug-fix"), None));
    assert_eq!(route["recommended"]["pool_id"], "antigravity-3p");
}

#[test]
fn hold_without_any_fallback_still_reports_suppression() {
    let pools = four_pools(&cooldown(900.0), &cooldown(1800.0), &observe_only(), &observe_only());
    let route = recommend_route(&pools, &request("architecture", None, None));
    assert_eq!(route["recommended"]["pool_id"], "claude");
    assert_eq!(route["quality_hold"], true);
    assert_eq!(route["offload_suppressed"], true);
    assert!(route["offload_suppressed_reason"].as_str().unwrap().contains("no surplus pool"));
}

#[test]
fn routine_code_still_offloads_to_surplus_gemini() {
    for claude_state in [conserve(), cooldown(2000.0)] {
        let pools = four_pools(&claude_state, &cooldown(2400.0), &surge(), &observe_only());
        let route = recommend_route(&pools, &request("code", None, None));
        assert_eq!(route["recommended"]["pool_id"], "antigravity-gemini");
        assert_eq!(route["recommended"]["model_fit"], "best_fit");
        assert_eq!(route["quality_priority"], false);
        assert_eq!(route["offload_suppressed"], false);
        assert_eq!(route["quality_hold"], false);
        assert_eq!(route["offloaded_from"], "claude");
        assert!(route["offload_reason"].as_str().unwrap().contains("antigravity-gemini"));
        assert!(route["routing_guidance"].as_str().unwrap().contains("importance=normal"));

        let routine_opus = recommend_route(&pools, &request("code", Some("bug-fix"), Some("normal")));
        assert_eq!(routine_opus["recommended"]["pool_id"], "antigravity-gemini");
        assert_eq!(routine_opus["recommended"]["model_fit"], "fallback");
    }
}

#[test]
fn explicit_normal_importance_lets_bug_fix_offload() {
    let pools = four_pools(&conserve(), &conserve(), &surge(), &observe_only());
    let route = recommend_route(&pools, &request("code", Some("bug-fix"), Some("normal")));
    assert_eq!(route["recommended"]["pool_id"], "antigravity-gemini");
    assert_eq!(route["offload_suppressed"], false);
}

#[test]
fn review_and_research_with_observe_only_grok_pick_gemini() {
    let pools = four_pools(&standard(), &standard(), &standard(), &observe_only());
    for role in ["review", "research"] {
        for (urgency, importance) in [("normal", None), ("high", None), ("normal", Some("high")), ("normal", Some("critical"))] {
            let route = recommend_route(
                &pools,
                &RouteRequest { task_kind: "general", role: Some(role), urgency, importance },
            );
            let label = format!("{role} {urgency} {importance:?}");
            assert_eq!(route["recommended"]["pool_id"], "antigravity-gemini", "{label}");
            assert_eq!(route["recommended"]["can_dispatch"], true, "{label}");
            assert_eq!(route["recommended"]["model_fit"], "best_fit", "{label}");
            assert_eq!(route["quality_hold"], false, "{label}");
        }
    }
    let by_kind = recommend_routing(&pools, "review", "normal");
    assert_eq!(by_kind["recommended"]["pool_id"], "antigravity-gemini");
}

#[test]
fn quality_work_falls_back_when_best_fit_pools_are_unmetered() {
    let pools = four_pools(&standard(), &standard(), &observe_only(), &observe_only());
    let route = recommend_route(&pools, &request("research", None, Some("high")));
    assert_eq!(route["recommended"]["pool_id"], "claude");
    assert_eq!(route["recommended"]["model_fit"], "fallback");
    assert_eq!(route["quality_hold"], false);
    assert_eq!(route["offload_suppressed"], false);
    assert!(route["routing_guidance"].as_str().unwrap().contains("fell back"));
}

#[test]
fn quality_work_with_no_dispatchable_pool_reports_blocked_primary() {
    let pools = four_pools(&observe_only(), &observe_only(), &observe_only(), &observe_only());
    let route = recommend_route(&pools, &request("code", None, Some("critical")));
    assert_eq!(route["recommended"]["can_dispatch"], false);
    assert_eq!(route["quality_hold"], false);
    assert_eq!(route["recommended"]["max_subagents"], 0);
}

#[test]
fn dispatchable_best_fit_wins_over_higher_scoring_fallback() {
    let pools = four_pools(&standard(), &conserve(), &surge(), &surge());
    let route = recommend_route(&pools, &request("code", Some("bug-fix"), Some("critical")));
    assert_eq!(route["recommended"]["pool_id"], "claude");
    assert_eq!(route["offload_suppressed"], false);
    let ids = candidate_ids(&route);
    assert_eq!(&ids[..2], ["claude", "antigravity-3p"]);

    let feature_pools = four_pools(&standard(), &conserve(), &conserve(), &surge());
    let feature_route = recommend_route(&feature_pools, &request("code", None, Some("critical")));
    assert_eq!(feature_route["recommended"]["pool_id"], "claude");
    assert_eq!(feature_route["offload_suppressed"], false);
    let feature_ids = candidate_ids(&feature_route);
    assert_eq!(&feature_ids[..3], ["claude", "antigravity-gemini", "antigravity-3p"]);
}

#[test]
fn route_with_split_reuses_the_single_routing_engine() {
    let pools = four_pools(&burn(), &surge(), &surge(), &observe_only());
    let with_split = recommend_route_with_split(&pools, &request("code", Some("feature"), None));
    let plain = recommend_route(&pools, &request("code", Some("feature"), None));
    assert!(!with_split["swarm_split"].as_object().unwrap().is_empty());
    let mut stripped = with_split.clone();
    stripped.as_object_mut().unwrap().remove("swarm_split");
    assert_eq!(stripped, plain);
    let legacy = annona::pacing::recommend_routing_with_split(&pools, "code", "normal");
    assert_eq!(legacy, with_split);
}

#[test]
fn economy_policy_guidance_keeps_critical_work_on_best_fit() {
    for mode in ["CONSERVE", "COOLDOWN"] {
        let (operating, policy) = build_subagent_policy(mode, None, Some(5));
        assert_eq!(operating, "ECONOMY");
        let guidance = policy["guidance"].as_str().unwrap();
        assert!(guidance.contains("importance=normal"), "{mode}");
        assert!(guidance.contains("high/critical"), "{mode}");
        assert!(guidance.contains("best-fit"), "{mode}");
    }
}

#[test]
fn quality_priority_clears_lower_fit_offload_targets_in_route_policy() {
    let mut pools = four_pools(&conserve(), &cooldown(600.0), &surge(), &observe_only());
    apply_cross_provider_offload(&mut pools);
    assert_eq!(pools[0]["pacing"]["subagent_policy"]["offload_to_pool"], "antigravity-gemini");

    let route = recommend_route(&pools, &request("code", Some("bug-fix"), Some("critical")));
    assert_eq!(route["recommended"]["pool_id"], "claude");
    assert_eq!(route["offload_suppressed"], true);
    assert_eq!(route["subagent_policy"]["offload_recommended"], false);
    assert!(route["subagent_policy"]["offload_to_pool"].is_null());
    assert!(route["subagent_policy"]["offload_targets"].as_array().unwrap().is_empty());
    assert!(route["recommended"]["subagent_policy"]["offload_to_pool"].is_null());
    assert_eq!(route["candidates"][0]["pool_id"], "claude");
    assert_eq!(route["candidates"][0]["subagent_policy"]["offload_recommended"], false);
    assert!(route["candidates"][0]["subagent_policy"]["offload_to_pool"].is_null());
    assert!(route["candidates"][0]["subagent_policy"]["offload_targets"].as_array().unwrap().is_empty());
}

#[test]
fn blocked_lower_fit_cooldown_never_outranks_unmetered_best_fit() {
    let pools = four_pools(&observe_only(), &observe_only(), &cooldown(600.0), &observe_only());
    let route = recommend_route(&pools, &request("code", Some("bug-fix"), None));
    assert_eq!(route["recommended"]["pool_id"], "claude");
    assert_eq!(route["recommended"]["model_fit"], "best_fit");
    assert_eq!(route["recommended"]["can_dispatch"], false);
    assert_eq!(route["quality_hold"], false);
    let guidance = route["routing_guidance"].as_str().unwrap();
    assert!(guidance.contains("no pool is currently dispatchable"), "{guidance}");
    assert!(!guidance.contains("routed within best-fit"), "{guidance}");
}
