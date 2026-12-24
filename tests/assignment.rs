mod support;

use std::collections::HashSet;
use std::sync::Arc;

use annona::assignment::{
    allowed_models, evaluate_route, new_route_id, route_with_assignment_at, AssignmentFilters, Decision,
};
use annona::mcp::{handle_request, tools, McpContext};
use annona::pacing::{
    apply_cross_provider_offload, evaluate_pool_pacing, resolve_route_importance, resolve_route_profile, PacingInput,
    RouteRequest, ROLE_PROFILES,
};
use annona::pools::POOL_REGISTRY;
use annona::store::Store;
use serde_json::{json, Value};
use support::{request, scenario_collector, start_server, test_config};

const NOW: f64 = 1_800_000_000.0;
const HOUR: f64 = 3600.0;
const TOKEN: &str = "secret-tok";

fn pacing(used: f64, resets_in_hours: f64, five_hour: Option<f64>) -> Value {
    evaluate_pool_pacing(&PacingInput {
        used_pct: Some(used),
        resets_at: Some(NOW + resets_in_hours * HOUR),
        five_hour_used_pct: five_hour,
        now_ts: Some(NOW),
        ..PacingInput::default()
    })
}

fn surge() -> Value {
    pacing(37.0, 10.0, Some(5.0))
}

fn conserve() -> Value {
    pacing(89.0, 20.0, Some(20.0))
}

fn burn() -> Value {
    pacing(35.0, 84.0, Some(15.0))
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

fn pool(pool_id: &str, provider: &str, model: &str, pacing: &Value) -> Value {
    json!({
        "pool_id": pool_id,
        "label": pool_id,
        "provider": provider,
        "models": [model],
        "pacing": pacing,
    })
}

fn named_pool(pool_id: &str, pacing: &Value) -> Value {
    match pool_id {
        "claude" => pool("claude", "claude", "claude-sonnet-5-6", pacing),
        "antigravity-3p" => pool("antigravity-3p", "antigravity", "claude-opus-5-5", pacing),
        "antigravity-gemini" => pool("antigravity-gemini", "antigravity", "gemini-4-neon", pacing),
        "cursor-grok" => pool("cursor-grok", "cursor", "grok-4.7", pacing),
        other => panic!("unknown pool {other}"),
    }
}

fn overview_at(ts: f64, pools: Vec<(&str, Value)>) -> Value {
    let mut entries: Vec<Value> = pools
        .iter()
        .map(|(pool_id, pool_pacing)| named_pool(pool_id, pool_pacing))
        .collect();
    apply_cross_provider_offload(&mut entries);
    json!({"version": annona::VERSION, "ts": ts, "pools": entries})
}

fn overview(pools: Vec<(&str, Value)>) -> Value {
    overview_at(NOW, pools)
}

fn all_surge() -> Value {
    overview(vec![
        ("claude", surge()),
        ("antigravity-3p", surge()),
        ("antigravity-gemini", surge()),
        ("cursor-grok", surge()),
    ])
}

fn open_store() -> (tempfile::TempDir, Store) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(&directory.path().join("annona.db")).unwrap();
    (directory, store)
}

fn request_for<'a>(role: &'a str, importance: Option<&'a str>) -> RouteRequest<'a> {
    RouteRequest { task_kind: "general", role: Some(role), urgency: "normal", importance }
}

fn route(
    store: &Store,
    overview: &Value,
    role: &str,
    importance: Option<&str>,
    filters: &AssignmentFilters,
) -> Value {
    route_with_assignment_at(store, overview, &request_for(role, importance), filters, NOW).unwrap()
}

