mod support;

use std::collections::HashSet;
use std::sync::Arc;

use annona::assignment::{new_route_id, route_with_assignment_at, AssignmentFilters};
use annona::mcp::{handle_request, tools, McpContext};
use annona::pacing::{apply_cross_provider_offload, evaluate_pool_pacing, PacingInput, RouteRequest};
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
        "claude" => pool("claude", "claude", "claude-sonnet-5-5", pacing),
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
    let opus_only = models(&["claude-opus-5-5"]);
    let filters = AssignmentFilters { available_models: Some(&opus_only), ..AssignmentFilters::default() };
    let substituted = route(&store, &all_surge(), "strongest-judgment", None, &filters);
    let assignment = &substituted["assignment"];
    assert_eq!(assignment["decision"], "dispatch");
    assert_eq!(assignment["target"]["pool_id"], "claude");
    assert_eq!(assignment["target"]["model"], "claude-opus-5-5");
    assert_eq!(assignment["reason"], "model_substituted");

    let exact = route(&store, &all_surge(), "bug-fix", None, &filters);
    assert_eq!(exact["assignment"]["target"]["model"], "claude-opus-5-5");
    assert_eq!(exact["assignment"]["reason"], "best_fit");

    let neon_only = models(&["gemini-4-neon"]);
    let filters = AssignmentFilters { available_models: Some(&neon_only), ..AssignmentFilters::default() };
    let fallback_pool = route(&store, &all_surge(), "bug-fix", None, &filters);
    assert_eq!(candidate_pool_ids(&fallback_pool), vec!["antigravity-gemini"]);
    assert_eq!(fallback_pool["assignment"]["target"]["model"], "gemini-4-neon");
    assert_eq!(fallback_pool["assignment"]["reason"], "model_substituted");
}

#[test]
fn registry_defaults_apply_without_available_models() {
    let (_directory, store) = open_store();
    let result = route(&store, &all_surge(), "feature", None, &AssignmentFilters::default());
    let target = &result["assignment"]["target"];
    assert_eq!(target["pool_id"], "claude");
    assert_eq!(target["driver_kind"], "claudeAgent");
    assert_eq!(target["provider_instance_id"], "claudeAgent");
    assert_eq!(target["model"], "claude-sonnet-5-5");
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
    let neon = route(&store, &gemini, "swarm", None, &AssignmentFilters::default());
    let target = &neon["assignment"]["target"];
    assert_eq!(target["driver_kind"], "antigravity");
    assert_eq!(target["provider_instance_id"], "antigravity");
    assert_eq!(target["model"], "gemini-4-neon");
    assert_eq!(target["options"], json!({}));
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

    let only_claude = models(&["claude-sonnet-5-5"]);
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
    assert_eq!(critical["offload_suppressed"], true);
    let routine = route(&store, &claude_tight, "bug-fix", Some("normal"), &AssignmentFilters::default());
    assert_eq!(routine["assignment"]["target"]["pool_id"], "antigravity-gemini");
    assert_eq!(routine["assignment"]["reason"], "model_substituted");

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
    assert_eq!(critical_feature["assignment"]["target"]["pool_id"], "antigravity-3p");
    assert_eq!(critical_feature["assignment"]["fallback"]["pool_id"], "claude");
}

#[test]
fn unobserved_pools_without_quota_report_unavailable_or_wait() {
    let (_directory, store) = open_store();
    let blocked = overview(vec![("claude", cooldown(600.0))]);
    let result = route(&store, &blocked, "feature", Some("normal"), &AssignmentFilters::default());
    assert_ne!(result["assignment"]["decision"], "dispatch");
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
        json!({"available_models": "claude-opus-5-5"}),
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
    assert_eq!(result["assignment"]["decision"], "unavailable");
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