fn candidate_pool_ids(route: &Value) -> Vec<String> {
    route["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|candidate| candidate["pool_id"].as_str().unwrap().to_string())
        .collect()
}

fn claude_author<'a>() -> AssignmentFilters<'a> {
    AssignmentFilters { author_family: Some("claude"), ..AssignmentFilters::default() }
}

fn models(list: &[&str]) -> Vec<String> {
    list.iter().map(|model| model.to_string()).collect()
}

#[test]
fn review_by_claude_author_never_yields_claude_family() {
    let (_directory, store) = open_store();
    let result = route(&store, &all_surge(), "review", None, &claude_author());
    let assignment = &result["assignment"];
    assert_eq!(assignment["decision"], "dispatch");
    let pool_id = assignment["target"]["pool_id"].as_str().unwrap();
    assert!(matches!(pool_id, "cursor-grok" | "antigravity-gemini"), "{pool_id}");
    assert!(!assignment["target"]["model"].as_str().unwrap().starts_with("claude-"));
    for candidate in candidate_pool_ids(&result) {
        assert!(candidate != "claude" && candidate != "antigravity-3p", "{candidate}");
    }
    let fallback_model = assignment["fallback"]["model"].as_str().unwrap();
    assert!(!fallback_model.starts_with("claude-"), "{fallback_model}");
}

#[test]
fn review_by_claude_author_is_unavailable_when_only_claude_family_pools_exist() {
    let (_directory, store) = open_store();
    let claude_only = overview(vec![("claude", surge()), ("antigravity-3p", surge())]);
    let result = route(&store, &claude_only, "review", None, &claude_author());
    assert_eq!(result["assignment"]["decision"], "unavailable");
    assert_eq!(result["assignment"]["reason"], "no_candidate_pool");
    assert!(result["assignment"]["target"].is_null());
    assert!(result["recommended"].is_null());
}

#[test]
fn review_without_author_or_with_explicit_opt_out_may_use_claude() {
    let (_directory, store) = open_store();
    let claude_only = overview(vec![("claude", surge())]);
    let anonymous = route(&store, &claude_only, "review", None, &AssignmentFilters::default());
    assert_eq!(anonymous["assignment"]["target"]["pool_id"], "claude");
    let opted_out = AssignmentFilters {
        author_family: Some("claude"),
        require_independent_review: Some(false),
        ..AssignmentFilters::default()
    };
    let relaxed = route(&store, &claude_only, "review", None, &opted_out);
    assert_eq!(relaxed["assignment"]["target"]["pool_id"], "claude");
}

#[test]
fn independence_is_opt_in_outside_the_review_role() {
    let (_directory, store) = open_store();
    let claude_only = overview(vec![("claude", surge())]);
    let implicit = route(&store, &claude_only, "feature", None, &claude_author());
    assert_eq!(implicit["assignment"]["target"]["pool_id"], "claude");
    let required = AssignmentFilters {
        author_family: Some("Claude"),
        require_independent_review: Some(true),
        ..AssignmentFilters::default()
    };
    let enforced = route(&store, &claude_only, "feature", None, &required);
    assert_eq!(enforced["assignment"]["decision"], "unavailable");
}

#[test]
fn other_author_families_exclude_only_their_own_pools() {
    let (_directory, store) = open_store();
    let grok_author = AssignmentFilters { author_family: Some("grok"), ..AssignmentFilters::default() };
    let result = route(&store, &all_surge(), "review", None, &grok_author);
    assert_eq!(result["assignment"]["decision"], "dispatch");
    assert!(!candidate_pool_ids(&result).contains(&"cursor-grok".to_string()));
    assert!(candidate_pool_ids(&result).contains(&"claude".to_string()));
    let gemini_author = AssignmentFilters { author_family: Some("gemini"), ..AssignmentFilters::default() };
    let result = route(&store, &all_surge(), "review", None, &gemini_author);
    assert!(!candidate_pool_ids(&result).contains(&"antigravity-gemini".to_string()));
}

#[test]
fn fable_request_never_dispatches_to_third_party_claude_pool() {
    let (_directory, store) = open_store();
    let healthy_third_party = overview(vec![
        ("claude", conserve()),
        ("antigravity-3p", surge()),
        ("antigravity-gemini", surge()),
        ("cursor-grok", surge()),
    ]);
    let result = route(&store, &healthy_third_party, "strongest-judgment", None, &AssignmentFilters::default());
    assert!(!candidate_pool_ids(&result).contains(&"antigravity-3p".to_string()));
    assert_eq!(result["assignment"]["target"]["pool_id"], "claude");
    assert_eq!(result["assignment"]["target"]["model"], "claude-fable-5-2");
    assert!(result["assignment"]["fallback"].is_null());

    let claude_cooling = overview(vec![
        ("claude", cooldown(1200.0)),
        ("antigravity-3p", surge()),
        ("antigravity-gemini", surge()),
        ("cursor-grok", surge()),
    ]);
    let held = route(&store, &claude_cooling, "strongest-judgment", None, &AssignmentFilters::default());
    assert_eq!(held["assignment"]["decision"], "wait");
    assert_eq!(held["assignment"]["reason"], "quality_hold");
    assert!(!candidate_pool_ids(&held).contains(&"antigravity-3p".to_string()));

    let only_fable = AssignmentFilters {
        available_models: Some(&["claude-fable-5-2".to_string()]),
        ..AssignmentFilters::default()
    };
    let narrowed = route(&store, &healthy_third_party, "strongest-judgment", None, &only_fable);
    assert_eq!(narrowed["assignment"]["target"]["pool_id"], "claude");
    assert_eq!(candidate_pool_ids(&narrowed), vec!["claude"]);
}

#[test]
fn available_models_limits_targets_and_marks_substitution() {
    let (_directory, store) = open_store();
    let opus_only = models(&["claude-opus-5-6", "claude-opus-5-5"]);
    let filters = AssignmentFilters { available_models: Some(&opus_only), ..AssignmentFilters::default() };
    let substituted = route(&store, &all_surge(), "strongest-judgment", None, &filters);
    let assignment = &substituted["assignment"];
    assert_eq!(assignment["decision"], "dispatch");
    assert_eq!(assignment["target"]["pool_id"], "claude");
    assert_eq!(assignment["target"]["model"], "claude-opus-5-6");
    assert_eq!(assignment["reason"], "best_fit");

    let exact = route(&store, &all_surge(), "bug-fix", None, &filters);
    assert_eq!(exact["assignment"]["target"]["model"], "claude-opus-5-6");
    assert_eq!(exact["assignment"]["reason"], "best_fit");

    let neon_only = models(&["gemini-4-neon"]);
    let filters = AssignmentFilters { available_models: Some(&neon_only), ..AssignmentFilters::default() };
    let fallback_pool = route(&store, &all_surge(), "bug-fix", Some("normal"), &filters);
    assert_eq!(candidate_pool_ids(&fallback_pool), vec!["antigravity-gemini"]);
    assert_eq!(fallback_pool["assignment"]["target"]["model"], "gemini-4-neon");
    assert_eq!(fallback_pool["assignment"]["reason"], "model_substituted");

    let quality_bug_fix = route(&store, &all_surge(), "bug-fix", None, &filters);
    assert_eq!(quality_bug_fix["assignment"]["decision"], "unavailable");
    assert_eq!(quality_bug_fix["assignment"]["reason"], "primary_model_unavailable");
    assert!(quality_bug_fix["assignment"]["target"].is_null());
}

#[test]
fn registry_defaults_apply_without_available_models() {
    let (_directory, store) = open_store();
    let result = route(&store, &all_surge(), "feature", None, &AssignmentFilters::default());
    let target = &result["assignment"]["target"];
    assert_eq!(target["pool_id"], "claude");
    assert_eq!(target["driver_kind"], "claudeAgent");
    assert_eq!(target["provider_instance_id"], "claudeAgent");
    assert_eq!(target["model"], "claude-sonnet-5-6");
    assert_eq!(target["options"], json!({"effort": "high"}));
    assert_eq!(result["assignment"]["skill"], "poteto-mode");

    let grok = route(&store, &all_surge(), "research", None, &AssignmentFilters::default());
    let target = &grok["assignment"]["target"];
    assert_eq!(target["pool_id"], "cursor-grok");
    assert_eq!(target["driver_kind"], "cursor");
    assert_eq!(target["model"], "grok-4.7");
    assert_eq!(target["options"], json!({"reasoning": "high"}));
    assert_eq!(grok["assignment"]["skill"], "web-research");

    let gemini = overview(vec![("antigravity-gemini", surge())]);
    let helium = route(&store, &gemini, "swarm", None, &AssignmentFilters::default());
    let target = &helium["assignment"]["target"];
    assert_eq!(target["driver_kind"], "antigravity");
    assert_eq!(target["provider_instance_id"], "antigravity");
    assert_eq!(target["model"], "gemini-helium");
    assert_eq!(target["options"], json!({"thought_level": "xhigh"}));

    let neon = route(&store, &gemini, "review", None, &AssignmentFilters::default());
    let target = &neon["assignment"]["target"];
    assert_eq!(target["model"], "gemini-4-neon");
    assert_eq!(target["options"], json!({"thought_level": "high"}));
}

#[test]
fn unavailable_when_every_pool_is_filtered_out() {
    let (_directory, store) = open_store();
    let empty_list: Vec<String> = Vec::new();
    let nothing = AssignmentFilters { available_models: Some(&empty_list), ..AssignmentFilters::default() };
    let none_available = route(&store, &all_surge(), "feature", None, &nothing);
    assert_eq!(none_available["assignment"]["decision"], "unavailable");
    assert_eq!(none_available["assignment"]["reason"], "available_models_exclude_all");
    assert!(none_available["assignment"]["target"].is_null());
    assert!(none_available["assignment"]["skill"].is_null());
    assert!(none_available["assignment"]["wait_seconds"].is_null());

    let foreign = models(&["gpt-9"]);
    let unknown = AssignmentFilters { available_models: Some(&foreign), ..AssignmentFilters::default() };
    assert_eq!(route(&store, &all_surge(), "swarm", None, &unknown)["assignment"]["decision"], "unavailable");

    let only_claude = models(&["claude-sonnet-5-6", "claude-sonnet-5-5"]);
    let contradictory = AssignmentFilters {
        author_family: Some("claude"),
        available_models: Some(&only_claude),
        ..AssignmentFilters::default()
    };
    let result = route(&store, &all_surge(), "review", None, &contradictory);
    assert_eq!(result["assignment"]["decision"], "unavailable");
    assert_eq!(result["assignment"]["reason"], "available_models_exclude_all");
}

#[test]
fn route_decisions_are_persisted_with_unique_ids() {
    let (_directory, store) = open_store();
    let mut seen = HashSet::new();
    for _ in 0..50 {
        let result = route(&store, &all_surge(), "review", None, &claude_author());
        let route_id = result["assignment"]["route_id"].as_str().unwrap().to_string();
        assert!(seen.insert(route_id), "duplicate route id");
    }
    let sample = route(&store, &all_surge(), "review", Some("high"), &claude_author());
    let route_id = sample["assignment"]["route_id"].as_str().unwrap();
    let stored = store.load_route_decision(route_id).unwrap().expect("persisted");
    assert_eq!(stored["role"], "review");
    assert_eq!(stored["task_kind"], "review");
    assert_eq!(stored["importance"], "high");
    assert_eq!(stored["decision"], "dispatch");
    assert_eq!(stored["pool_id"], sample["assignment"]["target"]["pool_id"]);
    assert_eq!(stored["model"], sample["assignment"]["target"]["model"]);
    assert_eq!(stored["author_family"], "claude");
    assert_eq!(stored["reason"], sample["assignment"]["reason"]);
    assert_eq!(stored["ts"], NOW);
    assert!(store.load_route_decision("rt_missing").unwrap().is_none());

    let unavailable = route(&store, &overview(vec![("claude", surge())]), "review", None, &claude_author());
    let stored = store
        .load_route_decision(unavailable["assignment"]["route_id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(stored["decision"], "unavailable");
    assert!(stored["pool_id"].is_null());
    assert!(stored["model"].is_null());
}

#[test]
fn route_decisions_expire_with_snapshot_retention() {
    let (_directory, store) = open_store();
    let thirty_six_days = 36.0 * 24.0 * HOUR;
    let early = route_with_assignment_at(
        &store,
        &all_surge(),
        &request_for("feature", None),
        &AssignmentFilters::default(),
        NOW,
    )
    .unwrap();
    let early_id = early["assignment"]["route_id"].as_str().unwrap().to_string();
    let late = route_with_assignment_at(
        &store,
        &all_surge(),
        &request_for("feature", None),
        &AssignmentFilters::default(),
        NOW + thirty_six_days,
    )
    .unwrap();
    assert!(store.load_route_decision(&early_id).unwrap().is_none());
    assert!(store
        .load_route_decision(late["assignment"]["route_id"].as_str().unwrap())
        .unwrap()
        .is_some());
}

#[test]
fn route_ids_are_time_sortable_lowercase_ulid_like() {
    let alphabet: HashSet<char> = "0123456789abcdefghjkmnpqrstvwxyz".chars().collect();
    let earlier = new_route_id(NOW);
    let later = new_route_id(NOW + 1.0);
    for id in [&earlier, &later] {
        assert!(id.starts_with("rt_"));
        assert_eq!(id.len(), 3 + 26, "{id}");
        assert!(id[3..].chars().all(|character| alphabet.contains(&character)), "{id}");
    }
    assert!(earlier < later);
    let ids: HashSet<String> = (0..2000).map(|_| new_route_id(NOW)).collect();
    assert_eq!(ids.len(), 2000);
}

#[test]
fn staleness_follows_snapshot_age_and_passed_quota_resets() {
    let (_directory, store) = open_store();
    let fresh = overview_at(NOW - 30.0, vec![("claude", surge())]);
    let result = route(&store, &fresh, "feature", None, &AssignmentFilters::default());
    assert_eq!(result["assignment"]["stale"], false);
    assert_eq!(result["assignment"]["snapshot_age_sec"], 30.0);

    let old = overview_at(NOW - 700.0, vec![("claude", surge())]);
    let result = route(&store, &old, "feature", None, &AssignmentFilters::default());
    assert_eq!(result["assignment"]["stale"], true);
    assert_eq!(result["assignment"]["snapshot_age_sec"], 700.0);
    assert_eq!(result["assignment"]["decision"], "dispatch");

    let mut reset_passed = overview_at(NOW - 60.0, vec![("claude", surge())]);
    reset_passed["pools"][0]["five_hour_resets_at"] = Value::from(NOW - 10.0);
    let result = route(&store, &reset_passed, "feature", None, &AssignmentFilters::default());
    assert_eq!(result["assignment"]["stale"], true);

    let mut reset_ahead = overview_at(NOW - 60.0, vec![("claude", surge())]);
    reset_ahead["pools"][0]["five_hour_resets_at"] = Value::from(NOW + 600.0);
    reset_ahead["pools"][0]["resets_at"] = Value::from(NOW - 3600.0 - 60.0);
    let result = route(&store, &reset_ahead, "feature", None, &AssignmentFilters::default());
    assert_eq!(result["assignment"]["stale"], false);

    let undated = json!({"pools": fresh["pools"]});
    let result = route(&store, &undated, "feature", None, &AssignmentFilters::default());
    assert_eq!(result["assignment"]["stale"], true);
}

#[test]
fn swarm_split_is_global_and_role_eligible() {
    let (_directory, store) = open_store();
    let burning = overview(vec![
        ("claude", burn()),
        ("antigravity-3p", burn()),
        ("antigravity-gemini", burn()),
        ("cursor-grok", burn()),
    ]);
    let result = route(&store, &burning, "review", None, &claude_author());
    let global = result["swarm_split_global"].as_object().unwrap();
    assert_eq!(global.len(), 4);
    let eligible = result["swarm_split"].as_object().unwrap();
    assert_eq!(eligible.len(), 2);
    assert!(eligible.contains_key("cursor-grok") && eligible.contains_key("antigravity-gemini"));
    let total: f64 = eligible.values().map(|share| share.as_f64().unwrap()).sum();
    assert!((total - 100.0).abs() < 0.11, "{total}");

    let unrestricted = route(&store, &burning, "swarm", None, &AssignmentFilters::default());
    assert_eq!(unrestricted["swarm_split"], unrestricted["swarm_split_global"]);
}

#[test]
fn quality_first_behavior_survives_assignment() {
    let (_directory, store) = open_store();
    let claude_tight = overview(vec![
        ("claude", conserve()),
        ("antigravity-3p", cooldown(900.0)),
        ("antigravity-gemini", surge()),
        ("cursor-grok", surge()),
    ]);
    let critical = route(&store, &claude_tight, "bug-fix", Some("critical"), &AssignmentFilters::default());
    assert_eq!(critical["assignment"]["target"]["pool_id"], "claude");
    assert!(critical["assignment"]["fallback"].is_null());
    assert_eq!(candidate_pool_ids(&critical), vec!["claude", "antigravity-3p"]);
    let routine = route(&store, &claude_tight, "bug-fix", Some("normal"), &AssignmentFilters::default());
    assert_eq!(routine["assignment"]["target"]["pool_id"], "antigravity-gemini");
    assert_eq!(routine["assignment"]["reason"], "model_substituted");

    let reviewer_tight = overview(vec![
        ("claude", conserve()),
        ("antigravity-3p", cooldown(900.0)),
        ("antigravity-gemini", surge()),
        ("cursor-grok", surge()),
    ]);
    let suppressed = route(&store, &reviewer_tight, "thermos", Some("critical"), &AssignmentFilters::default());
    assert_eq!(suppressed["assignment"]["target"]["pool_id"], "claude");
    assert_eq!(suppressed["offload_suppressed"], true);

    let both_cooling = overview(vec![
        ("claude", cooldown(1500.0)),
        ("antigravity-3p", cooldown(900.0)),
        ("antigravity-gemini", surge()),
        ("cursor-grok", surge()),
    ]);
    let held = route(&store, &both_cooling, "bug-fix", Some("critical"), &AssignmentFilters::default());
    assert_eq!(held["assignment"]["decision"], "wait");
    assert_eq!(held["assignment"]["reason"], "quality_hold");
    assert_eq!(held["assignment"]["wait_seconds"], 900);
    assert!(held["assignment"]["target"].is_null());
    assert!(held["assignment"]["fallback"].is_null());

    let relief = overview(vec![
        ("claude", conserve()),
        ("antigravity-3p", surge()),
        ("antigravity-gemini", surge()),
        ("cursor-grok", surge()),
    ]);
    let normal = route(&store, &relief, "feature", None, &AssignmentFilters::default());
    assert_eq!(normal["assignment"]["decision"], "dispatch");
    let critical_feature = route(&store, &relief, "feature", Some("critical"), &AssignmentFilters::default());
    assert_eq!(critical_feature["assignment"]["target"]["pool_id"], "antigravity-gemini");
    assert_eq!(critical_feature["assignment"]["target"]["model"], "gemini-helium");
    assert_eq!(critical_feature["assignment"]["target"]["options"], json!({"thought_level": "xhigh"}));
    assert_eq!(critical_feature["assignment"]["fallback"]["pool_id"], "claude");
    assert_eq!(critical_feature["assignment"]["fallback"]["model"], "claude-sonnet-5-6");
    assert_eq!(critical_feature["candidates"][2]["pool_id"], "antigravity-3p");

    let helium_relief = route(&store, &claude_tight, "feature", Some("critical"), &AssignmentFilters::default());
    assert_eq!(helium_relief["assignment"]["target"]["pool_id"], "antigravity-gemini");
    assert_eq!(helium_relief["assignment"]["target"]["model"], "gemini-helium");
    assert_eq!(helium_relief["assignment"]["target"]["options"], json!({"thought_level": "xhigh"}));
    assert_eq!(helium_relief["assignment"]["fallback"]["pool_id"], "claude");
    assert_eq!(helium_relief["assignment"]["fallback"]["model"], "claude-sonnet-5-6");

    let all_best_fit_cooling = overview(vec![
        ("claude", cooldown(1500.0)),
        ("antigravity-3p", cooldown(900.0)),
        ("antigravity-gemini", cooldown(600.0)),
        ("cursor-grok", surge()),
    ]);
    let held_feature = route(&store, &all_best_fit_cooling, "feature", Some("critical"), &AssignmentFilters::default());
    assert_eq!(held_feature["assignment"]["decision"], "wait");
    assert_eq!(held_feature["assignment"]["reason"], "quality_hold");
    assert_eq!(held_feature["assignment"]["wait_seconds"], 600);
}

#[test]
fn unobserved_pools_without_quota_report_unavailable_or_wait() {
    let (_directory, store) = open_store();
    let blocked = overview(vec![("claude", cooldown(600.0))]);
    let result = route(&store, &blocked, "feature", Some("normal"), &AssignmentFilters::default());
    assert_eq!(result["assignment"]["decision"], "wait");
    assert_eq!(result["assignment"]["reason"], "all_pools_blocked");
    assert_eq!(result["assignment"]["wait_seconds"], 600);
    assert!(result["assignment"]["target"].is_null());
    let empty = json!({"ts": NOW, "pools": []});
    let result = route(&store, &empty, "feature", None, &AssignmentFilters::default());
    assert_eq!(result["assignment"]["decision"], "unavailable");
    assert_eq!(result["assignment"]["reason"], "no_candidate_pool");
}

fn mcp_context(states: [&'static str; 4]) -> (tempfile::TempDir, McpContext, Arc<Store>) {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path());
    let store = Arc::new(Store::open(&config.db_path()).unwrap());
    let context = McpContext::new(config)
        .with_store(Arc::clone(&store))
        .with_collector(scenario_collector(states));
    (directory, context, store)
}

fn call(context: &McpContext, arguments: Value) -> Value {
    handle_request(
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "annona_route", "arguments": arguments}}),
        context,
    )
    .unwrap()
}

fn payload(response: &Value) -> Value {
    assert_ne!(response["result"]["isError"], true, "{response}");
    serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[test]
fn mcp_schema_declares_assignment_inputs() {
    let route_tool = tools()
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "annona_route")
        .unwrap();
    let properties = &route_tool["inputSchema"]["properties"];
    assert_eq!(properties["author_family"]["type"], "string");
    assert_eq!(properties["available_models"]["type"], "array");
    assert_eq!(properties["require_independent_review"]["type"], "boolean");
    assert!(route_tool["inputSchema"].get("required").is_none());
}

#[test]
fn mcp_review_by_claude_author_gets_non_claude_assignment_and_persists_it() {
    let (_directory, context, store) = mcp_context(["surge", "surge", "surge", "surge"]);
    let compact = payload(&call(&context, json!({"role": "review", "author_family": "claude"})));
    let assignment = &compact["assignment"];
    assert_eq!(assignment["decision"], "dispatch");
    assert!(!assignment["target"]["model"].as_str().unwrap().starts_with("claude-"));
    assert_eq!(assignment["skill"], "change-review");
    assert_eq!(assignment["stale"], false);
    let route_id = assignment["route_id"].as_str().unwrap();
    let stored = store.load_route_decision(route_id).unwrap().expect("persisted");
    assert_eq!(stored["decision"], "dispatch");
    assert_eq!(stored["author_family"], "claude");

    let verbose = payload(&call(&context, json!({"role": "review", "author_family": "claude", "verbose": true})));
    for candidate in candidate_pool_ids(&verbose) {
        assert!(candidate != "claude" && candidate != "antigravity-3p");
    }
    let second_id = verbose["assignment"]["route_id"].as_str().unwrap();
    assert_ne!(second_id, route_id);
    assert!(store.load_route_decision(second_id).unwrap().is_some());
}

#[test]
fn mcp_fable_request_never_reaches_third_party_pool() {
    let (_directory, context, _store) = mcp_context(["conserve", "surge", "surge", "surge"]);
    let result = payload(&call(&context, json!({"role": "strongest-judgment", "verbose": true})));
    assert_eq!(result["assignment"]["target"]["pool_id"], "claude");
    assert_eq!(result["assignment"]["target"]["model"], "claude-fable-5-2");
    assert!(!candidate_pool_ids(&result).contains(&"antigravity-3p".to_string()));
    let narrowed = payload(&call(
        &context,
        json!({"role": "strongest-judgment", "available_models": ["claude-fable-5-2"]}),
    ));
    assert_eq!(narrowed["assignment"]["target"]["pool_id"], "claude");
}

#[test]
fn mcp_unavailable_when_available_models_exclude_everything() {
    let (_directory, context, store) = mcp_context(["surge", "surge", "surge", "surge"]);
    let result = payload(&call(&context, json!({"role": "feature", "available_models": []})));
    assert_eq!(result["assignment"]["decision"], "unavailable");
    assert_eq!(result["assignment"]["reason"], "available_models_exclude_all");
    let stored = store
        .load_route_decision(result["assignment"]["route_id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(stored["decision"], "unavailable");
}

#[test]
fn mcp_rejects_malformed_assignment_arguments() {
    let (_directory, context, _store) = mcp_context(["surge", "surge", "surge", "surge"]);
    for arguments in [
        json!({"available_models": "claude-opus-5-6"}),
        json!({"available_models": [7]}),
        json!({"author_family": 3}),
        json!({"require_independent_review": "yes"}),
    ] {
        let response = call(&context, arguments);
        assert_eq!(response["result"]["isError"], true, "{response}");
    }
}

#[test]
fn mcp_explicit_independence_flag_applies_to_any_role() {
    let (_directory, context, _store) = mcp_context(["surge", "surge", "observe", "observe"]);
    let result = payload(&call(
        &context,
        json!({"role": "feature", "author_family": "claude", "require_independent_review": true}),
    ));
    assert_eq!(result["assignment"]["decision"], "wait");
    assert_eq!(result["assignment"]["reason"], "reset_unknown");
    assert!(result["assignment"]["target"].is_null());
    let unrestricted = payload(&call(&context, json!({"role": "feature"})));
    assert_eq!(unrestricted["assignment"]["target"]["pool_id"], "claude");
}

#[test]
fn daemon_route_endpoint_returns_assignment_with_filters() {
    let directory = tempfile::tempdir().unwrap();
    let server = start_server(
        test_config(directory.path()),
        scenario_collector(["surge", "surge", "surge", "surge"]),
        TOKEN,
        None,
    );
    let headers = vec![("Authorization", "Bearer secret-tok")];
    let review = request(
        server.address,
        "GET",
        "/api/route?role=review&author_family=claude&available_models=grok-4.7,gemini-4-neon&compact=1",
        &headers,
        None,
    );
    assert_eq!(review.status, 200);
    let body = review.json();
    assert_eq!(body["assignment"]["decision"], "dispatch");
    assert!(!body["assignment"]["target"]["model"].as_str().unwrap().starts_with("claude-"));
    let route_id = body["assignment"]["route_id"].as_str().unwrap();
    assert!(server.store.load_route_decision(route_id).unwrap().is_some());

    let narrowed = request(
        server.address,
        "GET",
        "/api/route?role=review&author_family=claude&available_models=grok-4.7",
        &headers,
        None,
    )
    .json();
    assert_eq!(narrowed["assignment"]["target"]["pool_id"], "cursor-grok");
    assert_eq!(candidate_pool_ids(&narrowed), vec!["cursor-grok"]);

    let empty = request(server.address, "GET", "/api/route?role=feature&available_models=", &headers, None).json();
    assert_eq!(empty["assignment"]["decision"], "unavailable");

    let independent = request(
        server.address,
        "GET",
        "/api/route?role=feature&author_family=claude&require_independent_review=true",
        &headers,
        None,
    )
    .json();
    assert_eq!(independent["assignment"]["decision"], "dispatch");
    assert_ne!(independent["assignment"]["target"]["pool_id"], "claude");

    let bad_flag = request(server.address, "GET", "/api/route?require_independent_review=maybe", &headers, None);
    assert_eq!(bad_flag.status, 400);
}

fn blocked_without_known_reset() -> Value {
    json!({"mode": "COOLDOWN", "operating_mode": "ECONOMY", "can_dispatch": false, "wait_seconds": 0})
}

fn family_of_pool(pool_id: &str) -> &'static str {
    match pool_id {
        "claude" | "antigravity-3p" => "claude",
        "antigravity-gemini" => "gemini",
        "cursor-grok" => "grok",
        other => panic!("unknown pool {other}"),
    }
}

fn dispatched_pool(result: &Value) -> &str {
    result["assignment"]["target"]["pool_id"].as_str().unwrap()
}

#[test]
fn author_family_accepts_model_ids_driver_kinds_provider_ids_and_vendor_aliases() {
    let (_directory, store) = open_store();
    let spellings = [
        ("claude-sonnet-5-6", "claude"),
        ("claude-opus-5-6", "claude"),
        ("claudeAgent", "claude"),
        ("anthropic", "claude"),
        ("Anthropic", "claude"),
        ("antigravity-3p", "claude"),
        ("gemini-4-neon", "gemini"),
        ("google", "gemini"),
        ("antigravity-gemini", "gemini"),
        ("grok-4.7", "grok"),
        ("xai", "grok"),
        ("cursor", "grok"),
    ];
    for (spelling, family) in spellings {
        let filters = AssignmentFilters { author_family: Some(spelling), ..AssignmentFilters::default() };
        let result = route(&store, &all_surge(), "review", None, &filters);
        assert_eq!(result["assignment"]["decision"], "dispatch", "{spelling}");
        for pool_id in candidate_pool_ids(&result) {
            assert_ne!(family_of_pool(&pool_id), family, "{spelling} reached {pool_id}");
        }
        let stored = store
            .load_route_decision(result["assignment"]["route_id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(stored["author_family"], family, "{spelling}");
    }
}

#[test]
fn author_family_that_names_no_known_family_is_rejected() {
    let (_directory, store) = open_store();
    for spelling in ["claud", "wizard", "claudee", "antigravity", "gpt5x"] {
        let filters = AssignmentFilters { author_family: Some(spelling), ..AssignmentFilters::default() };
        let error = route_with_assignment_at(&store, &all_surge(), &request_for("review", None), &filters, NOW)
            .expect_err(spelling);
        assert_eq!(error.kind, "ValueError", "{spelling}");
        assert!(error.message.contains("author_family"), "{}", error.message);
        assert!(error.message.contains(spelling), "{}", error.message);
    }
    let blank = AssignmentFilters { author_family: Some("  "), ..AssignmentFilters::default() };
    assert!(route_with_assignment_at(&store, &all_surge(), &request_for("review", None), &blank, NOW).is_ok());
}

#[test]
fn mcp_rejects_unknown_author_family_and_documents_the_accepted_values() {
    let (_directory, context, _store) = mcp_context(["surge", "surge", "surge", "surge"]);
    let response = call(&context, json!({"role": "review", "author_family": "claud"}));
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert!(response["result"]["content"][0]["text"].as_str().unwrap().contains("author_family"));
    let accepted = payload(&call(&context, json!({"role": "review", "author_family": "claude-sonnet-5-6"})));
    assert_ne!(accepted["assignment"]["target"]["pool_id"], "claude");

    let route_tool = tools()
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "annona_route")
        .cloned()
        .unwrap();
    let description = route_tool["inputSchema"]["properties"]["author_family"]["description"].as_str().unwrap();
    for family in ["claude", "gemini", "grok", "gpt"] {
        assert!(description.contains(family), "{description}");
    }
}

#[test]
fn daemon_route_endpoint_rejects_unknown_author_family_with_400() {
    let directory = tempfile::tempdir().unwrap();
    let server = start_server(
        test_config(directory.path()),
        scenario_collector(["surge", "surge", "surge", "surge"]),
        TOKEN,
        None,
    );
    let headers = vec![("Authorization", "Bearer secret-tok")];
    let rejected = request(server.address, "GET", "/api/route?role=review&author_family=claud", &headers, None);
    assert_eq!(rejected.status, 400);
    assert!(rejected.json()["error"].as_str().unwrap().contains("author_family"));
    let accepted = request(server.address, "GET", "/api/route?role=review&author_family=anthropic", &headers, None);
    assert_eq!(accepted.status, 200);
    assert_ne!(dispatched_pool(&accepted.json()), "claude");
}

#[test]
fn every_eligible_pool_cooling_down_waits_for_the_shortest_recovery() {
    let (_directory, store) = open_store();
    let all_cooling = overview(vec![
        ("claude", cooldown(900.0)),
        ("antigravity-3p", cooldown(600.0)),
        ("antigravity-gemini", cooldown(1200.0)),
        ("cursor-grok", cooldown(1500.0)),
    ]);
    for importance in [None, Some("normal")] {
        let result = route(&store, &all_cooling, "feature", importance, &AssignmentFilters::default());
        let assignment = &result["assignment"];
        assert_eq!(assignment["decision"], "wait", "{importance:?}");
        assert_eq!(assignment["reason"], "all_pools_blocked", "{importance:?}");
        assert_eq!(assignment["wait_seconds"], 600, "{importance:?}");
        assert!(assignment["target"].is_null());
        assert!(assignment["fallback"].is_null());
    }
    let independent = route(&store, &all_cooling, "review", None, &claude_author());
    assert_eq!(independent["assignment"]["decision"], "wait");
    assert_eq!(independent["assignment"]["wait_seconds"], 1200);
    let cooling_in_excluded_family_only = overview(vec![("claude", cooldown(300.0)), ("antigravity-3p", cooldown(300.0))]);
    let nothing_eligible = route(&store, &cooling_in_excluded_family_only, "review", None, &claude_author());
    assert_eq!(nothing_eligible["assignment"]["decision"], "unavailable");
    assert_eq!(nothing_eligible["assignment"]["reason"], "no_candidate_pool");
}

#[test]
fn blocked_pools_with_unknown_recovery_wait_the_minimum_instead_of_zero() {
    let (_directory, store) = open_store();
    let unknown = blocked_without_known_reset();
    let held = overview(vec![("claude", unknown.clone()), ("antigravity-3p", unknown.clone())]);
    let critical = route(&store, &held, "bug-fix", Some("critical"), &AssignmentFilters::default());
    assert_eq!(critical["assignment"]["decision"], "wait");
    assert_eq!(critical["assignment"]["reason"], "reset_unknown");
    assert_eq!(critical["assignment"]["wait_seconds"], 300);
    let routine = route(&store, &held, "feature", None, &AssignmentFilters::default());
    assert_eq!(routine["assignment"]["decision"], "wait");
    assert_eq!(routine["assignment"]["reason"], "reset_unknown");
    assert_eq!(routine["assignment"]["wait_seconds"], 300);
}

#[test]
fn registered_models_beyond_the_role_recommendation_can_be_dispatched() {
    let (_directory, store) = open_store();
    let cases: [(&str, &str, &str, &str); 5] = [
        ("feature", "claude-opus-5-6", "claude", "claude-opus-5-6"),
        ("feature", "claude-haiku-5-5", "claude", "claude-haiku-5-5"),
        ("swarm", "gemini-4-carbon", "antigravity-gemini", "gemini-4-carbon"),
        ("swarm", "gemini-4-hydrogen", "antigravity-gemini", "gemini-4-hydrogen"),
        ("swarm", "gemini-pro-orchestrator-neon", "antigravity-gemini", "gemini-pro-orchestrator-neon"),
    ];
    for (role, available, pool_id, model) in cases {
        let only = vec![available.to_string()];
        let filters = AssignmentFilters { available_models: Some(&only), ..AssignmentFilters::default() };
        let result = route(&store, &all_surge(), role, None, &filters);
        let assignment = &result["assignment"];
        assert_eq!(assignment["decision"], "dispatch", "{available}");
        assert_eq!(assignment["target"]["pool_id"], pool_id, "{available}");
        assert_eq!(assignment["target"]["model"], model, "{available}");
        assert_eq!(assignment["reason"], "model_substituted", "{available}");
    }
}

#[test]
fn quality_work_never_downgrades_the_primary_model_to_a_lower_tier() {
    let (_directory, store) = open_store();
    let sonnet_only = models(&["claude-sonnet-5-6", "claude-sonnet-5-5"]);
    let filters = AssignmentFilters { available_models: Some(&sonnet_only), ..AssignmentFilters::default() };
    let critical = route(&store, &all_surge(), "strongest-judgment", None, &filters);
    assert_eq!(critical["assignment"]["decision"], "unavailable");
    assert_eq!(critical["assignment"]["reason"], "primary_model_unavailable");
    assert!(critical["assignment"]["target"].is_null());

    let haiku_only = vec!["claude-haiku-5-5".to_string()];
    let filters = AssignmentFilters { available_models: Some(&haiku_only), ..AssignmentFilters::default() };
    let high = route(&store, &all_surge(), "bug-fix", None, &filters);
    assert_eq!(high["assignment"]["reason"], "primary_model_unavailable");
    let explicit_high = route(&store, &all_surge(), "feature", Some("high"), &filters);
    assert_eq!(explicit_high["assignment"]["reason"], "primary_model_unavailable");

    let routine = route(&store, &all_surge(), "feature", Some("normal"), &filters);
    assert_eq!(routine["assignment"]["target"]["model"], "claude-haiku-5-5");
    assert_eq!(routine["assignment"]["reason"], "model_substituted");

    let opus_only = models(&["claude-opus-5-6", "claude-opus-5-5"]);
    let filters = AssignmentFilters { available_models: Some(&opus_only), ..AssignmentFilters::default() };
    let listed_alternate = route(&store, &all_surge(), "strongest-judgment", None, &filters);
    assert_eq!(listed_alternate["assignment"]["target"]["model"], "claude-opus-5-6");
    assert_eq!(listed_alternate["assignment"]["reason"], "best_fit");
}

#[test]
fn every_review_task_kind_role_requires_an_independent_family_by_default() {
    let (_directory, store) = open_store();
    for role in ["review", "thermos", "interrogate"] {
        let result = route(&store, &all_surge(), role, None, &claude_author());
        assert_eq!(result["assignment"]["decision"], "dispatch", "{role}");
        let family = family_of_pool(dispatched_pool(&result));
        assert_ne!(family, "claude", "{role}");
        for pool_id in candidate_pool_ids(&result) {
            assert_ne!(family_of_pool(&pool_id), "claude", "{role} listed {pool_id}");
        }
        let opted_out = AssignmentFilters {
            author_family: Some("claude"),
            require_independent_review: Some(false),
            ..AssignmentFilters::default()
        };
        let relaxed = route(&store, &all_surge(), role, None, &opted_out);
        assert!(candidate_pool_ids(&relaxed).contains(&"claude".to_string()), "{role}");
    }
    let claude_only = overview(vec![("claude", surge()), ("antigravity-3p", surge())]);
    let thermos = route(&store, &claude_only, "thermos", None, &claude_author());
    assert_eq!(thermos["assignment"]["decision"], "unavailable");
}

#[test]
fn antigravity_targets_carry_the_thought_level_option() {
    let (_directory, store) = open_store();
    let third_party = overview(vec![
        ("claude", cooldown(900.0)),
        ("antigravity-3p", surge()),
        ("antigravity-gemini", surge()),
        ("cursor-grok", surge()),
    ]);
    let result = route(&store, &third_party, "bug-fix", None, &AssignmentFilters::default());
    assert_eq!(dispatched_pool(&result), "antigravity-3p");
    assert_eq!(result["assignment"]["target"]["options"], json!({"thought_level": "high"}));

    let gemini = overview(vec![("antigravity-gemini", surge())]);
    let result = route(&store, &gemini, "swarm", None, &AssignmentFilters::default());
    assert_eq!(result["assignment"]["target"]["model"], "gemini-helium");
    assert_eq!(result["assignment"]["target"]["options"], json!({"thought_level": "xhigh"}));

    let review = route(&store, &gemini, "review", None, &AssignmentFilters::default());
    assert_eq!(review["assignment"]["target"]["model"], "gemini-4-neon");
    assert_eq!(review["assignment"]["target"]["options"], json!({"thought_level": "high"}));
}

#[test]
fn antigravity_serves_claude_roles_with_its_equivalent_release() {
    let (_directory, store) = open_store();
    let third_party_healthy = overview(vec![("claude", conserve()), ("antigravity-3p", surge())]);
    let claude_blocked = overview(vec![("claude", cooldown(900.0)), ("antigravity-3p", surge())]);
    let third_party_blocked = overview(vec![("claude", surge()), ("antigravity-3p", cooldown(900.0))]);
    for (role, claude_model, third_party_model) in [
        ("feature", "claude-sonnet-5-6", "claude-sonnet-5-5"),
        ("bug-fix", "claude-opus-5-6", "claude-opus-5-5"),
        ("judgment", "claude-opus-5-6", "claude-opus-5-5"),
    ] {
        let routine = route(&store, &third_party_healthy, role, Some("normal"), &AssignmentFilters::default());
        assert_eq!(routine["recommended"]["model_fit"], "best_fit", "{role}");
        assert_eq!(routine["assignment"]["target"]["pool_id"], "antigravity-3p", "{role}");
        assert_eq!(routine["assignment"]["target"]["model"], third_party_model, "{role}");
        assert_eq!(routine["assignment"]["reason"], "offloaded", "{role}");
        assert_eq!(routine["assignment"]["fallback"]["model"], claude_model, "{role}");

        for importance in ["high", "critical"] {
            let kept = route(&store, &third_party_healthy, role, Some(importance), &AssignmentFilters::default());
            assert_eq!(kept["assignment"]["target"]["model"], claude_model, "{role} {importance}");
            assert_eq!(kept["assignment"]["reason"], "best_fit", "{role} {importance}");
            assert_eq!(kept["assignment"]["fallback"]["pool_id"], "antigravity-3p", "{role} {importance}");
            assert_eq!(kept["assignment"]["fallback"]["model"], third_party_model, "{role} {importance}");
            assert_eq!(kept["subagent_policy"]["offload_targets"], json!([]), "{role} {importance}");

            let relieved = route(&store, &claude_blocked, role, Some(importance), &AssignmentFilters::default());
            assert_eq!(relieved["assignment"]["decision"], "dispatch", "{role} {importance}");
            assert_eq!(relieved["assignment"]["target"]["model"], third_party_model, "{role} {importance}");
            assert_eq!(relieved["recommended"]["model_fit"], "best_fit", "{role} {importance}");
        }

        for importance in ["normal", "high", "critical"] {
            let direct = route(&store, &third_party_blocked, role, Some(importance), &AssignmentFilters::default());
            assert_eq!(direct["assignment"]["target"]["pool_id"], "claude", "{role} {importance}");
            assert_eq!(direct["assignment"]["target"]["model"], claude_model, "{role} {importance}");
        }
    }

    let current_release_only = models(&["claude-opus-5-6"]);
    let filters = AssignmentFilters { available_models: Some(&current_release_only), ..AssignmentFilters::default() };
    let narrowed = route(&store, &third_party_healthy, "bug-fix", None, &filters);
    assert_eq!(candidate_pool_ids(&narrowed), vec!["claude"]);

    let previous_release_only = models(&["claude-opus-5-5"]);
    let filters = AssignmentFilters { available_models: Some(&previous_release_only), ..AssignmentFilters::default() };
    let narrowed = route(&store, &all_surge(), "bug-fix", None, &filters);
    assert_eq!(candidate_pool_ids(&narrowed), vec!["antigravity-3p"]);
    assert_eq!(narrowed["assignment"]["target"]["model"], "claude-opus-5-5");
}

#[test]
fn opus_runs_at_medium_effort_until_the_work_is_critical() {
    let (_directory, store) = open_store();
    let opus_only = models(&["claude-opus-5-6"]);
    let filters = AssignmentFilters { available_models: Some(&opus_only), ..AssignmentFilters::default() };
    for role in ["bug-fix", "judgment"] {
        for (importance, effort) in [("normal", "medium"), ("high", "medium"), ("critical", "high")] {
            let result = route(&store, &all_surge(), role, Some(importance), &filters);
            let target = &result["assignment"]["target"];
            assert_eq!(target["model"], "claude-opus-5-6", "{role} {importance}");
            assert_eq!(target["options"], json!({"effort": effort}), "{role} {importance}");
        }
    }
}

#[test]
fn opus_effort_follows_the_default_importance_and_reaches_the_fallback() {
    let (_directory, store) = open_store();
    let opus_only = models(&["claude-opus-5-6"]);
    let opus_filter = AssignmentFilters { available_models: Some(&opus_only), ..AssignmentFilters::default() };
    for (role, effort) in [("bug-fix", "medium"), ("strongest-judgment", "high")] {
        let result = route(&store, &all_surge(), role, None, &opus_filter);
        assert_eq!(result["assignment"]["target"]["options"], json!({"effort": effort}), "{role}");
    }

    let gemini_first = overview(vec![
        ("claude", conserve()),
        ("antigravity-3p", cooldown(900.0)),
        ("antigravity-gemini", surge()),
        ("cursor-grok", observe_only()),
    ]);
    let peers = models(&["claude-opus-5-6", "gemini-helium"]);
    let peer_filter = AssignmentFilters { available_models: Some(&peers), ..AssignmentFilters::default() };
    let result = route(&store, &gemini_first, "feature", Some("normal"), &peer_filter);
    assert_eq!(result["assignment"]["target"]["model"], "gemini-helium");
    let fallback = &result["assignment"]["fallback"];
    assert_eq!(fallback["model"], "claude-opus-5-6");
    assert_eq!(fallback["options"], json!({"effort": "medium"}));
}

#[test]
fn sonnet_and_fable_keep_high_effort_at_every_importance() {
    let (_directory, store) = open_store();
    for (role, model) in [("feature", "claude-sonnet-5-6"), ("strongest-judgment", "claude-fable-5-2")] {
        let single_model = models(&[model]);
        let filters = AssignmentFilters { available_models: Some(&single_model), ..AssignmentFilters::default() };
        for importance in ["normal", "high", "critical"] {
            let result = route(&store, &all_surge(), role, Some(importance), &filters);
            let target = &result["assignment"]["target"];
            assert_eq!(target["model"], model, "{role} {importance}");
            assert_eq!(target["options"], json!({"effort": "high"}), "{role} {importance}");
        }
    }
}

#[test]
fn gemini_helium_is_equal_best_fit_peer_to_sonnet_with_xhigh_thought_level() {
    let (_directory, store) = open_store();
    let gemini_surging = overview(vec![
        ("claude", conserve()),
        ("antigravity-3p", cooldown(900.0)),
        ("antigravity-gemini", surge()),
        ("cursor-grok", observe_only()),
    ]);
    for role in ["feature", "refactoring", "no-comments"] {
        for importance in ["normal", "high", "critical"] {
            let result = route(&store, &gemini_surging, role, Some(importance), &AssignmentFilters::default());
            assert_eq!(result["recommended"]["pool_id"], "antigravity-gemini", "{role} {importance}");
            assert_eq!(result["recommended"]["model_fit"], "best_fit", "{role} {importance}");
            let target = &result["assignment"]["target"];
            assert_eq!(target["pool_id"], "antigravity-gemini", "{role} {importance}");
            assert_eq!(target["model"], "gemini-helium", "{role} {importance}");
            assert_eq!(target["options"], json!({"thought_level": "xhigh"}), "{role} {importance}");
            let fallback = &result["assignment"]["fallback"];
            assert_eq!(fallback["pool_id"], "claude", "{role} {importance}");
            assert_eq!(fallback["model"], "claude-sonnet-5-6", "{role} {importance}");
            assert_eq!(fallback["options"], json!({"effort": "high"}), "{role} {importance}");
        }
    }

    let neon_only = only_models(&["gemini-4-neon"]);
    let neon_filters = AssignmentFilters { available_models: Some(&neon_only), ..AssignmentFilters::default() };
    let rejected = route(&store, &all_surge(), "feature", Some("high"), &neon_filters);
    assert_eq!(rejected["assignment"]["decision"], "unavailable");
    assert_eq!(rejected["assignment"]["reason"], "primary_model_unavailable");

    let helium_only = only_models(&["gemini-helium"]);
    let helium_filters = AssignmentFilters { available_models: Some(&helium_only), ..AssignmentFilters::default() };
    let accepted = route(&store, &all_surge(), "feature", Some("high"), &helium_filters);
    assert_eq!(accepted["assignment"]["decision"], "dispatch");
    assert_eq!(accepted["assignment"]["reason"], "best_fit");
    assert_eq!(accepted["assignment"]["target"]["model"], "gemini-helium");
    assert_eq!(accepted["assignment"]["target"]["options"], json!({"thought_level": "xhigh"}));

    let thermos_helium = AssignmentFilters {
        author_family: Some("claude"),
        available_models: Some(&helium_only),
        ..AssignmentFilters::default()
    };
    let reviewed = route(&store, &all_surge(), "thermos", None, &thermos_helium);
    assert_eq!(reviewed["assignment"]["decision"], "dispatch");
    assert_eq!(reviewed["assignment"]["target"]["model"], "gemini-helium");
    assert_eq!(reviewed["assignment"]["target"]["options"], json!({"thought_level": "xhigh"}));

    let routine_neon_sub = route(&store, &all_surge(), "feature", Some("normal"), &neon_filters);
    assert_eq!(routine_neon_sub["assignment"]["decision"], "dispatch");
    assert_eq!(routine_neon_sub["assignment"]["target"]["pool_id"], "antigravity-gemini");
    assert_eq!(routine_neon_sub["assignment"]["target"]["model"], "gemini-4-neon");
    assert_eq!(routine_neon_sub["assignment"]["target"]["options"], json!({"thought_level": "high"}));
    assert_eq!(routine_neon_sub["assignment"]["reason"], "model_substituted");

    let gemini_only = overview(vec![("antigravity-gemini", surge())]);
    let review_default = route(&store, &gemini_only, "review", None, &AssignmentFilters::default());
    assert_eq!(review_default["assignment"]["target"]["model"], "gemini-4-neon");
    assert_eq!(review_default["assignment"]["target"]["options"], json!({"thought_level": "high"}));
    let review_helium = route(&store, &gemini_only, "review", None, &helium_filters);
    assert_eq!(review_helium["assignment"]["target"]["model"], "gemini-helium");
    assert_eq!(review_helium["assignment"]["target"]["options"], json!({"thought_level": "xhigh"}));
    assert_eq!(review_helium["assignment"]["reason"], "best_fit");

    for author in ["gemini", "gemini-helium"] {
        let gemini_author = AssignmentFilters { author_family: Some(author), ..AssignmentFilters::default() };
        for role in ["review", "interrogate"] {
            let result = route(&store, &all_surge(), role, None, &gemini_author);
            assert_eq!(result["assignment"]["decision"], "dispatch", "{role} {author}");
            assert_ne!(result["assignment"]["target"]["pool_id"], "antigravity-gemini", "{role} {author}");
            assert!(!candidate_pool_ids(&result).contains(&"antigravity-gemini".to_string()), "{role} {author}");
        }
    }
}

#[test]
fn quality_hold_prefers_a_known_recovery_over_an_unknown_reset() {
    let (_directory, store) = open_store();
    let held = overview(vec![
        ("claude", blocked_without_known_reset()),
        ("antigravity-3p", cooldown(120.0)),
        ("antigravity-gemini", surge()),
    ]);
    let result = route(&store, &held, "bug-fix", Some("critical"), &AssignmentFilters::default());
    let assignment = &result["assignment"];
    assert_eq!(assignment["decision"], "wait");
    assert_eq!(assignment["reason"], "quality_hold");
    assert_eq!(assignment["wait_seconds"], 120);
    assert_eq!(result["candidates"][0]["pool_id"], "antigravity-3p");

    let swapped = overview(vec![
        ("claude", cooldown(120.0)),
        ("antigravity-3p", blocked_without_known_reset()),
        ("antigravity-gemini", surge()),
    ]);
    let result = route(&store, &swapped, "bug-fix", Some("critical"), &AssignmentFilters::default());
    assert_eq!(result["assignment"]["reason"], "quality_hold");
    assert_eq!(result["assignment"]["wait_seconds"], 120);
    assert_eq!(result["candidates"][0]["pool_id"], "claude");

    let all_unknown = overview(vec![
        ("claude", blocked_without_known_reset()),
        ("antigravity-3p", blocked_without_known_reset()),
        ("antigravity-gemini", surge()),
    ]);
    let result = route(&store, &all_unknown, "bug-fix", Some("critical"), &AssignmentFilters::default());
    assert_eq!(result["assignment"]["reason"], "reset_unknown");
    assert_eq!(result["assignment"]["wait_seconds"], 300);
}

#[test]
fn multi_family_quality_roles_never_downgrade_inside_any_best_fit_family() {
    let (_directory, store) = open_store();
    let cases: [(&str, &str, &str); 4] = [
        ("interrogate", "high", "gemini-4-hydrogen"),
        ("arena", "high", "gemini-4-hydrogen"),
        ("review", "critical", "claude-haiku-5-5"),
        ("research", "critical", "gemini-4-hydrogen"),
    ];
    for (role, importance, available) in cases {
        let only = models(&[available]);
        let filters = AssignmentFilters { available_models: Some(&only), ..AssignmentFilters::default() };
        let result = route(&store, &all_surge(), role, Some(importance), &filters);
        let assignment = &result["assignment"];
        assert_eq!(assignment["decision"], "unavailable", "{role} {available}");
        assert_eq!(assignment["reason"], "primary_model_unavailable", "{role} {available}");
        assert!(assignment["target"].is_null(), "{role} {available}");
    }

    let routine_only = models(&["gemini-4-hydrogen"]);
    let filters = AssignmentFilters { available_models: Some(&routine_only), ..AssignmentFilters::default() };
    let routine = route(&store, &all_surge(), "research", Some("normal"), &filters);
    assert_eq!(routine["assignment"]["target"]["model"], "gemini-4-hydrogen");
    assert_eq!(routine["assignment"]["reason"], "model_substituted");

    let role_model = models(&["gemini-4-neon"]);
    let filters = AssignmentFilters { available_models: Some(&role_model), ..AssignmentFilters::default() };
    let kept = route(&store, &all_surge(), "research", Some("critical"), &filters);
    assert_eq!(kept["assignment"]["target"]["model"], "gemini-4-neon");
    assert_eq!(kept["assignment"]["reason"], "best_fit");
}

#[test]
fn fallback_is_offered_between_pools_of_equal_fit_for_quality_work() {
    let (_directory, store) = open_store();
    let result = route(&store, &all_surge(), "thermos", None, &claude_author());
    let assignment = &result["assignment"];
    assert_eq!(assignment["decision"], "dispatch");
    assert_eq!(assignment["reason"], "lower_fit_pool");
    let primary_pool = assignment["target"]["pool_id"].as_str().unwrap();
    let fallback_pool = assignment["fallback"]["pool_id"].as_str().expect("fallback expected");
    assert_ne!(primary_pool, fallback_pool);
    assert_ne!(family_of_pool(fallback_pool), "claude");

    let best_fit_primary = route(&store, &all_surge(), "bug-fix", Some("critical"), &AssignmentFilters::default());
    assert_eq!(best_fit_primary["assignment"]["target"]["pool_id"], "claude");
    assert_eq!(best_fit_primary["assignment"]["fallback"]["pool_id"], "antigravity-3p");
}

fn observe_only() -> Value {
    json!({"mode": "OBSERVE_ONLY", "operating_mode": "ECONOMY", "can_dispatch": false, "wait_seconds": 0})
}

fn only_models(list: &[&str]) -> Vec<String> {
    models(list)
}

#[test]
fn thermos_with_a_claude_author_and_only_a_routine_gemini_model_is_unavailable() {
    let (_directory, store) = open_store();
    let hydrogen = only_models(&["gemini-4-hydrogen"]);
    let filters = AssignmentFilters {
        author_family: Some("claude"),
        available_models: Some(&hydrogen),
        ..AssignmentFilters::default()
    };
    let result = route(&store, &all_surge(), "thermos", None, &filters);
    assert_eq!(result["assignment"]["decision"], "unavailable");
    assert_eq!(result["assignment"]["reason"], "primary_model_unavailable");
    assert!(result["assignment"]["target"].is_null());
}

#[test]
fn thermos_with_a_claude_author_dispatches_and_falls_back_only_on_allowed_models() {
    let (_directory, store) = open_store();
    let result = route(&store, &all_surge(), "thermos", None, &claude_author());
    let assignment = &result["assignment"];
    assert_eq!(assignment["decision"], "dispatch");
    let allowed = ["claude-opus-5-6", "grok-4.7", "gemini-4-neon", "claude-sonnet-5-6"];
    for slot in ["target", "fallback"] {
        let model = assignment[slot]["model"].as_str().unwrap_or_else(|| panic!("{slot} missing: {assignment}"));
        assert!(allowed.contains(&model), "{slot} {model}");
    }
    assert_ne!(assignment["fallback"]["model"], "gemini-4-hydrogen");

    let grok_and_hydrogen = only_models(&["grok-4.7", "gemini-4-hydrogen"]);
    let narrowed = AssignmentFilters {
        author_family: Some("claude"),
        available_models: Some(&grok_and_hydrogen),
        ..AssignmentFilters::default()
    };
    let result = route(&store, &all_surge(), "thermos", None, &narrowed);
    assert_eq!(result["assignment"]["target"]["model"], "grok-4.7");
    assert!(result["assignment"]["fallback"].is_null(), "{}", result["assignment"]);
    assert_eq!(candidate_pool_ids(&result), vec!["cursor-grok"]);
}

#[test]
fn critical_bug_fix_with_an_unmetered_claude_pool_waits_instead_of_using_gemini() {
    let (_directory, store) = open_store();
    let unmetered_claude = overview(vec![("claude", observe_only()), ("antigravity-gemini", surge())]);
    let result = route(&store, &unmetered_claude, "bug-fix", Some("critical"), &AssignmentFilters::default());
    let assignment = &result["assignment"];
    assert_eq!(assignment["decision"], "wait");
    assert!(assignment["target"].is_null());
    assert!(assignment["fallback"].is_null());
    assert!(!candidate_pool_ids(&result).contains(&"antigravity-gemini".to_string()));
}

#[test]
fn critical_bug_fix_with_independent_review_and_only_a_routine_gemini_model_is_unavailable() {
    let (_directory, store) = open_store();
    let hydrogen = only_models(&["gemini-4-hydrogen"]);
    for author_family in [None, Some("claude"), Some("gemini")] {
        let filters = AssignmentFilters {
            author_family,
            available_models: Some(&hydrogen),
            require_independent_review: Some(true),
        };
        let result = route(&store, &all_surge(), "bug-fix", Some("critical"), &filters);
        assert_eq!(result["assignment"]["decision"], "unavailable", "{author_family:?}");
        assert!(result["assignment"]["target"].is_null(), "{author_family:?}");
    }
}

#[test]
fn quality_bug_fix_whose_only_family_is_the_author_family_reports_the_independence_exclusion() {
    let (_directory, store) = open_store();
    let filters = AssignmentFilters {
        author_family: Some("claude"),
        available_models: None,
        require_independent_review: Some(true),
    };
    for importance in ["high", "critical"] {
        let result = route(&store, &all_surge(), "bug-fix", Some(importance), &filters);
        let assignment = &result["assignment"];
        assert_eq!(assignment["decision"], "unavailable", "{importance}");
        assert_eq!(assignment["reason"], "independent_review_excludes_all", "{importance}");
        assert!(assignment["target"].is_null(), "{importance}");
    }
    let other_author = AssignmentFilters { author_family: Some("gemini"), ..filters };
    let dispatched = route(&store, &all_surge(), "bug-fix", Some("critical"), &other_author);
    assert_eq!(dispatched["assignment"]["decision"], "dispatch");
    assert_eq!(dispatched["assignment"]["target"]["pool_id"], "claude");
}

#[test]
fn swarm_and_general_high_importance_dispatch_only_models_their_role_recommends() {
    let (_directory, store) = open_store();
    let grok_only = only_models(&["grok-4.7"]);
    let filters = AssignmentFilters { available_models: Some(&grok_only), ..AssignmentFilters::default() };
    for role in ["swarm", "general"] {
        let result = route(&store, &all_surge(), role, Some("high"), &filters);
        assert_eq!(result["assignment"]["decision"], "unavailable", "{role}");
        assert_eq!(result["assignment"]["reason"], "primary_model_unavailable", "{role}");
        assert!(result["assignment"]["target"].is_null(), "{role}");
        let routine = route(&store, &all_surge(), role, Some("normal"), &filters);
        assert_eq!(routine["assignment"]["target"]["model"], "grok-4.7", "{role}");
        assert_eq!(routine["assignment"]["reason"], "model_substituted", "{role}");
    }
    let research = route(&store, &all_surge(), "research", Some("high"), &filters);
    assert_eq!(research["assignment"]["target"]["model"], "grok-4.7");

    let neon_only = only_models(&["gemini-4-neon"]);
    let filters = AssignmentFilters { available_models: Some(&neon_only), ..AssignmentFilters::default() };
    let swarm = route(&store, &all_surge(), "swarm", Some("high"), &filters);
    assert_eq!(swarm["assignment"]["target"]["model"], "gemini-4-neon");
    assert_eq!(swarm["assignment"]["reason"], "best_fit");
}

#[test]
fn review_models_join_the_allowed_set_only_for_independent_review_roles() {
    let thermos = resolve_route_profile(&request_for("thermos", None));
    let bug_fix = resolve_route_profile(&request_for("bug-fix", Some("critical")));
    let defaults = AssignmentFilters::default();
    let thermos_allowed = allowed_models(thermos, "high", &defaults);
    for model in ["claude-opus-5-6", "grok-4.7", "gemini-4-neon", "claude-sonnet-5-6"] {
        assert!(thermos_allowed.contains(&model), "{model}");
    }
    let opted_out = AssignmentFilters { require_independent_review: Some(false), ..AssignmentFilters::default() };
    assert_eq!(allowed_models(thermos, "high", &opted_out), vec!["claude-opus-5-6", "claude-opus-5-5"]);
    let independent = AssignmentFilters { require_independent_review: Some(true), ..AssignmentFilters::default() };
    assert_eq!(allowed_models(bug_fix, "critical", &independent), vec!["claude-opus-5-6", "claude-opus-5-5"]);
    let normal_allowed = allowed_models(bug_fix, "normal", &defaults);
    for model in ["claude-haiku-5-5", "gemini-4-hydrogen", "gemini-4-carbon", "grok-4.7"] {
        assert!(normal_allowed.contains(&model), "{model}");
    }
}

fn rule_scenarios() -> Vec<(&'static str, Value)> {
    vec![
        ("all_surge", all_surge()),
        ("claude_unmetered_gemini_surge", overview(vec![("claude", observe_only()), ("antigravity-gemini", surge())])),
        (
            "claude_pools_cooling",
            overview(vec![
                ("claude", cooldown(900.0)),
                ("antigravity-3p", cooldown(600.0)),
                ("antigravity-gemini", surge()),
                ("cursor-grok", surge()),
            ]),
        ),
        ("non_claude_only", overview(vec![("antigravity-gemini", surge()), ("cursor-grok", surge())])),
        ("grok_only", overview(vec![("cursor-grok", surge())])),
        (
            "claude_conserve",
            overview(vec![
                ("claude", conserve()),
                ("antigravity-3p", surge()),
                ("antigravity-gemini", burn()),
                ("cursor-grok", surge()),
            ]),
        ),
    ]
}

fn every_registered_model() -> Vec<&'static str> {
    let mut registered: Vec<&'static str> = Vec::new();
    for registration in &POOL_REGISTRY {
        for model in registration.models {
            if !registered.contains(model) {
                registered.push(model);
            }
        }
    }
    registered
}

#[test]
fn quality_work_never_dispatches_a_model_outside_the_allowed_set_for_any_role_and_input() {
    let registered = every_registered_model();
    let mut availability: Vec<Option<Vec<String>>> = vec![None];
    availability.extend(registered.iter().map(|model| Some(only_models(&[model]))));
    availability.push(Some(registered.iter().map(|model| model.to_string()).collect()));
    let mut dispatched = 0;
    for profile in &ROLE_PROFILES {
        for importance in ["high", "critical"] {
            for (scenario, scenario_overview) in rule_scenarios() {
                for author_family in [None, Some("claude"), Some("gemini"), Some("grok")] {
                    for available in &availability {
                        let filters = AssignmentFilters {
                            author_family,
                            available_models: available.as_deref(),
                            require_independent_review: None,
                        };
                        let request = request_for(profile.role, Some(importance));
                        let evaluated = evaluate_route(&scenario_overview, &request, &filters, None, NOW).unwrap();
                        assert_eq!(evaluated.importance, resolve_route_importance(&request));
                        let allowed = allowed_models(profile, importance, &filters);
                        let context = format!("{} {importance} {scenario} {author_family:?} {available:?}", profile.role);
                        if let Decision::Dispatch { target, fallback, reason } = &evaluated.assignment.decision {
                            dispatched += 1;
                            assert_ne!(reason.code(), "model_substituted", "{context}");
                            for chosen in std::iter::once(target).chain(fallback.iter()) {
                                assert!(allowed.contains(&chosen.model), "{} outside allowed: {context}", chosen.model);
                                assert!(
                                    chosen.registration.models.contains(&chosen.model),
                                    "{} not registered in {}: {context}",
                                    chosen.model,
                                    chosen.registration.pool_id
                                );
                                if let Some(only) = available {
                                    assert!(only.iter().any(|model| model == chosen.model), "{context}");
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(dispatched > 500, "{dispatched}");
}
